//! §6 Boundary: `restore.json` <-> [`Pristine`] (ADR 0002). The field names are
//! the Swift app's, which may have left the file behind.

use std::fs::{self, File};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use lookit_core::{InputName, SceneItemId, SceneName};
use serde::{Deserialize, Serialize};

use crate::obs::Transform;

/// A Target's framing as the user arranged it, before Lookit touched anything.
#[derive(Clone, Debug, PartialEq)]
pub struct Pristine {
    pub scene: SceneName,
    pub item_id: SceneItemId,
    /// For a human reading the file. Restoration keys off scene and item id.
    pub input_name: InputName,
    pub transform: Transform,
}

/// The file's shape. The core has no serde, so its ids are wrapped here.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    input_name: String,
    item_id: i64,
    scene: String,
    transform: Transform,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JournalError {
    /// No journal, no zoom: the caller must refuse.
    WriteFailed(String),
    /// Kept on disk, as the only evidence of the layout.
    Corrupt(String),
    DeleteFailed(String),
    /// Another scene item is still held.
    StillHeld(InputName),
}

impl JournalError {
    pub fn message(&self) -> String {
        match self {
            Self::WriteFailed(detail) => {
                format!("Cannot save your layout, so not zooming — {detail}")
            }
            Self::Corrupt(detail) => format!("The saved layout is unreadable — {detail}"),
            Self::DeleteFailed(detail) => format!("Could not clear the saved layout — {detail}"),
            Self::StillHeld(name) => format!("Still restoring {} — not zooming yet", name.0),
        }
    }
}

pub struct Journal {
    path: PathBuf,
}

impl Journal {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// `None` when there is nothing to restore.
    pub fn read(&self) -> Result<Option<Pristine>, JournalError> {
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(JournalError::Corrupt(error.to_string())),
        };
        let record: Record = serde_json::from_slice(&bytes)
            .map_err(|error| JournalError::Corrupt(error.to_string()))?;
        Ok(Some(Pristine {
            scene: SceneName(record.scene),
            item_id: SceneItemId(record.item_id),
            input_name: InputName(record.input_name),
            transform: record.transform,
        }))
    }

    /// Durable once this returns.
    pub fn write(&self, pristine: &Pristine) -> Result<(), JournalError> {
        self.replace(pristine)
            .map_err(|error| JournalError::WriteFailed(error.to_string()))
    }

    fn dir(&self) -> &Path {
        self.path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
    }

    fn replace(&self, pristine: &Pristine) -> io::Result<()> {
        // Through `Value`, whose maps are sorted, as Swift writes it.
        let value = serde_json::to_value(Record {
            input_name: pristine.input_name.0.clone(),
            item_id: pristine.item_id.0,
            scene: pristine.scene.0.clone(),
            transform: pristine.transform.clone(),
        })?;
        let bytes = serde_json::to_vec_pretty(&value)?;

        let dir = self.dir();
        fs::create_dir_all(dir)?;
        let fresh = matches!(self.path.try_exists(), Ok(false));
        let temp = self.path.with_extension("json.tmp");
        let renamed = File::create(&temp)
            .and_then(|mut file| {
                file.write_all(&bytes)?;
                file.sync_all()
            })
            .and_then(|()| fs::rename(&temp, &self.path));
        if renamed.is_err() {
            let _ = fs::remove_file(&temp);
        }
        renamed?;
        // The rename itself lives in the directory.
        let synced = sync_dir(dir);
        // A refused write must not leave a layout for a later launch to restore.
        if synced.is_err() && fresh {
            let _ = fs::remove_file(&self.path);
        }
        synced
    }

    /// A missing journal is not an error.
    pub fn delete(&self) -> Result<(), JournalError> {
        match fs::remove_file(&self.path) {
            // Best effort: the file is gone either way.
            Ok(()) => {
                let _ = sync_dir(self.dir());
                Ok(())
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(JournalError::DeleteFailed(error.to_string())),
        }
    }
}

/// Makes a rename or removal inside `dir` durable. Only unix can.
fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// What Swift's `JSONEncoder` (prettyPrinted, sortedKeys) writes.
    const SWIFT: &str = r#"{
  "inputName" : "chrome",
  "itemId" : 2,
  "scene" : "Scene Browser",
  "transform" : {
    "alignment" : 5,
    "boundsAlignment" : 0,
    "boundsHeight" : 1858,
    "boundsType" : "OBS_BOUNDS_SCALE_INNER",
    "boundsWidth" : 2992,
    "cropBottom" : 0,
    "cropLeft" : 0,
    "cropRight" : 0,
    "cropTop" : 0,
    "height" : 1858,
    "positionX" : 0,
    "positionY" : 0,
    "rotation" : 0,
    "scaleX" : 1,
    "scaleY" : 1,
    "sourceHeight" : 1912,
    "sourceWidth" : 2940,
    "width" : 2992
  }
}"#;

    pub(crate) struct TempDir(pub PathBuf);

    impl TempDir {
        pub(crate) fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("lookit-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        pub(crate) fn journal(&self) -> Journal {
            Journal::new(self.path())
        }

        pub(crate) fn path(&self) -> PathBuf {
            self.0.join("restore.json")
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    pub(crate) fn sample() -> Pristine {
        Pristine {
            scene: SceneName("Scene Browser".into()),
            item_id: SceneItemId(2),
            input_name: InputName("chrome".into()),
            transform: Transform {
                position_x: 0.0,
                position_y: 0.0,
                scale_x: 1.0,
                scale_y: 1.0,
                rotation: 0.0,
                alignment: 5,
                bounds_type: "OBS_BOUNDS_SCALE_INNER".into(),
                bounds_alignment: 0,
                bounds_width: 2992.0,
                bounds_height: 1858.0,
                crop_left: 0.0,
                crop_right: 0.0,
                crop_top: 0.0,
                crop_bottom: 0.0,
                source_width: 2940.0,
                source_height: 1912.0,
                width: 2992.0,
                height: 1858.0,
            },
        }
    }

    #[test]
    fn a_journal_the_swift_app_wrote_reads_back() {
        let dir = TempDir::new("swift");
        fs::write(dir.path(), SWIFT).unwrap();
        assert_eq!(dir.journal().read(), Ok(Some(sample())));
    }

    #[test]
    fn a_journal_round_trips_in_a_shape_swift_can_read() {
        let dir = TempDir::new("roundtrip");
        // A directory that does not exist yet.
        let journal = Journal::new(dir.0.join("lookit/restore.json"));
        assert_eq!(journal.read(), Ok(None));

        journal.write(&sample()).unwrap();
        assert_eq!(journal.read(), Ok(Some(sample())));
        // Same keys in the same order; only the spacing and `.0` differ.
        let written = fs::read_to_string(dir.0.join("lookit/restore.json")).unwrap();
        let normalised = written.replace("\": ", "\" : ").replace(".0,", ",");
        assert_eq!(normalised.replace(".0\n", "\n"), SWIFT);

        journal.delete().unwrap();
        assert_eq!(journal.read(), Ok(None));
        assert_eq!(journal.delete(), Ok(()), "deleting a missing journal");
    }

    #[test]
    fn a_corrupt_journal_is_reported_and_kept() {
        let dir = TempDir::new("corrupt");
        fs::write(dir.path(), "{ half written").unwrap();
        assert!(matches!(
            dir.journal().read(),
            Err(JournalError::Corrupt(_))
        ));
        assert!(dir.path().exists());
    }

    #[test]
    fn a_failed_write_leaves_no_temp_file() {
        let dir = TempDir::new("unwritable");
        // The rename fails, after the temp file is already written.
        fs::create_dir_all(dir.path().join("occupied")).unwrap();
        assert!(matches!(
            dir.journal().write(&sample()),
            Err(JournalError::WriteFailed(_))
        ));
        let left: Vec<_> = fs::read_dir(&dir.0)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, ["restore.json"]);

        // The parent is a file.
        fs::write(dir.0.join("file"), "").unwrap();
        let journal = Journal::new(dir.0.join("file/restore.json"));
        assert!(matches!(
            journal.write(&sample()),
            Err(JournalError::WriteFailed(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_directory_sync_leaves_no_new_journal() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = TempDir::new("unsynced");
        let mode = |mode| fs::set_permissions(&dir.0, fs::Permissions::from_mode(mode)).unwrap();
        // Writable but not readable: the rename works, opening to sync does not.
        mode(0o300);
        if File::open(&dir.0).is_ok() {
            return; // root ignores the mode
        }
        let fresh = dir.journal().write(&sample());
        let left = dir.path().exists();
        mode(0o700);
        dir.journal().write(&sample()).unwrap();
        mode(0o300);
        let again = dir.journal().write(&sample());
        let kept = dir.path().exists();
        mode(0o700);

        assert!(matches!(fresh, Err(JournalError::WriteFailed(_))));
        assert!(!left);
        assert!(matches!(again, Err(JournalError::WriteFailed(_))));
        assert!(kept, "an earlier journal stays");
    }
}
