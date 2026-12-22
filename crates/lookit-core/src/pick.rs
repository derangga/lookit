//! Choosing which scene item is the Target. Asking OBS happens above.

use crate::{InputName, SceneItemSummary};

/// Each is an escape: the app becomes Unresolved and says why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TargetError {
    NoCaptureInScene,
    /// The choice is the user's.
    Ambiguous(Vec<InputName>),
}

/// `preferring` is only consulted for a real ambiguity, and is ignored when it
/// names something no longer in the scene: a stale preference must ask again.
pub fn pick_capture_item<'a>(
    items: &'a [SceneItemSummary],
    preferring: Option<&InputName>,
) -> Result<&'a SceneItemSummary, TargetError> {
    let captures: Vec<_> = items.iter().filter(|item| item.kind.is_capture()).collect();
    match captures[..] {
        [] => Err(TargetError::NoCaptureInScene),
        [only] => Ok(only),
        _ => captures
            .iter()
            .find(|item| Some(&item.input_name) == preferring)
            .copied()
            .ok_or_else(|| {
                TargetError::Ambiguous(captures.iter().map(|i| i.input_name.clone()).collect())
            }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{InputKind, SceneItemId};

    fn item(id: i64, name: &str, kind: &str) -> SceneItemSummary {
        SceneItemSummary {
            id: SceneItemId(id),
            input_name: InputName(name.into()),
            kind: InputKind(kind.into()),
        }
    }
    fn name(name: &str) -> InputName {
        InputName(name.into())
    }

    #[test]
    fn the_camera_is_never_picked() {
        let camera = item(1, "camera", "macos-avcapture");
        let chrome = item(2, "chrome", "screen_capture");
        assert_eq!(
            pick_capture_item(&[chrome.clone(), camera.clone()], None),
            Ok(&chrome)
        );
        assert_eq!(
            pick_capture_item(&[camera], Some(&name("camera"))),
            Err(TargetError::NoCaptureInScene),
            "preference or not"
        );
    }

    #[test]
    fn several_captures_are_the_users_choice() {
        let both = [
            item(3, "chrome", "screen_capture"),
            item(1, "terminal", "screen_capture"),
            item(5, "camera", "macos-avcapture"),
        ];
        let ambiguous = Err(TargetError::Ambiguous(vec![
            name("chrome"),
            name("terminal"),
        ]));
        assert_eq!(pick_capture_item(&both, None), ambiguous);
        assert_eq!(
            pick_capture_item(&both, Some(&name("gone"))),
            ambiguous,
            "stale asks again"
        );
        assert_eq!(
            pick_capture_item(&both, Some(&name("terminal"))),
            Ok(&both[1])
        );
        assert_eq!(
            pick_capture_item(&both[..1], Some(&name("terminal"))),
            Ok(&both[0])
        );
    }
}
