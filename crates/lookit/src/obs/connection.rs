//! The socket, in its own task, so a request can be answered while the caller
//! waits for it. Library errors stay in here.

use std::collections::BTreeMap;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use futures_util::{SinkExt as _, StreamExt as _};
use lookit_core::SceneName;
use serde::de::{DeserializeOwned, IgnoredAny};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, sleep_until, timeout};
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async_with_config};

use super::{Connection, DisconnectReason, ObsError, ObsEvent, retry_delay, transport_failure};

/// For every request, and for connect plus identify as a whole.
const TIMEOUT: Duration = Duration::from_secs(5);

/// No `Debug`, so the password cannot end up in a log.
#[derive(Clone, PartialEq, Eq)]
pub struct ObsSettings {
    pub host: String,
    pub port: u16,
    pub password: String,
}

impl From<&crate::config::ObsSettings> for ObsSettings {
    fn from(config: &crate::config::ObsSettings) -> Self {
        Self {
            host: config.host.clone(),
            // Validated already, so the fallback is never taken.
            port: u16::try_from(config.port).unwrap_or(4455),
            password: config.password.clone(),
        }
    }
}

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;
type Reply = oneshot::Sender<Result<Value, ObsError>>;

struct Request {
    request_type: String,
    data: Value,
    /// Applied as OBS starts a frame, instead of whenever it arrives.
    on_frame: bool,
    reply: Reply,
}

impl Request {
    fn message(&self, id: u64) -> Value {
        let mut request = json!({
            "requestType": self.request_type,
            "requestData": self.data,
        });
        if self.on_frame {
            // A batch of one: only a batch can ask for SERIAL_FRAME, which is 1.
            return json!({ "op": 8, "d": {
                "requestId": id.to_string(),
                "executionType": 1,
                "requests": [request],
            }});
        }
        request["requestId"] = id.to_string().into();
        json!({ "op": 6, "d": request })
    }
}

/// Keyed by request id. Ids only grow, so the first entry has the earliest
/// deadline.
type Waiters = BTreeMap<u64, (Instant, Reply)>;

/// Dropping it ends the task, which closes the socket.
pub struct ObsClient {
    /// The current connection's queue, `None` unless identified. One per
    /// connection, so a request can never be replayed on a later one.
    link: watch::Receiver<Option<mpsc::UnboundedSender<Request>>>,
    settings: watch::Sender<ObsSettings>,
    task: JoinHandle<()>,
}

impl ObsClient {
    /// Connect, and keep reconnecting until dropped. An error that says
    /// retrying is pointless parks it until [`Self::reconnect`]. Needs a Tokio
    /// runtime.
    pub fn start(
        settings: ObsSettings,
    ) -> (
        Self,
        mpsc::UnboundedReceiver<ObsEvent>,
        watch::Receiver<Connection>,
    ) {
        Self::start_with(settings, TIMEOUT)
    }

    fn start_with(
        settings: ObsSettings,
        limit: Duration,
    ) -> (
        Self,
        mpsc::UnboundedReceiver<ObsEvent>,
        watch::Receiver<Connection>,
    ) {
        let (events, events_rx) = mpsc::unbounded_channel();
        let (state, state_rx) =
            watch::channel(Connection::Disconnected(DisconnectReason::NotStarted));
        let (link, link_rx) = watch::channel(None);
        let (settings, settings_rx) = watch::channel(settings);
        let task = tokio::spawn(run(settings_rx, limit, events, state, link));
        (
            Self {
                link: link_rx,
                settings,
                task,
            },
            events_rx,
            state_rx,
        )
    }

    /// Drop the connection and start over. The events and state channels live
    /// on, and the one task does both, so the old connection is gone before the
    /// new one says anything.
    pub fn reconnect(&self, settings: ObsSettings) {
        self.settings.send_replace(settings);
    }

    /// Send a request and decode its `responseData`.
    pub async fn call<D: DeserializeOwned>(
        &self,
        request_type: &str,
        body: impl Serialize,
    ) -> Result<D, ObsError> {
        self.request(request_type, body, false).await
    }

    async fn request<D: DeserializeOwned>(
        &self,
        request_type: &str,
        body: impl Serialize,
        on_frame: bool,
    ) -> Result<D, ObsError> {
        let data = serde_json::to_value(body)
            .map_err(|_| dropped("could not encode a message for OBS"))?;
        let link = self.link.borrow().clone();
        let link = link.ok_or_else(|| dropped("not connected to OBS"))?;
        let (reply, response) = oneshot::channel();
        link.send(Request {
            request_type: request_type.into(),
            data,
            on_frame,
            reply,
        })
        .map_err(|_| dropped("not connected to OBS"))?;
        let data = response.await.map_err(|_| dropped("connection closed"))??;
        serde_json::from_value(data)
            .map_err(|_| dropped(&format!("could not read the {request_type} response")))
    }

    /// Send a request and discard whatever body the response has.
    pub async fn send(&self, request_type: &str, body: impl Serialize) -> Result<(), ObsError> {
        self.call::<IgnoredAny>(request_type, body).await?;
        Ok(())
    }

    /// [`Self::send`], applied as OBS starts its next frame, which is also when
    /// it answers.
    pub async fn send_on_frame(
        &self,
        request_type: &str,
        body: impl Serialize,
    ) -> Result<(), ObsError> {
        self.request::<IgnoredAny>(request_type, body, true).await?;
        Ok(())
    }
}

impl Drop for ObsClient {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn dropped(detail: &str) -> ObsError {
    ObsError::Dropped(detail.into())
}

async fn run(
    mut settings: watch::Receiver<ObsSettings>,
    limit: Duration,
    events: mpsc::UnboundedSender<ObsEvent>,
    state: watch::Sender<Connection>,
    link: watch::Sender<Option<mpsc::UnboundedSender<Request>>>,
) {
    loop {
        let current = settings.borrow_and_update().clone();
        let changed = tokio::select! {
            changed = settings.changed() => changed,
            // It returns only when retrying is pointless.
            () = stay_connected(&current, limit, &events, &state, &link) => {
                settings.changed().await
            }
        };
        if changed.is_err() {
            return;
        }
        link.send_replace(None);
    }
}

async fn stay_connected(
    settings: &ObsSettings,
    limit: Duration,
    events: &mpsc::UnboundedSender<ObsEvent>,
    state: &watch::Sender<Connection>,
    link: &watch::Sender<Option<mpsc::UnboundedSender<Request>>>,
) {
    let publish = |next: Connection| {
        state.send_if_modified(|current| {
            let changed = *current != next;
            *current = next;
            changed
        });
    };
    let mut attempt = 0;
    loop {
        publish(Connection::Connecting);
        let (sender, mut requests) = mpsc::unbounded_channel();
        let mut waiters = Waiters::new();
        let connected = timeout(limit, connect_once(settings))
            .await
            .unwrap_or(Err(ObsError::TimedOut));
        let failure = match connected {
            Ok(mut socket) => {
                attempt = 0;
                // Before the state, so whoever sees Identified can call.
                link.send_replace(Some(sender));
                publish(Connection::Identified);
                pump(&mut socket, &mut requests, &mut waiters, events, limit).await
            }
            Err(failure) => failure,
        };

        link.send_replace(None);
        let reason = DisconnectReason::from(failure.clone());
        let delay = retry_delay(&reason, attempt);
        publish(Connection::Disconnected(reason));
        for (_, reply) in waiters.into_values() {
            let _ = reply.send(Err(failure.clone()));
        }
        // Closed first: a send racing the drain fails now, not after the backoff.
        requests.close();
        while let Ok(request) = requests.try_recv() {
            let _ = request.reply.send(Err(failure.clone()));
        }

        let Some(delay) = delay else { return };
        attempt = attempt.saturating_add(1);
        sleep(delay).await;
    }
}

#[derive(Deserialize)]
struct Envelope<D> {
    d: D,
}

#[derive(Deserialize)]
struct OpCode {
    op: u8,
}

fn op(frame: &[u8]) -> Option<u8> {
    serde_json::from_slice::<OpCode>(frame).ok().map(|f| f.op)
}

fn payload<D: DeserializeOwned>(frame: &[u8]) -> Option<D> {
    serde_json::from_slice::<Envelope<D>>(frame)
        .ok()
        .map(|f| f.d)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Hello {
    rpc_version: u32,
    /// Absent when OBS has authentication switched off.
    authentication: Option<Challenge>,
}

#[derive(Deserialize)]
struct Challenge {
    challenge: String,
    salt: String,
}

async fn connect_once(settings: &ObsSettings) -> Result<Socket, ObsError> {
    let url = format!("ws://{}:{}", settings.host, settings.port);
    let (mut socket, _) = connect_async_with_config(url, None, true)
        .await
        .map_err(|error| {
            let refused = matches!(&error, WsError::Io(io)
                if io.kind() == std::io::ErrorKind::ConnectionRefused);
            transport_failure(
                None,
                refused,
                refused && obs_is_running(),
                &error.to_string(),
            )
        })?;

    let hello: Hello = expect(&mut socket, 0).await?;
    let mut identify = json!({ "rpcVersion": hello.rpc_version });
    // Left out entirely when not asked for: a null is rejected.
    if let Some(auth) = hello.authentication {
        identify["authentication"] =
            identify_authentication(&settings.password, &auth.salt, &auth.challenge).into();
    }
    write(&mut socket, json!({ "op": 1, "d": identify })).await?;
    expect::<IgnoredAny>(&mut socket, 2).await?;
    Ok(socket)
}

/// obs-websocket's challenge:
/// `base64(sha256(base64(sha256(password + salt)) + challenge))`.
fn identify_authentication(password: &str, salt: &str, challenge: &str) -> String {
    let digest = |text: String| STANDARD.encode(Sha256::digest(text));
    digest(digest(format!("{password}{salt}")) + challenge)
}

/// Read until the wanted opcode. Others are skipped: OBS may interleave an event
/// before Identified.
async fn expect<D: DeserializeOwned>(socket: &mut Socket, wanted: u8) -> Result<D, ObsError> {
    loop {
        let frame = read(socket).await?;
        if op(&frame) == Some(wanted) {
            return payload(&frame)
                .ok_or_else(|| dropped(&format!("could not read op {wanted} from OBS")));
        }
    }
}

/// The next data frame. Cancel safe.
async fn read(socket: &mut Socket) -> Result<Vec<u8>, ObsError> {
    loop {
        match socket.next().await {
            Some(Ok(Message::Text(text))) => return Ok(text.as_bytes().to_vec()),
            Some(Ok(Message::Binary(data))) => return Ok(data.to_vec()),
            Some(Ok(Message::Close(frame))) => {
                let code = frame.as_ref().map(|f| u16::from(f.code));
                let detail = frame
                    .as_ref()
                    .map(|f| f.reason.as_str())
                    .filter(|reason| !reason.is_empty())
                    .unwrap_or("connection closed");
                return Err(transport_failure(code, false, false, detail));
            }
            Some(Ok(_)) => {}
            Some(Err(error)) => return Err(dropped(&error.to_string())),
            None => return Err(dropped("connection closed")),
        }
    }
}

async fn write(socket: &mut Socket, message: Value) -> Result<(), ObsError> {
    socket
        .send(Message::text(message.to_string()))
        .await
        .map_err(|error| dropped(&error.to_string()))
}

/// Hold the socket open until it fails, handing each frame to its waiter.
async fn pump(
    socket: &mut Socket,
    requests: &mut mpsc::UnboundedReceiver<Request>,
    waiters: &mut Waiters,
    events: &mpsc::UnboundedSender<ObsEvent>,
    limit: Duration,
) -> ObsError {
    let mut next_id = 0;
    loop {
        let deadline = waiters.values().next().map(|(deadline, _)| *deadline);
        tokio::select! {
            Some(request) = requests.recv() => {
                next_id += 1;
                // Registered before it is written, so no answer can beat it.
                let message = request.message(next_id);
                waiters.insert(next_id, (Instant::now() + limit, request.reply));
                // A peer that stops reading would otherwise stall the pump.
                match timeout(limit, write(socket, message)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(failure)) => return failure,
                    Err(_) => return ObsError::TimedOut,
                }
            }
            frame = read(socket) => {
                let frame = match frame {
                    Ok(frame) => frame,
                    Err(failure) => return failure,
                };
                if let Some(id) = response_id(&frame) {
                    // Nobody waiting is not an error: the caller gave up.
                    let waiter = id.parse().ok().and_then(|id: u64| waiters.remove(&id));
                    if let Some((_, reply)) = waiter {
                        let _ = reply.send(response_data(&frame));
                    }
                } else if let Some(event) = obs_event(&frame) {
                    let _ = events.send(event);
                }
            }
            () = sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {
                return ObsError::TimedOut;
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RequestId {
    request_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Outcome {
    request_status: RequestStatus,
    #[serde(default)]
    response_data: Value,
}

#[derive(Deserialize)]
struct BatchResponse {
    results: Vec<Outcome>,
}

#[derive(Deserialize)]
struct RequestStatus {
    result: bool,
    code: i64,
    comment: Option<String>,
}

/// The requestId an op 7 or 9 belongs to, or `None` if this is not a response.
fn response_id(frame: &[u8]) -> Option<String> {
    if !matches!(op(frame), Some(7 | 9)) {
        return None;
    }
    payload::<RequestId>(frame).map(|id| id.request_id)
}

/// How the one request went, alone or in a batch.
fn outcome(frame: &[u8]) -> Option<Outcome> {
    if op(frame) == Some(9) {
        payload::<BatchResponse>(frame)?.results.pop()
    } else {
        payload(frame)
    }
}

/// The error in a response, or `None` when it succeeded.
fn request_failure(frame: &[u8]) -> Option<ObsError> {
    let Some(outcome) = outcome(frame) else {
        return Some(dropped("unreadable response from OBS"));
    };
    let status = outcome.request_status;
    (!status.result).then_some(ObsError::RequestFailed {
        code: status.code,
        comment: status.comment,
    })
}

fn response_data(frame: &[u8]) -> Result<Value, ObsError> {
    match request_failure(frame) {
        Some(failure) => Err(failure),
        None => Ok(outcome(frame).map_or(Value::Null, |o| o.response_data)),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EventFrame {
    event_type: String,
    event_data: Option<EventData>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EventData {
    scene_name: Option<String>,
}

fn obs_event(frame: &[u8]) -> Option<ObsEvent> {
    if op(frame) != Some(5) {
        return None;
    }
    let event: EventFrame = payload(frame)?;
    // On eventType, never shape: SceneItemCreated carries a sceneName too.
    match event.event_type.as_str() {
        "CurrentProgramSceneChanged" => Some(ObsEvent::SceneChanged(SceneName(
            event.event_data?.scene_name?,
        ))),
        "SceneListChanged" => Some(ObsEvent::SceneListChanged),
        _ => None,
    }
}

/// Only tells "OBS is not running" apart from "its server is off".
#[cfg(target_os = "macos")]
fn obs_is_running() -> bool {
    use objc2::rc::autoreleasepool;
    use objc2_app_kit::NSRunningApplication;
    use objc2_foundation::NSString;

    // Tokio threads have no pool of their own.
    autoreleasepool(|_| {
        let id = NSString::from_str("com.obsproject.obs-studio");
        !NSRunningApplication::runningApplicationsWithBundleIdentifier(&id).is_empty()
    })
}

#[cfg(windows)]
use crate::tracker::windows::obs_is_running;

#[cfg(not(any(target_os = "macos", windows)))]
fn obs_is_running() -> bool {
    // shortcut: a disabled server reads as OBS not running, detect the process
    // when that platform gets a tracker.
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;
    use tokio_tungstenite::accept_async;
    use tokio_tungstenite::tungstenite::protocol::CloseFrame;

    // obs-websocket's documented example, computed with openssl.
    const PASSWORD: &str = "supersecretpassword";
    const SALT: &str = "82hi1UI+Lc1M3EOMxpYtdQ==";
    const CHALLENGE: &str = "+IxH4CnCiqpX1rM9scsNynZzbOe4KhDeYcTNS3PDaeY=";
    const AUTH: &str = "y5kAHpcLaRJ0v+lmTBcIwW9D6k7Z0ixW2R1WBZ2nkXg=";

    /// Short enough that a timeout test is quick, long enough for localhost.
    const LIMIT: Duration = Duration::from_millis(200);

    #[test]
    fn the_challenge_response_matches_the_documented_vector() {
        assert_eq!(identify_authentication(PASSWORD, SALT, CHALLENGE), AUTH);
        assert_ne!(
            identify_authentication("a", "s", "c"),
            identify_authentication("b", "s", "c")
        );
        assert_ne!(
            identify_authentication("a", "s", "c"),
            identify_authentication("a", "s", "d")
        );
    }

    #[test]
    fn responses_and_events_are_told_apart() {
        // Shapes captured from OBS 32.1.1 / obs-websocket 5.7.3.
        let ok = br#"{"op":7,"d":{"requestType":"GetVersion","requestId":"3",
            "requestStatus":{"result":true,"code":100},
            "responseData":{"obsVersion":"32.1.1"}}}"#;
        assert_eq!(response_id(ok).as_deref(), Some("3"));
        assert_eq!(request_failure(ok), None);
        assert_eq!(obs_event(ok), None);

        let switched = br#"{"op":5,"d":{"eventType":"CurrentProgramSceneChanged",
            "eventIntent":4,"eventData":{"sceneName":"Scene Browser"}}}"#;
        assert_eq!(response_id(switched), None);
        assert_eq!(
            obs_event(switched),
            Some(ObsEvent::SceneChanged(SceneName("Scene Browser".into())))
        );

        let item_created = br#"{"op":5,"d":{"eventType":"SceneItemCreated","eventIntent":8,
            "eventData":{"sceneName":"Scene Browser","sourceName":"chrome","sceneItemId":3}}}"#;
        assert_eq!(obs_event(item_created), None, "names a scene, not a switch");

        let list_changed = br#"{"op":5,"d":{"eventType":"SceneListChanged","eventIntent":4,
            "eventData":{"scenes":[{"sceneName":"Demo","sceneIndex":0}]}}}"#;
        assert_eq!(obs_event(list_changed), Some(ObsEvent::SceneListChanged));
        let bare = br#"{"op":5,"d":{"eventType":"SceneListChanged"}}"#;
        assert_eq!(obs_event(bare), Some(ObsEvent::SceneListChanged));
    }

    #[test]
    fn a_refused_request_is_a_typed_value() {
        let failed = br#"{"op":7,"d":{"requestType":"GetSceneItemTransform","requestId":"7",
            "requestStatus":{"result":false,"code":600,"comment":"No scene items were found."}}}"#;
        assert_eq!(response_id(failed).as_deref(), Some("7"));
        assert_eq!(
            request_failure(failed),
            Some(ObsError::RequestFailed {
                code: 600,
                comment: Some("No scene items were found.".into())
            })
        );

        let terse = br#"{"op":7,"d":{"requestType":"SetSceneItemTransform","requestId":"8",
            "requestStatus":{"result":false,"code":608}}}"#;
        assert_eq!(
            request_failure(terse),
            Some(ObsError::RequestFailed {
                code: 608,
                comment: None
            })
        );

        assert_eq!(
            request_failure(br#"{"op":7,"d":{}}"#),
            Some(dropped("unreadable response from OBS"))
        );
    }

    #[tokio::test]
    async fn a_request_for_the_next_frame_is_a_batch_of_one() {
        let (listener, settings) = listen().await;
        let (client, _events, mut state) = ObsClient::start(settings);
        let mut server = identify(&listener).await;
        reach(&mut state, Connection::Identified).await;

        let refused = Err(ObsError::RequestFailed {
            code: 600,
            comment: None,
        });
        let cases = [
            (
                json!([{ "requestStatus": { "result": true, "code": 100 } }]),
                Ok(()),
            ),
            (
                json!([{ "requestStatus": { "result": false, "code": 600 } }]),
                refused,
            ),
            (json!([]), Err(dropped("unreadable response from OBS"))),
        ];
        for (results, expected) in cases {
            let obs = async {
                let batch = hear(&mut server).await;
                assert_eq!(batch["op"], 8);
                assert_eq!(batch["d"]["executionType"], 1);
                let sent = json!([{
                    "requestType": "SetSceneItemTransform",
                    "requestData": { "sceneItemId": 2 },
                }]);
                assert_eq!(batch["d"]["requests"], sent);
                let id = &batch["d"]["requestId"];
                let reply = json!({ "op": 9, "d": { "requestId": id, "results": results } });
                say(&mut server, reply).await;
            };
            let body = json!({ "sceneItemId": 2 });
            let sent = client.send_on_frame("SetSceneItemTransform", body);
            assert_eq!(tokio::join!(sent, obs).0, expected);
        }
    }

    // Fake OBS

    type Server = WebSocketStream<TcpStream>;

    async fn listen() -> (TcpListener, ObsSettings) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let settings = ObsSettings {
            host: "127.0.0.1".into(),
            port: listener.local_addr().unwrap().port(),
            password: PASSWORD.into(),
        };
        (listener, settings)
    }

    async fn say(server: &mut Server, message: Value) {
        server
            .send(Message::text(message.to_string()))
            .await
            .unwrap();
    }

    async fn hear(server: &mut Server) -> Value {
        let message = server.next().await.unwrap().unwrap();
        serde_json::from_str(message.to_text().unwrap()).unwrap()
    }

    /// Accept one client and read its Identify.
    async fn greet(listener: &TcpListener) -> Server {
        let (stream, _) = listener.accept().await.unwrap();
        let mut server = accept_async(stream).await.unwrap();
        let auth = json!({ "salt": SALT, "challenge": CHALLENGE });
        say(
            &mut server,
            json!({ "op": 0, "d": { "rpcVersion": 1, "authentication": auth } }),
        )
        .await;
        let identify = hear(&mut server).await;
        assert_eq!(identify["op"], 1);
        assert_eq!(identify["d"]["authentication"], AUTH);
        server
    }

    async fn identify(listener: &TcpListener) -> Server {
        let mut server = greet(listener).await;
        say(
            &mut server,
            json!({ "op": 2, "d": { "negotiatedRpcVersion": 1 } }),
        )
        .await;
        server
    }

    /// Fails, rather than hangs, when nothing comes back.
    async fn reconnected(listener: &TcpListener) -> Server {
        timeout(TIMEOUT, identify(listener))
            .await
            .expect("never reconnected")
    }

    fn answer(id: &Value, data: Value) -> Value {
        json!({ "op": 7, "d": {
            "requestId": id,
            "requestStatus": { "result": true, "code": 100 },
            "responseData": data,
        }})
    }

    async fn reach(state: &mut watch::Receiver<Connection>, wanted: Connection) {
        timeout(TIMEOUT, state.wait_for(|s| *s == wanted))
            .await
            .expect("state never reached")
            .unwrap();
    }

    /// Drains what the client had sent, up to the end of the socket.
    async fn closed(server: &mut Server) {
        let drain = async { while let Some(Ok(Message::Text(_))) = server.next().await {} };
        timeout(TIMEOUT, drain).await.expect("still open");
    }

    #[tokio::test]
    async fn identifies_answers_and_delivers_events_then_closes_on_drop() {
        let (listener, settings) = listen().await;
        let (client, mut events, mut state) = ObsClient::start(settings);
        let early = client.send("GetVersion", json!({})).await;
        assert_eq!(early, Err(dropped("not connected to OBS")));

        let mut server = identify(&listener).await;
        reach(&mut state, Connection::Identified).await;

        let obs = async {
            let first = hear(&mut server).await;
            assert_eq!(first["d"]["requestType"], "GetVersion");
            let second = hear(&mut server).await;
            say(
                &mut server,
                json!({ "op": 5, "d": { "eventType": "SceneListChanged" } }),
            )
            .await;
            say(&mut server, answer(&json!("999"), json!({}))).await;
            // Out of order: matched by id, not by arrival.
            say(&mut server, answer(&second["d"]["requestId"], Value::Null)).await;
            say(
                &mut server,
                answer(&first["d"]["requestId"], json!({ "obsVersion": "32.1.1" })),
            )
            .await;
        };
        let (version, sent, ()) = tokio::join!(
            client.call::<super::super::ObsVersion>("GetVersion", json!({})),
            client.send("SetCurrentProgramScene", json!({})),
            obs,
        );
        assert_eq!(version.unwrap().obs_version, "32.1.1");
        assert_eq!(sent, Ok(()));
        assert_eq!(events.recv().await, Some(ObsEvent::SceneListChanged));

        drop(client);
        closed(&mut server).await;
        assert_eq!(events.recv().await, None, "the task is gone");
    }

    #[tokio::test]
    async fn an_unanswered_request_times_out_and_reconnects() {
        let (listener, settings) = listen().await;
        let (client, _events, mut state) = ObsClient::start_with(settings, LIMIT);

        let mut server = identify(&listener).await;
        // Twice, to show that identify resets the backoff to its first step.
        for _ in 0..2 {
            reach(&mut state, Connection::Identified).await;
            let (one, two) = tokio::join!(
                client.send("GetVersion", json!({})),
                client.send("GetStats", json!({})),
            );
            assert_eq!(one, Err(ObsError::TimedOut));
            assert_eq!(two, Err(ObsError::TimedOut));
            closed(&mut server).await;
            assert!(!state.borrow().is_usable());

            // Skip the backoff. Only paused while no socket I/O is pending.
            tokio::time::pause();
            tokio::time::advance(Duration::from_millis(501)).await;
            tokio::time::resume();
            server = timeout(Duration::from_millis(300), identify(&listener))
                .await
                .expect("backoff was not reset");
        }
    }

    #[tokio::test]
    async fn a_refused_connection_is_reported() {
        let (listener, settings) = listen().await;
        drop(listener);
        let (_client, _events, mut state) = ObsClient::start(settings);
        // Which of the two depends on whether OBS is running on this machine.
        let refused = timeout(
            TIMEOUT,
            state.wait_for(|s| {
                matches!(
                    s,
                    Connection::Disconnected(
                        DisconnectReason::Refused | DisconnectReason::ServerDisabled
                    )
                )
            }),
        );
        refused.await.expect("never refused").unwrap();
    }

    #[tokio::test]
    async fn a_silent_handshake_times_out() {
        let (listener, settings) = listen().await;
        let (_client, _events, mut state) = ObsClient::start_with(settings, LIMIT);
        let _silent = listener.accept().await.unwrap();
        let reason = DisconnectReason::from(ObsError::TimedOut);
        reach(&mut state, Connection::Disconnected(reason)).await;
    }

    #[tokio::test]
    async fn a_wrong_password_is_put_right_without_a_restart() {
        let (listener, settings) = listen().await;
        let wrong = ObsSettings {
            password: "wrong".into(),
            ..settings.clone()
        };
        let (client, mut events, mut state) = ObsClient::start(wrong);
        let (stream, _) = listener.accept().await.unwrap();
        let mut server = accept_async(stream).await.unwrap();
        let auth = json!({ "salt": SALT, "challenge": CHALLENGE });
        say(
            &mut server,
            json!({ "op": 0, "d": { "rpcVersion": 1, "authentication": auth } }),
        )
        .await;
        assert_ne!(hear(&mut server).await["d"]["authentication"], AUTH);
        let close = CloseFrame {
            code: 4009.into(),
            reason: "Authentication failed.".into(),
        };
        server.close(Some(close)).await.unwrap();
        let failed = Connection::Disconnected(DisconnectReason::AuthFailed);
        reach(&mut state, failed).await;

        client.reconnect(settings.clone());
        let mut server = reconnected(&listener).await;
        reach(&mut state, Connection::Identified).await;
        say(
            &mut server,
            json!({ "op": 5, "d": { "eventType": "SceneListChanged" } }),
        )
        .await;
        assert_eq!(events.recv().await, Some(ObsEvent::SceneListChanged));

        // A live connection is dropped before the new one is made.
        client.reconnect(settings);
        closed(&mut server).await;
        let _again = reconnected(&listener).await;
        reach(&mut state, Connection::Identified).await;
    }

    #[tokio::test]
    async fn close_4009_stops_retrying_before_or_after_identified() {
        for identified in [false, true] {
            let (listener, settings) = listen().await;
            let (_client, _events, mut state) = ObsClient::start(settings);
            let mut server = if identified {
                identify(&listener).await
            } else {
                greet(&listener).await
            };
            server
                .close(Some(CloseFrame {
                    code: 4009.into(),
                    reason: "Authentication failed.".into(),
                }))
                .await
                .unwrap();
            reach(
                &mut state,
                Connection::Disconnected(DisconnectReason::AuthFailed),
            )
            .await;
            // Longer than the first backoff.
            let again = timeout(Duration::from_secs(1), listener.accept()).await;
            assert!(again.is_err(), "still retrying");
        }
    }
}
