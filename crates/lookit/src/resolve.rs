//! Finding the thing to zoom: OBS to a Target, or why there is none.

use std::collections::HashMap;

use lookit_core::{InputName, SceneName, pick_capture_item};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::capture::{CaptureSource, capture_source};
use crate::journal::Pristine;
use crate::obs::{
    CurrentSceneResponse, DisconnectReason, InputRequest, InputSettingsResponse, NoBody, ObsClient,
    ObsError, ObsSettings, SceneItemListResponse, SceneItemRequest, SceneItemTransformResponse,
    SceneRequest,
};
use crate::tracker::{TargetError, Tracker};

/// What the session asks of the connection. A trait so tests can answer with
/// JSON.
pub trait Requests {
    fn call<D: DeserializeOwned>(
        &self,
        request_type: &str,
        body: impl Serialize,
    ) -> impl Future<Output = Result<D, ObsError>>;

    fn reconnect(&self, settings: ObsSettings);
}

impl Requests for ObsClient {
    async fn call<D: DeserializeOwned>(
        &self,
        request_type: &str,
        body: impl Serialize,
    ) -> Result<D, ObsError> {
        ObsClient::call(self, request_type, body).await
    }

    fn reconnect(&self, settings: ObsSettings) {
        ObsClient::reconnect(self, settings);
    }
}

#[derive(Debug)]
pub struct Resolved<B> {
    /// The framing as found just now. Only a Pristine if nothing of ours is on
    /// the item.
    pub target: Pristine,
    pub bound: B,
}

/// Why there is nothing to zoom.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UnresolvedReason {
    NotConnected,
    NoCaptureInScene,
    Ambiguous(Vec<InputName>),
    /// The captured window is gone, or the id was recycled to another app.
    WindowGone,
    DisplayGone,
    ApplicationCaptureUnsupported,
    GameCaptureUnsupported,
    PipeWireUnsupported,
    /// Wayland does not tell an app where the cursor is.
    SessionUnsupported,
    /// OBS's own `type` number, for a bug report.
    Unsupported(Option<i64>),
    DegenerateSource,
    /// The scene or item changed under us, usually. In OBS's words.
    ObsRefused(String),
}

impl UnresolvedReason {
    pub fn message(&self) -> String {
        match self {
            Self::NotConnected => "Not connected to OBS".into(),
            Self::NoCaptureInScene => "No screen capture in this scene".into(),
            Self::Ambiguous(names) => {
                let names: Vec<_> = names.iter().map(|name| name.0.as_str()).collect();
                format!("Several captures in this scene: {}", names.join(", "))
            }
            Self::WindowGone => "The captured window is gone — re-pick it in OBS".into(),
            Self::DisplayGone => "The captured display is gone — re-pick it in OBS".into(),
            Self::ApplicationCaptureUnsupported => {
                "Application capture is not supported yet".into()
            }
            Self::GameCaptureUnsupported => {
                "Game capture is not supported yet — use a window or display capture".into()
            }
            Self::PipeWireUnsupported => {
                "PipeWire captures are not supported — use Window Capture (Xcomposite) or \
                 Screen Capture (XSHM)"
                    .into()
            }
            Self::SessionUnsupported => "Zoom needs an X11 session, not Wayland".into(),
            Self::Unsupported(type_) => {
                let type_ = type_.map_or_else(|| "?".into(), |t| t.to_string());
                format!("This capture type is not supported yet (type {type_})")
            }
            Self::DegenerateSource => "OBS reports no size for this source".into(),
            Self::ObsRefused(detail) => format!("OBS refused: {detail}"),
        }
    }
}

impl From<ObsError> for UnresolvedReason {
    fn from(error: ObsError) -> Self {
        match error {
            ObsError::RequestFailed { .. } => {
                Self::ObsRefused(DisconnectReason::from(error).message())
            }
            _ => Self::NotConnected,
        }
    }
}

impl From<TargetError> for UnresolvedReason {
    fn from(error: TargetError) -> Self {
        match error {
            TargetError::NoCaptureInScene => Self::NoCaptureInScene,
            TargetError::Ambiguous(names) => Self::Ambiguous(names),
            TargetError::SourceNotFound => Self::WindowGone,
            TargetError::UnsupportedCapture { type_: Some(2), .. } => {
                Self::ApplicationCaptureUnsupported
            }
            TargetError::UnsupportedCapture { kind, .. } if kind == "game_capture" => {
                Self::GameCaptureUnsupported
            }
            TargetError::UnsupportedCapture { kind, .. } if kind.starts_with("pipewire-") => {
                Self::PipeWireUnsupported
            }
            TargetError::UnsupportedCapture { type_, .. } => Self::Unsupported(type_),
            TargetError::UnsupportedSession => Self::SessionUnsupported,
        }
    }
}

pub async fn program_scene(obs: &impl Requests) -> Result<SceneName, ObsError> {
    let current: CurrentSceneResponse = obs.call("GetCurrentProgramScene", NoBody {}).await?;
    Ok(current.scene_name)
}

pub async fn resolve_target<T: Tracker>(
    obs: &impl Requests,
    tracker: &T,
    preferring: &HashMap<SceneName, InputName>,
) -> Result<Resolved<T::Bound>, UnresolvedReason> {
    tracker.supported()?;
    let scene = program_scene(obs).await?;
    let list: SceneItemListResponse = obs
        .call("GetSceneItemList", SceneRequest::new(&scene))
        .await?;
    let items = list.summaries();
    let item = pick_capture_item(&items, preferring.get(&scene)).map_err(TargetError::from)?;

    let input: InputSettingsResponse = obs
        .call("GetInputSettings", InputRequest::new(&item.input_name))
        .await?;
    let source = capture_source(&input.input_kind, &input.input_settings)?;

    let response: SceneItemTransformResponse = obs
        .call(
            "GetSceneItemTransform",
            SceneItemRequest::new(&scene, item.id),
        )
        .await?;
    let transform = response.scene_item_transform;
    // OBS answers 0x0 for a capture whose window has gone.
    let size = transform
        .source_size()
        .ok_or(UnresolvedReason::DegenerateSource)?;

    let bound = tracker.bind(&source, size).map_err(|error| match error {
        TargetError::SourceNotFound
            if matches!(
                source,
                CaptureSource::MacDisplay(_)
                    | CaptureSource::WinMonitor(_)
                    | CaptureSource::X11Monitor { .. }
            ) =>
        {
            UnresolvedReason::DisplayGone
        }
        error => error.into(),
    })?;

    Ok(Resolved {
        target: Pristine {
            scene,
            item_id: item.id,
            input_name: item.input_name.clone(),
            transform,
        },
        bound,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::{Arc, Mutex, MutexGuard};
    use std::time::Duration;

    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;

    use lookit_core::{CaptureRect, Pointer, SceneItemId, ScreenPoint, SourceSize, map_cursor};
    use serde_json::{Value, json};

    use super::*;
    use crate::held::Obs;
    use crate::journal::tests::sample;
    use crate::obs::{SetSceneItemTransform, Transform};
    use crate::tracker::SourceGone;

    pub(crate) const BROWSER: &str = "Scene Browser";
    pub(crate) const TERMINAL: &str = "Scene Terminal";

    /// A 1496x929 window on a 2x display, filling its item.
    pub(crate) fn pristine() -> Transform {
        Transform {
            source_width: 2992.0,
            source_height: 1858.0,
            ..sample().transform
        }
    }

    fn item(id: i64, name: &str, kind: &str) -> Value {
        json!({"sceneItemId": id, "sourceName": name, "inputKind": kind})
    }

    pub(crate) struct State {
        pub program: String,
        pub items: HashMap<&'static str, Vec<Value>>,
        pub settings: Value,
        transforms: HashMap<(String, i64), Transform>,
        /// Every request, writes included, in order.
        pub log: Vec<(String, Value)>,
        /// Fails every request.
        pub fail: Option<ObsError>,
        pub refuse_writes: bool,
        /// Request types OBS answers with a refusal.
        pub refused: Vec<&'static str>,
        /// How long a screenshot takes to answer.
        pub shot_delay: Duration,
        /// Sent as every screenshot's data, in place of the scene's name.
        pub shot: Option<String>,
        pub window: Option<CaptureRect>,
        pub cursor: ScreenPoint,
        samples: usize,
    }

    /// OBS and the screen, all under the test's control.
    pub(crate) struct Rig(Mutex<State>);

    impl Rig {
        pub(crate) fn new() -> Arc<Self> {
            let camera = item(1, "camera", "macos-avcapture");
            let chrome = item(2, "chrome", "screen_capture");
            let terminal = item(7, "terminal", "screen_capture");
            Arc::new(Self(Mutex::new(State {
                program: BROWSER.into(),
                items: HashMap::from([(BROWSER, vec![camera, chrome]), (TERMINAL, vec![terminal])]),
                settings: json!({"type": 1, "window": 384}),
                transforms: HashMap::from([
                    ((BROWSER.into(), 2), pristine()),
                    ((BROWSER.into(), 7), pristine()),
                    ((TERMINAL.into(), 7), pristine()),
                ]),
                log: Vec::new(),
                fail: None,
                refuse_writes: false,
                refused: Vec::new(),
                shot_delay: Duration::ZERO,
                shot: None,
                window: CaptureRect::new(100.0, 60.0, 1496.0, 929.0, 2.0),
                // Dead centre.
                cursor: ScreenPoint { x: 848.0, y: 524.0 },
                samples: 0,
            })))
        }

        pub(crate) fn state(&self) -> MutexGuard<'_, State> {
            self.0.lock().unwrap()
        }

        pub(crate) fn add_second_capture(&self) {
            let terminal = item(7, "terminal", "screen_capture");
            self.state().items.get_mut(BROWSER).unwrap().push(terminal);
        }

        /// The item of a scene, as OBS has it now.
        pub(crate) fn transform(&self, scene: &str) -> Transform {
            let id = if scene == BROWSER { 2 } else { 7 };
            self.state().transforms[&(scene.into(), id)].clone()
        }

        pub(crate) fn edit(&self, scene: &str, edit: impl Fn(&mut Transform)) {
            let id = if scene == BROWSER { 2 } else { 7 };
            edit(
                self.state()
                    .transforms
                    .get_mut(&(scene.into(), id))
                    .unwrap(),
            );
        }

        pub(crate) fn writes(&self) -> Vec<(String, i64, Transform)> {
            self.state()
                .log
                .iter()
                .filter(|entry| entry.0 == "SetSceneItemTransform")
                .map(|(_, body)| {
                    (
                        body["sceneName"].as_str().unwrap().into(),
                        body["sceneItemId"].as_i64().unwrap(),
                        serde_json::from_value(body["sceneItemTransform"].clone()).unwrap(),
                    )
                })
                .collect()
        }

        pub(crate) fn samples(&self) -> usize {
            self.state().samples
        }
    }

    impl Obs for Rig {
        async fn set_transform(&self, frame: SetSceneItemTransform) -> Result<(), ObsError> {
            let mut state = self.state();
            if state.refuse_writes {
                return Err(ObsError::TimedOut);
            }
            let body = serde_json::to_value(&frame).unwrap();
            state.log.push(("SetSceneItemTransform".into(), body));
            let key = (frame.scene_name, frame.scene_item_id);
            state.transforms.insert(key, frame.scene_item_transform);
            Ok(())
        }
    }

    impl Requests for Rig {
        fn reconnect(&self, settings: ObsSettings) {
            let body = serde_json::json!({ "host": settings.host, "port": settings.port });
            self.state().log.push(("Reconnect".into(), body));
        }

        async fn call<D: DeserializeOwned>(
            &self,
            request_type: &str,
            body: impl Serialize,
        ) -> Result<D, ObsError> {
            let body = serde_json::to_value(body).unwrap();
            let delay = self.state().shot_delay;
            if request_type == "GetSourceScreenshot" {
                self.state().log.push((request_type.into(), body.clone()));
                tokio::time::sleep(delay).await;
            }
            let mut state = self.state();
            if request_type != "GetSourceScreenshot" {
                state.log.push((request_type.into(), body.clone()));
            }
            if let Some(error) = state.fail.clone() {
                return Err(error);
            }
            if state.refused.contains(&request_type) {
                return Err(ObsError::RequestFailed {
                    code: 600,
                    comment: None,
                });
            }
            let scene = body["sceneName"].as_str().unwrap_or_default();
            let response = match request_type {
                "GetCurrentProgramScene" => json!({"sceneName": state.program}),
                "GetSceneList" => json!({
                    "currentProgramSceneName": state.program,
                    "scenes": [
                        {"sceneName": TERMINAL, "sceneIndex": 0},
                        {"sceneName": BROWSER, "sceneIndex": 1},
                    ],
                }),
                "GetVideoSettings" => json!({"baseWidth": 2992, "baseHeight": 1858}),
                "SetCurrentProgramScene" => {
                    state.program = scene.into();
                    Value::Null
                }
                "GetSourceScreenshot" => {
                    let name = body["sourceName"].as_str().unwrap();
                    let data = state.shot.clone().unwrap_or_else(|| {
                        format!("data:image/jpg;base64,{}", STANDARD.encode(name))
                    });
                    json!({ "imageData": data })
                }
                "GetSceneItemList" => json!({"sceneItems": state.items[scene]}),
                "GetInputSettings" => {
                    json!({"inputKind": "screen_capture", "inputSettings": state.settings})
                }
                "GetSceneItemTransform" => {
                    let id = body["sceneItemId"].as_i64().unwrap();
                    json!({"sceneItemTransform": state.transforms[&(scene.into(), id)]})
                }
                other => panic!("unexpected {other}"),
            };
            Ok(serde_json::from_value(response).unwrap())
        }
    }

    impl Tracker for Arc<Rig> {
        type Bound = ();

        fn bind(&self, _: &CaptureSource, size: SourceSize) -> Result<(), TargetError> {
            self.state()
                .window
                .filter(|window| window.matches(size))
                .map(|_| ())
                .ok_or(TargetError::SourceNotFound)
        }

        fn sample(&self, _: &()) -> Result<Pointer, SourceGone> {
            let mut state = self.state();
            state.samples += 1;
            let window = state.window.ok_or(SourceGone)?;
            Ok(map_cursor(state.cursor, window))
        }
    }

    async fn resolve(rig: &Arc<Rig>) -> Result<Resolved<()>, UnresolvedReason> {
        resolve_target(&**rig, rig, &HashMap::new()).await
    }

    async fn reason(edit: impl Fn(&mut State)) -> UnresolvedReason {
        let rig = Rig::new();
        edit(&mut rig.state());
        resolve(&rig).await.unwrap_err()
    }

    #[tokio::test]
    async fn the_capture_of_the_program_scene_is_resolved() {
        let found = resolve(&Rig::new()).await.unwrap();
        assert_eq!(
            found.target,
            Pristine {
                scene: SceneName(BROWSER.into()),
                item_id: SceneItemId(2),
                input_name: InputName("chrome".into()),
                transform: pristine(),
            }
        );
    }

    #[tokio::test]
    async fn a_preference_settles_an_ambiguity() {
        let rig = Rig::new();
        rig.add_second_capture();
        let preferred = HashMap::from([(SceneName(BROWSER.into()), InputName("terminal".into()))]);
        let found = resolve_target(&*rig, &rig, &preferred).await.unwrap();
        assert_eq!(found.target.item_id, SceneItemId(7));
    }

    #[tokio::test]
    async fn an_unsupported_session_is_said_before_obs_is_asked() {
        struct Wayland;
        impl Tracker for Wayland {
            type Bound = ();
            fn supported(&self) -> Result<(), TargetError> {
                Err(TargetError::UnsupportedSession)
            }
            fn bind(&self, _: &CaptureSource, _: SourceSize) -> Result<(), TargetError> {
                unreachable!()
            }
            fn sample(&self, _: &()) -> Result<Pointer, SourceGone> {
                unreachable!()
            }
        }
        let rig = Rig::new();
        let found = resolve_target(&*rig, &Wayland, &HashMap::new()).await;
        assert_eq!(found.unwrap_err(), UnresolvedReason::SessionUnsupported);
        assert!(rig.state().log.is_empty());
    }

    #[tokio::test]
    async fn every_reason_there_is_nothing_to_zoom() {
        use UnresolvedReason as R;

        let dropped = ObsError::Dropped("x".into());
        assert_eq!(
            reason(|s| s.fail = Some(dropped.clone())).await,
            R::NotConnected
        );
        let refused = ObsError::RequestFailed {
            code: 600,
            comment: Some("No source".into()),
        };
        let detail = "Reconnecting to OBS — request failed (600): No source";
        assert_eq!(
            reason(|s| s.fail = Some(refused.clone())).await,
            R::ObsRefused(detail.into())
        );
        let camera_only = |s: &mut State| s.items.get_mut(BROWSER).unwrap().truncate(1);
        assert_eq!(reason(camera_only).await, R::NoCaptureInScene);

        let rig = Rig::new();
        rig.add_second_capture();
        let both = vec![InputName("chrome".into()), InputName("terminal".into())];
        let ambiguous = resolve(&rig).await.unwrap_err();
        assert_eq!(ambiguous, R::Ambiguous(both));
        assert_eq!(
            ambiguous.message(),
            "Several captures in this scene: chrome, terminal"
        );

        assert_eq!(reason(|s| s.window = None).await, R::WindowGone);
        let display = |s: &mut State| {
            s.settings = json!({"display_uuid": "37D8"});
            s.window = None;
        };
        assert_eq!(reason(display).await, R::DisplayGone);
        assert_eq!(
            reason(|s| s.settings = json!({"type": 2})).await,
            R::ApplicationCaptureUnsupported
        );
        let odd = reason(|s| s.settings = json!({"type": 7})).await;
        assert_eq!(odd, R::Unsupported(Some(7)));
        assert_eq!(
            odd.message(),
            "This capture type is not supported yet (type 7)"
        );
        let degenerate = |s: &mut State| {
            let key = (BROWSER.to_owned(), 2);
            s.transforms.get_mut(&key).unwrap().source_width = 0.0;
        };
        assert_eq!(reason(degenerate).await, R::DegenerateSource);
    }
}
