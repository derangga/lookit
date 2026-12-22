//! The transport's E channel, and §4's retry/escape decision. Everything above
//! this module sees these cases, never a library error.

use std::time::Duration;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ObsError {
    /// OBS is running but its WebSocket server is switched off.
    ServerDisabled,
    /// Nothing is listening. OBS is probably not running.
    Refused,
    /// The password is wrong.
    AuthFailed,
    /// A request reached OBS and came back refused.
    RequestFailed { code: i64, comment: Option<String> },
    /// The socket died for some other reason.
    Dropped(String),
    /// OBS did not answer in time. The connection is treated as dropped.
    TimedOut,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DisconnectReason {
    /// Never connected yet this run.
    NotStarted,
    Refused,
    /// Retryable, but the user has to act.
    ServerDisabled,
    /// Not retryable: a wrong password never becomes right.
    AuthFailed,
    Dropped(String),
}

impl DisconnectReason {
    pub fn is_retryable(&self) -> bool {
        *self != Self::AuthFailed
    }

    /// Each says what to do about it.
    pub fn message(&self) -> String {
        match self {
            Self::NotStarted => "Not connected to OBS".into(),
            Self::Refused => "Waiting for OBS to start".into(),
            Self::ServerDisabled => "Enable OBS → Tools → WebSocket Server Settings".into(),
            Self::AuthFailed => "Wrong password — fix obs.password in the config".into(),
            Self::Dropped(detail) => format!("Reconnecting to OBS — {detail}"),
        }
    }
}

impl From<ObsError> for DisconnectReason {
    fn from(error: ObsError) -> Self {
        match error {
            ObsError::Refused => Self::Refused,
            ObsError::ServerDisabled => Self::ServerDisabled,
            ObsError::AuthFailed => Self::AuthFailed,
            ObsError::Dropped(detail) => Self::Dropped(detail),
            ObsError::TimedOut => Self::Dropped("OBS did not answer in time".into()),
            ObsError::RequestFailed { code, comment } => {
                let comment = comment.map(|c| format!(": {c}")).unwrap_or_default();
                Self::Dropped(format!("request failed ({code}){comment}"))
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Connection {
    Disconnected(DisconnectReason),
    Connecting,
    Identified,
}

impl Connection {
    pub fn is_usable(&self) -> bool {
        *self == Self::Identified
    }

    pub fn message(&self) -> String {
        match self {
            Self::Identified => "Connected to OBS".into(),
            Self::Connecting => "Connecting to OBS…".into(),
            Self::Disconnected(reason) => reason.message(),
        }
    }
}

/// obs-websocket closes with this when Identify carries the wrong auth, and the
/// close code is the only thing that says so.
const AUTHENTICATION_FAILED: u16 = 4009;

/// What a socket failure means. A disabled server and an absent OBS are both
/// refused connections; only whether OBS is running separates them.
pub fn transport_failure(
    close_code: Option<u16>,
    connect_refused: bool,
    obs_running: bool,
    detail: &str,
) -> ObsError {
    if close_code == Some(AUTHENTICATION_FAILED) {
        ObsError::AuthFailed
    } else if !connect_refused {
        ObsError::Dropped(detail.into())
    } else if obs_running {
        ObsError::ServerDisabled
    } else {
        ObsError::Refused
    }
}

/// How long to wait before reconnecting, or `None` to stop trying.
pub fn retry_delay(reason: &DisconnectReason, attempt: u32) -> Option<Duration> {
    match reason {
        DisconnectReason::AuthFailed => None,
        // The user has to click something, so fast polling is noise.
        DisconnectReason::ServerDisabled => Some(Duration::from_secs(5)),
        // 0.5s doubling to 10s: starting OBS feels instant.
        _ => Some(Duration::from_millis((500 << attempt.min(5)).min(10_000))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_identify_makes_it_usable_and_only_auth_is_final() {
        assert!(!DisconnectReason::AuthFailed.is_retryable());
        assert!(DisconnectReason::Refused.is_retryable());
        assert!(DisconnectReason::ServerDisabled.is_retryable());
        assert!(Connection::Identified.is_usable());
        assert!(!Connection::Connecting.is_usable());
    }

    #[test]
    fn a_socket_failure_is_classified() {
        assert_eq!(
            transport_failure(Some(4009), false, true, ""),
            ObsError::AuthFailed
        );
        assert_eq!(transport_failure(None, true, false, ""), ObsError::Refused);
        assert_eq!(
            transport_failure(None, true, true, ""),
            ObsError::ServerDisabled
        );
        assert_eq!(
            transport_failure(Some(1000), false, true, "bye"),
            ObsError::Dropped("bye".into())
        );
    }

    #[test]
    fn retry_delays() {
        let delay = |reason, attempt| retry_delay(&reason, attempt).map(|d| d.as_millis());
        assert_eq!(delay(DisconnectReason::AuthFailed, 0), None);
        assert_eq!(delay(DisconnectReason::ServerDisabled, 0), Some(5_000));
        assert_eq!(delay(DisconnectReason::ServerDisabled, 9), Some(5_000));
        let ladder: Vec<_> = (0..7)
            .map(|attempt| delay(DisconnectReason::Refused, attempt).unwrap())
            .collect();
        assert_eq!(ladder, [500, 1_000, 2_000, 4_000, 8_000, 10_000, 10_000]);
        assert_eq!(delay(DisconnectReason::Refused, u32::MAX), Some(10_000));
        assert_eq!(
            delay(DisconnectReason::Dropped("x".into()), 30),
            Some(10_000)
        );
    }
}
