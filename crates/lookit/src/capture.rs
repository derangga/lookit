//! The boundary for input settings: OBS JSON to what is captured.

use serde_json::Value;

use crate::tracker::TargetError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowId(pub u32);

/// The UUID OBS saved. Unlike a window id it is never recycled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DisplayUuid(pub String);

/// Only what Lookit can zoom, so a bound tracker cannot hold anything else.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureSource {
    MacWindow(WindowId),
    MacDisplay(DisplayUuid),
}

/// macOS `screen_capture` uses `type` 0 = display, 1 = window, 2 = application.
/// OBS omits defaults, so an absent `type` is a display.
///
/// `input_kind` only names the failure: the settings alone decide, as in the
/// Swift app. Its `application` field is stale after a re-pick and never read.
pub fn capture_source(input_kind: &str, settings: &Value) -> Result<CaptureSource, TargetError> {
    let type_ = settings.get("type");
    let source = match type_.map_or(Some(0), Value::as_i64) {
        Some(0) => settings
            .get("display_uuid")
            .and_then(Value::as_str)
            .map(|uuid| CaptureSource::MacDisplay(DisplayUuid(uuid.to_owned()))),
        Some(1) => settings
            .get("window")
            .and_then(Value::as_u64)
            .and_then(|id| u32::try_from(id).ok())
            .map(|id| CaptureSource::MacWindow(WindowId(id))),
        _ => None,
    };
    source.ok_or_else(|| TargetError::UnsupportedCapture {
        kind: input_kind.to_owned(),
        type_: type_.and_then(Value::as_i64),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(settings: Value) -> Result<CaptureSource, TargetError> {
        capture_source("screen_capture", &settings)
    }
    fn window(id: u32) -> Result<CaptureSource, TargetError> {
        Ok(CaptureSource::MacWindow(WindowId(id)))
    }
    fn display(uuid: &str) -> Result<CaptureSource, TargetError> {
        Ok(CaptureSource::MacDisplay(DisplayUuid(uuid.into())))
    }
    fn unsupported(type_: Option<i64>) -> Result<CaptureSource, TargetError> {
        Err(TargetError::UnsupportedCapture {
            kind: "screen_capture".into(),
            type_,
        })
    }

    #[test]
    fn a_window_capture_yields_its_id() {
        let chrome = json!({"application": "com.google.Chrome", "display_uuid": "37D8",
                            "type": 1, "window": 384});
        assert_eq!(parse(chrome), window(384), "application is ignored");
        assert_eq!(parse(json!({"type": 1, "window": 37})), window(37));
    }

    #[test]
    fn a_display_capture_may_omit_its_type() {
        assert_eq!(
            parse(json!({"type": 0, "display_uuid": "37D8"})),
            display("37D8")
        );
        assert_eq!(parse(json!({"display_uuid": "37D8"})), display("37D8"));
    }

    #[test]
    fn the_rest_is_unsupported_and_says_which_type() {
        assert_eq!(parse(json!({"type": 0})), unsupported(Some(0)));
        assert_eq!(parse(json!({})), unsupported(None));
        assert_eq!(
            parse(json!({"type": 2, "application": "com.apple.Safari"})),
            unsupported(Some(2))
        );
        assert_eq!(parse(json!({"type": 1})), unsupported(Some(1)));
        assert_eq!(
            parse(json!({"type": 1, "window": 4_294_967_296_u64})),
            unsupported(Some(1))
        );
        assert_eq!(
            parse(json!({"type": "1", "display_uuid": "37D8"})),
            unsupported(None),
            "a mistyped type is not the default"
        );
    }
}
