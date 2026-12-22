//! §6 Boundary: obs-websocket JSON -> trusted types. Field names mirror OBS's
//! exactly, so the mapping is verifiable by eye.

use lookit_core::{InputKind, InputName, SceneItemId, SceneItemSummary, SceneName, SourceSize};
use serde::{Deserialize, Serialize};

/// A scene item's framing, as OBS models it. Only the crop and bounds are ever
/// changed; the rest is carried so a Pristine transform can be restored whole.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Transform {
    pub position_x: f64,
    pub position_y: f64,
    pub scale_x: f64,
    pub scale_y: f64,
    pub rotation: f64,
    pub alignment: i64,
    pub bounds_type: String,
    pub bounds_alignment: i64,
    pub bounds_width: f64,
    pub bounds_height: f64,
    pub crop_left: f64,
    pub crop_right: f64,
    pub crop_top: f64,
    pub crop_bottom: f64,
    pub source_width: f64,
    pub source_height: f64,
    pub width: f64,
    pub height: f64,
}

impl Transform {
    /// `None` when OBS reports a degenerate source, which it does for a capture
    /// whose window has gone. It can then never reach the framing math.
    pub fn source_size(&self) -> Option<SourceSize> {
        (self.source_width > 0.0 && self.source_height > 0.0).then_some(SourceSize {
            width: self.source_width,
            height: self.source_height,
        })
    }

    /// The rectangle the item occupies on the canvas, used as the bounds so
    /// cropping reframes the content without moving the item. A flip is in the
    /// scale's sign, so never in the size.
    pub fn display_size(&self) -> SourceSize {
        if self.bounds_type == "OBS_BOUNDS_NONE"
            || self.bounds_width <= 0.0
            || self.bounds_height <= 0.0
        {
            SourceSize {
                width: (self.source_width * self.scale_x).abs(),
                height: (self.source_height * self.scale_y).abs(),
            }
        } else {
            SourceSize {
                width: self.bounds_width,
                height: self.bounds_height,
            }
        }
    }
}

// Responses

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SceneItemListResponse {
    pub scene_items: Vec<SceneItemEntry>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SceneItemEntry {
    pub scene_item_id: i64,
    pub source_name: String,
    /// Null for groups and nested scenes, which must simply not be selected.
    pub input_kind: Option<String>,
}

impl SceneItemListResponse {
    pub fn summaries(&self) -> Vec<SceneItemSummary> {
        self.scene_items
            .iter()
            .map(|item| SceneItemSummary {
                id: SceneItemId(item.scene_item_id),
                input_name: InputName(item.source_name.clone()),
                kind: InputKind(item.input_kind.clone().unwrap_or_default()),
            })
            .collect()
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(try_from = "RawCurrentScene")]
pub struct CurrentSceneResponse {
    pub scene_name: SceneName,
}

/// obs-websocket 5.x sends `currentProgramSceneName`, later versions also
/// `sceneName`. Not a serde alias: that rejects a response carrying both.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawCurrentScene {
    scene_name: Option<String>,
    current_program_scene_name: Option<String>,
}

impl TryFrom<RawCurrentScene> for CurrentSceneResponse {
    type Error = &'static str;

    fn try_from(raw: RawCurrentScene) -> Result<Self, Self::Error> {
        let name = raw.scene_name.or(raw.current_program_scene_name);
        Ok(Self {
            scene_name: SceneName(name.ok_or("no scene name")?),
        })
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ObsVersion {
    pub obs_version: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SceneListResponse {
    pub current_program_scene_name: Option<String>,
    pub scenes: Vec<SceneEntry>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SceneEntry {
    pub scene_name: String,
    pub scene_index: i64,
}

impl SceneListResponse {
    /// Top first, as OBS shows them: `sceneIndex` counts up from the bottom.
    pub fn names(&self) -> Vec<SceneName> {
        let mut scenes: Vec<_> = self.scenes.iter().collect();
        scenes.sort_by_key(|scene| -scene.scene_index);
        scenes
            .iter()
            .map(|scene| SceneName(scene.scene_name.clone()))
            .collect()
    }

    pub fn current(&self) -> Option<SceneName> {
        self.current_program_scene_name.clone().map(SceneName)
    }
}

/// The canvas. `base`, not `output`: scene items are laid out on it.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoSettingsResponse {
    pub base_width: i64,
    pub base_height: i64,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScreenshotResponse {
    /// A `data:image/jpg;base64,` URI, not raw bytes.
    pub image_data: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SceneItemTransformResponse {
    pub scene_item_transform: Transform,
}

/// `input_settings` stays raw: its shape depends on the kind, and `capture`
/// parses it. OBS omits every setting still at its default.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InputSettingsResponse {
    pub input_kind: String,
    pub input_settings: serde_json::Value,
}

// Requests

/// For requests that take no arguments. Encodes as `{}`.
#[derive(Clone, Copy, Debug, Serialize)]
pub struct NoBody {}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SceneRequest {
    pub scene_name: String,
}

impl SceneRequest {
    pub fn new(scene: &SceneName) -> Self {
        Self {
            scene_name: scene.0.clone(),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InputRequest {
    pub input_name: String,
}

impl InputRequest {
    pub fn new(input: &InputName) -> Self {
        Self {
            input_name: input.0.clone(),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SceneItemRequest {
    pub scene_name: String,
    pub scene_item_id: i64,
}

impl SceneItemRequest {
    pub fn new(scene: &SceneName, item: SceneItemId) -> Self {
        Self {
            scene_name: scene.0.clone(),
            scene_item_id: item.0,
        }
    }
}

/// A composited frame of a scene, so the crop is in the picture. Twice the HUD
/// preview's width, for Retina.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScreenshotRequest {
    pub source_name: String,
    pub image_format: &'static str,
    pub image_width: u32,
    pub image_compression_quality: u32,
}

impl ScreenshotRequest {
    pub fn new(scene: &SceneName) -> Self {
        Self {
            source_name: scene.0.clone(),
            image_format: "jpg",
            image_width: 560,
            image_compression_quality: 60,
        }
    }
}

/// `SetSceneItemTransform`, the only write ever made to a scene item. OBS merges,
/// so fields not carried here are left alone.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetSceneItemTransform {
    pub scene_name: String,
    pub scene_item_id: i64,
    pub scene_item_transform: Transform,
}

impl SetSceneItemTransform {
    pub fn new(scene: &SceneName, item: SceneItemId, mut transform: Transform) -> Self {
        // OBS reads back 0 for the bounds of an unbounded item but refuses to be
        // written anything below 1. The bounds type leaves the sizes inert.
        if transform.bounds_width < 1.0 || transform.bounds_height < 1.0 {
            let display = transform.display_size();
            transform.bounds_width = display.width.max(1.0);
            transform.bounds_height = display.height.max(1.0);
        }
        Self {
            scene_name: scene.0.clone(),
            scene_item_id: item.0,
            scene_item_transform: transform,
        }
    }
}

// Events

/// The op 5 events acted on. The rest are dropped at the boundary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ObsEvent {
    SceneChanged(SceneName),
    /// The list is re-read rather than patched, so this carries nothing.
    SceneListChanged,
}

#[cfg(test)]
mod tests {
    use super::*;
    use lookit_core::pick_capture_item;

    fn decode<T: serde::de::DeserializeOwned>(json: &str) -> Option<T> {
        serde_json::from_str(json).ok()
    }

    fn sample() -> Transform {
        decode::<SceneItemTransformResponse>(
            r#"{"sceneItemTransform":{
              "positionX":0,"positionY":0,"scaleX":1,"scaleY":1,"rotation":0,
              "alignment":5,"boundsType":"OBS_BOUNDS_SCALE_INNER","boundsAlignment":0,
              "boundsWidth":2992,"boundsHeight":1858,
              "cropLeft":0,"cropRight":0,"cropTop":0,"cropBottom":0,
              "sourceWidth":2940,"sourceHeight":1912,"width":2992,"height":1858}}"#,
        )
        .unwrap()
        .scene_item_transform
    }

    #[test]
    fn the_real_scene_shape_picks_chrome() {
        let list: SceneItemListResponse = decode(
            r#"{"sceneItems":[
              {"sceneItemId":1,"sourceName":"camera","inputKind":"macos-avcapture"},
              {"sceneItemId":2,"sourceName":"chrome","inputKind":"screen_capture"},
              {"sceneItemId":3,"sourceName":"a group","inputKind":null}
            ]}"#,
        )
        .unwrap();
        let summaries = list.summaries();
        assert_eq!(summaries.len(), 3, "summaries preserve every item");
        let picked = pick_capture_item(&summaries, None).unwrap();
        assert_eq!(picked.input_name, InputName("chrome".into()));
        assert_eq!(picked.id, SceneItemId(2));
    }

    #[test]
    fn either_scene_name_field_is_accepted() {
        let name = |json| decode::<CurrentSceneResponse>(json).map(|r| r.scene_name.0);
        assert_eq!(
            name(r#"{"currentProgramSceneName":"Scene Browser"}"#).as_deref(),
            Some("Scene Browser")
        );
        assert_eq!(
            name(r#"{"sceneName":"Scene Terminal"}"#).as_deref(),
            Some("Scene Terminal")
        );
        assert_eq!(
            name(r#"{"sceneName":"a","currentProgramSceneName":"a"}"#).as_deref(),
            Some("a")
        );
        assert_eq!(name(r#"{"somethingElse":"x"}"#), None);
    }

    #[test]
    fn transform_sizes() {
        let transform = sample();
        assert_eq!(
            transform.source_size(),
            Some(SourceSize {
                width: 2940.0,
                height: 1912.0
            })
        );
        assert_eq!(transform.display_size().width, 2992.0, "bounds win");

        let mut degenerate = sample();
        degenerate.source_width = 0.0;
        assert_eq!(degenerate.source_size(), None);

        let mut unbounded = sample();
        unbounded.bounds_type = "OBS_BOUNDS_NONE".into();
        unbounded.scale_x = 0.5;
        assert_eq!(unbounded.display_size().width, 1470.0, "source x scale");

        unbounded.scale_x = -0.5;
        unbounded.scale_y = -1.0;
        assert_eq!(
            unbounded.display_size(),
            SourceSize {
                width: 1470.0,
                height: 1912.0
            },
            "flipped"
        );
    }

    #[test]
    fn scenes_are_listed_top_down() {
        let list: SceneListResponse = decode(
            r#"{"currentProgramSceneName":"Demo",
            "scenes":[{"sceneName":"Idle","sceneIndex":0},{"sceneName":"Demo","sceneIndex":1}]}"#,
        )
        .unwrap();
        assert_eq!(
            list.names(),
            [SceneName("Demo".into()), SceneName("Idle".into())]
        );
        assert_eq!(list.current(), Some(SceneName("Demo".into())));
    }

    #[test]
    fn bounds_below_one_are_replaced_on_write() {
        let scene = SceneName("Scene".into());
        let write = |t| SetSceneItemTransform::new(&scene, SceneItemId(4), t).scene_item_transform;

        let mut unbounded = sample();
        unbounded.bounds_type = "OBS_BOUNDS_NONE".into();
        unbounded.bounds_width = 0.0;
        unbounded.bounds_height = 0.0;
        let replayed = write(unbounded.clone());
        assert_eq!(
            (replayed.bounds_width, replayed.bounds_height),
            (2940.0, 1912.0),
            "a pristine with no bounds is written back with bounds OBS will accept"
        );
        assert_eq!(
            replayed,
            Transform {
                bounds_width: 2940.0,
                bounds_height: 1912.0,
                ..unbounded
            },
            "and is otherwise the user's transform"
        );
        assert_eq!(write(sample()), sample(), "a bounded item is left alone");
    }

    #[test]
    fn requests_use_obs_field_names() {
        let request = SetSceneItemTransform::new(&SceneName("S".into()), SceneItemId(2), sample());
        let json = serde_json::to_value(request).unwrap();
        assert_eq!(json["sceneName"], "S");
        assert_eq!(json["sceneItemId"], 2);
        assert_eq!(json["sceneItemTransform"]["boundsWidth"], 2992.0);
        assert_eq!(serde_json::to_string(&NoBody {}).unwrap(), "{}");
    }
}
