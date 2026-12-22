//! §6 Boundary: config.json -> Config.
//!
//! JSON has no comments, so the file lookit writes is COMPLETE: every key
//! present. That file is how a key name gets discovered.

mod keys;
mod watch;

pub use keys::{Keybinding, Keybindings, Modifiers, keybindings, parse_keybinding};
pub use watch::ConfigWatcher;

use std::ffi::OsString;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::{fmt, fs};

use serde::Serialize;
use serde_json::{Map, Value};

// Fields are declared in key order: that is what sorts the written file.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    pub dead_zone: f64,
    /// Signed and wide, like `port`, so an out-of-range value reaches
    /// `validated` and is clamped instead of rejecting the file.
    pub ease_ms: i64,
    pub hud: Hud,
    pub keys: Keys,
    pub obs: ObsSettings,
    /// How eagerly the shot closes on the cursor, per second.
    pub pan_rate: f64,
    pub stops: Vec<f64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Keys {
    pub reset: String,
    pub zoom_in: String,
    pub zoom_out: String,
}

#[derive(Clone, PartialEq, Eq, Serialize)]
pub struct ObsSettings {
    pub host: String,
    pub password: String,
    pub port: i64,
}

impl fmt::Debug for ObsSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ObsSettings")
            .field("host", &self.host)
            .field("port", &self.port)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct Hud {
    pub x: Option<f64>,
    pub y: Option<f64>,
}

impl Default for Keys {
    fn default() -> Self {
        // Windows reads plain ctrl+alt as AltGr, hence the shift.
        let modifiers = if cfg!(target_os = "macos") {
            "cmd+opt"
        } else {
            "ctrl+alt+shift"
        };
        Self {
            reset: format!("{modifiers}+0"),
            zoom_in: format!("{modifiers}+="),
            zoom_out: format!("{modifiers}+-"),
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            dead_zone: 0.6,
            ease_ms: 350,
            hud: Hud::default(),
            keys: Keys::default(),
            obs: ObsSettings {
                host: "127.0.0.1".into(),
                password: String::new(),
                port: 4455,
            },
            // ~35% of the remaining distance per 33ms tick: reads as a camera
            // move without the cursor outrunning the frame.
            pan_rate: 12.0,
            stops: vec![1.0, 1.5, 2.0, 3.0],
        }
    }
}

/// A knob that was clamped, a hotkey that did not parse, or a failed save.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigWarning {
    pub key: String,
    pub detail: String,
}

impl ConfigWarning {
    fn new(key: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            detail: detail.into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum ConfigLoad {
    /// Warnings may still describe clamped values.
    Loaded(Config, Vec<ConfigWarning>),
    /// No file existed, so defaults were written.
    Seeded(Config),
    /// Unreadable or malformed. The caller keeps its last-good config
    /// (invariant 6).
    Rejected(String),
}

pub fn load(path: &Path) -> ConfigLoad {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let config = Config::default();
            return match save(path, &config) {
                Ok(()) => ConfigLoad::Seeded(config),
                Err(warning) => ConfigLoad::Rejected(warning.detail),
            };
        }
        Err(error) => return ConfigLoad::Rejected(format!("could not read config: {error}")),
    };
    match parse(&bytes) {
        Ok(parsed) => {
            let (config, warnings) = validated(parsed);
            ConfigLoad::Loaded(config, warnings)
        }
        Err(reason) => ConfigLoad::Rejected(reason),
    }
}

/// A missing or null key is its default; a wrongly typed one is an error.
/// Lenient about absence, strict about nonsense.
fn parse(bytes: &[u8]) -> Result<Config, String> {
    // Windows editors add a byte order mark.
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    let root: Value =
        serde_json::from_slice(bytes).map_err(|error| format!("not valid JSON: {error}"))?;
    let root = root.as_object().ok_or("config should be an object")?;
    let d = Config::default();

    let hud = field(root, "hud", "an object", Map::new(), object)?;
    let keys = field(root, "keys", "an object", Map::new(), object)?;
    let obs = field(root, "obs", "an object", Map::new(), object)?;
    let coordinate = |v: &Value| v.as_f64().map(Some);

    Ok(Config {
        dead_zone: field(root, "deadZone", "a number", d.dead_zone, Value::as_f64)?,
        ease_ms: field(root, "easeMs", "a whole number", d.ease_ms, whole)?,
        hud: Hud {
            x: field(&hud, "hud.x", "a number", None, coordinate)?,
            y: field(&hud, "hud.y", "a number", None, coordinate)?,
        },
        keys: Keys {
            reset: field(&keys, "keys.reset", "a string", d.keys.reset, string)?,
            zoom_in: field(&keys, "keys.zoomIn", "a string", d.keys.zoom_in, string)?,
            zoom_out: field(&keys, "keys.zoomOut", "a string", d.keys.zoom_out, string)?,
        },
        obs: ObsSettings {
            host: field(&obs, "obs.host", "a string", d.obs.host, string)?,
            password: field(&obs, "obs.password", "a string", d.obs.password, string)?,
            port: field(&obs, "obs.port", "a whole number", d.obs.port, whole)?,
        },
        pan_rate: field(root, "panRate", "a number", d.pan_rate, Value::as_f64)?,
        stops: field(root, "stops", "an array of numbers", d.stops, |v| {
            v.as_array()?.iter().map(Value::as_f64).collect()
        })?,
    })
}

/// `name` is the dotted path for the message; its last part is the key.
fn field<T>(
    map: &Map<String, Value>,
    name: &str,
    expected: &str,
    default: T,
    read: impl Fn(&Value) -> Option<T>,
) -> Result<T, String> {
    let key = name.rsplit('.').next().unwrap_or(name);
    match map.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => read(value).ok_or_else(|| format!("{name} should be {expected}")),
    }
}

fn object(value: &Value) -> Option<Map<String, Value>> {
    value.as_object().cloned()
}

fn string(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

/// Swift accepts `350.0` for an integer, so this does too.
fn whole(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| {
        value
            .as_f64()
            .filter(|f| f.fract() == 0.0)
            .map(|f| f as i64)
    })
}

/// Clamp the knobs into ranges that work, reporting what changed. These are
/// tuned by hand during a live session, so a typo must not revert the rest.
pub fn validated(mut config: Config) -> (Config, Vec<ConfigWarning>) {
    let d = Config::default();
    let mut warnings = Vec::new();
    let mut warn = |key: &str, detail: &str| warnings.push(ConfigWarning::new(key, detail));

    let mut usable: Vec<f64> = config
        .stops
        .iter()
        .copied()
        .filter(|s| s.is_finite() && *s >= 1.0)
        .collect();
    usable.sort_by(f64::total_cmp);
    if usable.is_empty() {
        config.stops = d.stops;
        warn(
            "stops",
            "no usable stops (each must be >= 1.0); using defaults",
        );
    } else if usable != config.stops {
        config.stops = usable;
        warn("stops", "sorted and dropped stops below 1.0");
    }

    if !(1..=5000).contains(&config.ease_ms) {
        config.ease_ms = config.ease_ms.clamp(1, 5000);
        warn("easeMs", "clamped to 1...5000");
    }

    if !(0.0..=1.0).contains(&config.dead_zone) {
        config.dead_zone = if config.dead_zone.is_finite() {
            config.dead_zone.clamp(0.0, 1.0)
        } else {
            d.dead_zone
        };
        warn("deadZone", "clamped to 0...1");
    }

    // 0 turns the chase off and pans in lock-step, so the floor is 0.
    if !(0.0..=60.0).contains(&config.pan_rate) {
        config.pan_rate = if config.pan_rate.is_finite() {
            config.pan_rate.clamp(0.0, 60.0)
        } else {
            d.pan_rate
        };
        warn("panRate", "clamped to 0...60");
    }

    if !(1..=65535).contains(&config.obs.port) {
        config.obs.port = d.obs.port;
        warn("obs.port", "not a valid port; using 4455");
    }

    (config, warnings)
}

/// A failure only means the file is stale, so it is a warning to show.
///
/// shortcut: rewrites the whole file, so keys lookit does not know are dropped.
/// Merge instead if the file ever grows foreign keys.
pub fn save(path: &Path, config: &Config) -> Result<(), ConfigWarning> {
    write(path, config)
        .map_err(|error| ConfigWarning::new("config", format!("could not save: {error}")))
}

fn write(path: &Path, config: &Config) -> io::Result<()> {
    let json = serde_json::to_vec_pretty(config)?;
    // A symlinked config (dotfiles) must stay a link: replace what it points at.
    let target = match fs::canonicalize(path) {
        Ok(target) => target,
        // A dangling link (dotfiles not mounted) is not a missing file.
        Err(error) if path.is_symlink() => return Err(error),
        Err(_) => path.to_path_buf(),
    };
    if let Some(dir) = target.parent() {
        fs::create_dir_all(dir)?;
    }
    // One fixed name, so the next save clears what a killed one left behind,
    // password and all. A leftover would also keep its own permissions.
    let temp = target.with_extension("json.tmp");
    let _ = fs::remove_file(&temp);

    let written = (|| {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        // It holds the OBS password.
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&temp)?;
        file.write_all(&json)?;
        #[cfg(unix)]
        if let Ok(existing) = fs::metadata(&target) {
            file.set_permissions(existing.permissions())?;
        }
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, &target)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temp);
    }
    written
}

/// Where config.json lives. `None` if the environment names no home.
pub fn default_dir() -> Option<PathBuf> {
    dir_for(std::env::consts::OS, |name| std::env::var_os(name))
}

fn dir_for(os: &str, var: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let set = |name| var(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    let base = match os {
        "windows" => set("APPDATA"),
        // macOS keeps ~/.config so existing installs are found.
        "macos" => set("HOME").map(|home| home.join(".config")),
        _ => set("XDG_CONFIG_HOME").or_else(|| set("HOME").map(|home| home.join(".config"))),
    };
    base.map(|base| base.join("lookit"))
}

/// What differs between two configs, so a reload only redoes that work. The HUD
/// position is left out: lookit writes it itself on every drag.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ConfigChange {
    pub keys: bool,
    pub stops: bool,
    pub tuning: bool,
    pub obs: bool,
}

impl ConfigChange {
    pub fn is_empty(self) -> bool {
        self == Self::default()
    }
}

pub fn changes(old: &Config, new: &Config) -> ConfigChange {
    ConfigChange {
        keys: old.keys != new.keys,
        stops: old.stops != new.stops,
        tuning: old.ease_ms != new.ease_ms
            || old.dead_zone != new.dead_zone
            || old.pan_rate != new.pan_rate,
        obs: old.obs != new.obs,
    }
}

#[cfg(test)]
pub(crate) struct TempDir(pub PathBuf);

#[cfg(test)]
impl TempDir {
    pub fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("lookit-config-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

#[cfg(test)]
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shape Swift's encoder writes, with nothing at its default.
    const SWIFT: &str = r#"{
  "deadZone" : 0.5,
  "easeMs" : 200,
  "hud" : {
    "x" : 100,
    "y" : null
  },
  "keys" : {
    "reset" : "cmd+opt+0",
    "zoomIn" : "cmd+opt++",
    "zoomOut" : "cmd+opt+_"
  },
  "obs" : {
    "host" : "localhost",
    "password" : "hunter2",
    "port" : 4456
  },
  "panRate" : 8,
  "stops" : [
    1,
    2.5
  ]
}"#;

    fn parsed(json: &str) -> Config {
        parse(json.as_bytes()).unwrap()
    }

    #[test]
    fn a_file_the_swift_app_wrote_loads_unchanged() {
        let (config, warnings) = validated(parsed(SWIFT));
        assert_eq!(warnings, []);
        assert_eq!(config.dead_zone, 0.5);
        assert_eq!(config.ease_ms, 200);
        assert_eq!(
            config.hud,
            Hud {
                x: Some(100.0),
                y: None
            }
        );
        assert_eq!(config.keys.zoom_in, "cmd+opt++");
        assert_eq!(config.obs.host, "localhost");
        assert_eq!(config.obs.password, "hunter2");
        assert_eq!(config.obs.port, 4456);
        assert_eq!(config.pan_rate, 8.0);
        assert_eq!(config.stops, [1.0, 2.5]);
    }

    #[test]
    fn a_missing_or_null_key_is_its_default_and_unknown_keys_are_ignored() {
        let config = parsed(r#"{"easeMs": 200, "obs": {"port": null}, "hud": null, "new": 1}"#);
        assert_eq!(
            config,
            Config {
                ease_ms: 200,
                ..Config::default()
            }
        );
    }

    #[test]
    fn a_wrongly_typed_key_is_an_error_naming_it() {
        for (json, reason) in [
            (r#"{"easeMs": "fast"}"#, "easeMs should be a whole number"),
            (r#"{"easeMs": 350.5}"#, "easeMs should be a whole number"),
            (
                r#"{"obs": {"port": "x"}}"#,
                "obs.port should be a whole number",
            ),
            (r#"{"obs": 1}"#, "obs should be an object"),
            (
                r#"{"stops": [1, null]}"#,
                "stops should be an array of numbers",
            ),
            ("[]", "config should be an object"),
        ] {
            assert_eq!(parse(json.as_bytes()), Err(reason.to_owned()), "{json}");
        }
    }

    #[test]
    fn whole_floats_load_for_integers() {
        let config = parsed(r#"{"easeMs": 350.0, "obs": {"port": 4456.0}}"#);
        assert_eq!((config.ease_ms, config.obs.port), (350, 4456));
    }

    #[test]
    fn out_of_range_numbers_clamp_with_a_warning_each() {
        let mut config = Config {
            stops: vec![3.0, 1.0, 0.2, 2.0],
            ease_ms: 99_999,
            dead_zone: 4.2,
            pan_rate: -1.0,
            ..Config::default()
        };
        config.obs.port = 99_999;
        let (fixed, warnings) = validated(config);

        assert_eq!(fixed.stops, [1.0, 2.0, 3.0]);
        assert_eq!(fixed.ease_ms, 5000);
        assert_eq!(fixed.dead_zone, 1.0);
        assert_eq!(fixed.pan_rate, 0.0);
        assert_eq!(fixed.obs.port, 4455);
        assert_eq!(warnings.len(), 5);
        assert_eq!(validated(parsed(r#"{"easeMs": -5}"#)).0.ease_ms, 1);
    }

    #[test]
    fn an_unusable_stops_list_falls_back_and_says_so() {
        let (fixed, warnings) = validated(Config {
            stops: vec![0.5, 0.9],
            ..Config::default()
        });
        assert_eq!(fixed.stops, Config::default().stops);
        assert_eq!(warnings[0].key, "stops");
    }

    #[test]
    fn the_defaults_survive_validation_unchanged() {
        assert_eq!(validated(Config::default()), (Config::default(), vec![]));
    }

    #[test]
    fn a_missing_file_is_seeded_complete_sorted_and_reads_back() {
        let dir = TempDir::new("seed");
        let path = dir.0.join("nested/config.json");
        assert_eq!(load(&path), ConfigLoad::Seeded(Config::default()));
        assert_eq!(load(&path), ConfigLoad::Loaded(Config::default(), vec![]));

        let text = fs::read_to_string(&path).unwrap();
        let keys: Vec<&str> = text
            .lines()
            .filter_map(|line| line.trim().strip_prefix('"')?.split_once("\":"))
            .map(|(key, _)| key)
            .collect();
        assert_eq!(
            keys,
            [
                "deadZone", "easeMs", "hud", "x", "y", "keys", "reset", "zoomIn", "zoomOut", "obs",
                "host", "password", "port", "panRate", "stops"
            ]
        );
        assert!(text.contains(r#""x": null"#));
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn a_malformed_or_unreadable_file_is_rejected_in_one_line_and_left_alone() {
        let dir = TempDir::new("reject");
        let path = dir.0.join("config.json");
        fs::write(&path, "{ not json").unwrap();
        let ConfigLoad::Rejected(reason) = load(&path) else {
            panic!("malformed JSON must be rejected");
        };
        assert!(!reason.contains('\n'), "{reason}");
        assert_eq!(fs::read_to_string(&path).unwrap(), "{ not json");
        assert!(matches!(load(&dir.0), ConfigLoad::Rejected(_)));
    }

    #[cfg(unix)]
    #[test]
    fn saving_creates_private_files_and_keeps_existing_permissions_and_links() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let dir = TempDir::new("mode");
        let path = dir.0.join("config.json");

        save(&path, &Config::default()).unwrap();
        assert_eq!(mode(&path), 0o600);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        save(&path, &Config::default()).unwrap();
        assert_eq!(mode(&path), 0o644);

        let link = dir.0.join("link.json");
        symlink(&path, &link).unwrap();
        save(&link, &parsed(SWIFT)).unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(parsed(&fs::read_to_string(&path).unwrap()), parsed(SWIFT));
    }

    #[cfg(unix)]
    #[test]
    fn a_stale_temp_file_is_replaced_and_lends_no_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new("stale");
        let path = dir.0.join("config.json");
        let temp = dir.0.join("config.json.tmp");
        fs::write(&temp, "leftover").unwrap();
        fs::set_permissions(&temp, fs::Permissions::from_mode(0o644)).unwrap();

        save(&path, &Config::default()).unwrap();
        assert!(!temp.exists());
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_link_is_rejected_and_survives() {
        let dir = TempDir::new("dangling");
        let path = dir.0.join("config.json");
        std::os::unix::fs::symlink(dir.0.join("gone/config.json"), &path).unwrap();

        assert!(matches!(load(&path), ConfigLoad::Rejected(_)));
        assert!(save(&path, &Config::default()).is_err());
        assert!(path.is_symlink());
    }

    #[test]
    fn debug_output_never_carries_the_password() {
        assert!(!format!("{:?}", parsed(SWIFT)).contains("hunter2"));
    }

    #[test]
    fn each_os_has_its_directory() {
        let dir = |os, set: &[(&str, &str)]| {
            dir_for(os, |name| {
                set.iter().find(|(k, _)| *k == name).map(|(_, v)| v.into())
            })
        };
        let home = ("HOME", "/h");
        let xdg = ("XDG_CONFIG_HOME", "/x");
        assert_eq!(dir("macos", &[home, xdg]), Some("/h/.config/lookit".into()));
        assert_eq!(dir("linux", &[home, xdg]), Some("/x/lookit".into()));
        assert_eq!(dir("linux", &[home]), Some("/h/.config/lookit".into()));
        assert_eq!(
            dir("windows", &[("APPDATA", "/a")]),
            Some("/a/lookit".into())
        );
        assert_eq!(dir("linux", &[]), None);
    }

    #[test]
    fn only_what_needs_work_counts_as_a_change() {
        let base = Config::default();
        let changed = |edit: fn(&mut Config)| {
            let mut new = Config::default();
            edit(&mut new);
            changes(&base, &new)
        };
        let none = ConfigChange::default();

        assert!(changes(&base, &base).is_empty());
        // Saving the HUD position must not re-register the hotkeys.
        assert!(
            changed(|c| c.hud = Hud {
                x: Some(100.0),
                y: Some(200.0)
            })
            .is_empty()
        );
        assert_eq!(
            changed(|c| c.keys.zoom_in = "ctrl+shift+z".into()),
            ConfigChange { keys: true, ..none }
        );
        let tuning = ConfigChange {
            tuning: true,
            ..none
        };
        assert_eq!(changed(|c| c.ease_ms = 200), tuning);
        assert_eq!(changed(|c| c.dead_zone = 0.1), tuning);
        assert_eq!(changed(|c| c.pan_rate = 1.0), tuning);
        assert_eq!(
            changed(|c| c.stops = vec![1.0, 2.0, 4.0]),
            ConfigChange {
                stops: true,
                ..none
            }
        );
        assert_eq!(
            changed(|c| c.obs.password = "hunter2".into()),
            ConfigChange { obs: true, ..none }
        );
    }
}
