use crate::profiles::{validate_rules, Mode, Rule};
use serde::{Deserialize, Deserializer, Serialize};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

const SCHEMA_VERSION: u32 = 1;

pub const SLOT_COUNT: usize = 12;

fn default_overlay_seconds() -> u8 {
    5
}

fn default_close_to_tray() -> bool {
    true
}

/// 0 disables a shortcut; 1..=30 select one of three modifier pairs and digits 0..9.
pub fn default_hotkeys() -> [u8; SLOT_COUNT] {
    [2, 3, 4, 5, 0, 0, 0, 0, 0, 0, 0, 0]
}
fn empty_slots() -> [Option<ManualSlot>; SLOT_COUNT] {
    std::array::from_fn(|_| None)
}
fn deserialize_slots<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<[Option<ManualSlot>; SLOT_COUNT], D::Error> {
    let values = Vec::<Option<ManualSlot>>::deserialize(d)?;
    if values.len() != 4 && values.len() != SLOT_COUNT {
        return Err(serde::de::Error::custom(
            "expected four legacy slots or twelve slots",
        ));
    }
    let mut output = empty_slots();
    for (target, value) in output.iter_mut().zip(values) {
        *target = value;
    }
    Ok(output)
}
fn deserialize_hotkeys<'de, D: Deserializer<'de>>(d: D) -> Result<[u8; SLOT_COUNT], D::Error> {
    let values = Vec::<u8>::deserialize(d)?;
    if values.len() != 4 && values.len() != SLOT_COUNT {
        return Err(serde::de::Error::custom(
            "expected four legacy shortcuts or twelve shortcuts",
        ));
    }
    let mut output = [0; SLOT_COUNT];
    for (target, value) in output.iter_mut().zip(values) {
        *target = value;
    }
    Ok(output)
}
pub fn hotkey_parts(value: u8) -> Option<(u8, u8)> {
    (1..=30)
        .contains(&value)
        .then(|| ((value - 1) / 10, (value - 1) % 10))
}

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
pub struct ManualSlot {
    pub display_id: String,
    pub mode: Mode,
}

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
pub struct Config {
    pub schema_version: u32,
    pub enabled: bool,
    #[serde(default = "default_close_to_tray")]
    pub close_to_tray: bool,
    #[serde(default)]
    pub minimize_to_tray: bool,
    #[serde(default = "default_overlay_seconds")]
    pub overlay_seconds: u8,
    pub rules: Vec<Rule>,
    #[serde(default = "empty_slots", deserialize_with = "deserialize_slots")]
    pub slots: [Option<ManualSlot>; SLOT_COUNT],
    #[serde(default = "default_hotkeys", deserialize_with = "deserialize_hotkeys")]
    pub hotkeys: [u8; SLOT_COUNT],
}
impl Default for Config {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            enabled: false,
            close_to_tray: true,
            minimize_to_tray: false,
            overlay_seconds: default_overlay_seconds(),
            rules: Vec::new(),
            slots: empty_slots(),
            hotkeys: default_hotkeys(),
        }
    }
}
impl Config {
    pub fn validate(&self) -> io::Result<()> {
        if self.schema_version != SCHEMA_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unsupported config schema version",
            ));
        }
        if !(1..=20).contains(&self.overlay_seconds) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "overlay duration must be 1–20 seconds",
            ));
        }
        let mut used = std::collections::HashSet::new();
        for key in self.hotkeys {
            if key != 0 && (hotkey_parts(key).is_none() || !used.insert(key)) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid or duplicate hotkey",
                ));
            }
        }
        if self
            .slots
            .iter()
            .flatten()
            .any(|slot| slot.display_id.trim().is_empty() || !slot.mode.valid())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid manual slot",
            ));
        }
        validate_rules(&self.rules).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }
}

pub fn default_path() -> io::Result<PathBuf> {
    let dirs = directories::ProjectDirs::from("", "Unofficial", "AutoDisplayChanger").ok_or_else(
        || {
            io::Error::new(
                io::ErrorKind::NotFound,
                "configuration directory unavailable",
            )
        },
    )?;
    Ok(dirs.config_dir().join("profiles.json"))
}

/// A missing file starts with defaults. A corrupt or unsupported file is an error, not silently reset.
pub fn load(path: &Path) -> io::Result<Config> {
    let content = match fs::read(path) {
        Ok(content) => content,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Config::default()),
        Err(e) => return Err(e),
    };
    let config: Config = serde_json::from_slice(&content)?;
    config.validate()?;
    Ok(config)
}

/// Write a complete temporary file in the destination directory and replace the old file.
pub fn save(path: &Path, config: &Config) -> io::Result<()> {
    config.validate()?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer_pretty(&mut temp, config)?;
    temp.write_all(b"\n")?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profiles::Mode;

    #[test]
    fn old_config_defaults_slots_and_validates_them() -> Result<(), Box<dyn std::error::Error>> {
        let mut config: Config =
            serde_json::from_str(r#"{"schema_version":1,"enabled":false,"rules":[]}"#)?;
        assert_eq!(config.slots, empty_slots());
        assert!(config.close_to_tray);
        assert!(!config.minimize_to_tray);
        assert_eq!(config.overlay_seconds, 5);
        assert_eq!(config.hotkeys, default_hotkeys());
        config.slots[0] = Some(ManualSlot {
            display_id: "screen".into(),
            mode: Mode {
                width: 1920,
                height: 1080,
                refresh_num: 60000,
                refresh_den: 1001,
            },
        });
        config.validate()?;
        let serialized = serde_json::to_string(&config)?;
        assert_eq!(serde_json::from_str::<Config>(&serialized)?, config);
        if let Some(slot) = &mut config.slots[0] {
            slot.mode.refresh_den = 0;
        }
        assert!(config.validate().is_err());
        Ok(())
    }
    #[test]
    fn validates_hotkeys_and_preserves_old_config() -> Result<(), Box<dyn std::error::Error>> {
        let mut config: Config =
            serde_json::from_str(r#"{"schema_version":1,"enabled":false,"rules":[]}"#)?;
        assert_eq!(config.hotkeys, default_hotkeys());
        assert_eq!(hotkey_parts(2), Some((0, 1)));
        assert_eq!(hotkey_parts(30), Some((2, 9)));
        assert_eq!(hotkey_parts(31), None);
        config.hotkeys = [0, 0, 12, 30, 0, 0, 0, 0, 0, 0, 0, 0];
        config.validate()?;
        let serialized = serde_json::to_string(&config)?;
        assert_eq!(serde_json::from_str::<Config>(&serialized)?, config);
        config.hotkeys = [2, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        assert!(config.validate().is_err());
        config.hotkeys = [31, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        assert!(config.validate().is_err());
        Ok(())
    }
    #[test]
    fn four_slot_config_upgrades_without_losing_values() -> Result<(), Box<dyn std::error::Error>> {
        let old = r#"{"schema_version":1,"enabled":false,"rules":[],"slots":[{"display_id":"old-monitor","mode":{"width":1280,"height":720,"refresh_num":60000,"refresh_den":1001}},null,null,null],"hotkeys":[2,3,4,5]}"#;
        let mut config: Config = serde_json::from_str(old)?;
        assert_eq!(
            config.slots[0].as_ref().map(|s| &s.display_id),
            Some(&"old-monitor".to_owned())
        );
        assert_eq!(&config.hotkeys[..4], &[2, 3, 4, 5]);
        assert_eq!(&config.hotkeys[4..], &[0; 8]);
        config.slots[11] = Some(ManualSlot {
            display_id: "monitor".into(),
            mode: Mode {
                width: 1920,
                height: 1080,
                refresh_num: 60000,
                refresh_den: 1001,
            },
        });
        config.hotkeys[11] = 30;
        config.validate()?;
        assert_eq!(
            serde_json::from_str::<Config>(&serde_json::to_string(&config)?)?,
            config
        );
        config.hotkeys[10] = 30;
        assert!(config.validate().is_err());
        assert!(serde_json::from_str::<Config>(
            r#"{"schema_version":1,"enabled":false,"rules":[],"slots":[null]}"#
        )
        .is_err());
        Ok(())
    }
    #[test]
    fn overlay_duration_is_validated_and_old_settings_default(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let old = r#"{"schema_version":1,"enabled":false,"rules":[]}"#;
        let mut config: Config = serde_json::from_str(old)?;
        assert_eq!(config.overlay_seconds, 5);
        config.overlay_seconds = 1;
        config.validate()?;
        config.overlay_seconds = 20;
        let text = serde_json::to_string(&config)?;
        assert_eq!(serde_json::from_str::<Config>(&text)?.overlay_seconds, 20);
        config.overlay_seconds = 0;
        assert!(config.validate().is_err());
        config.overlay_seconds = 21;
        assert!(config.validate().is_err());
        Ok(())
    }
    #[test]
    fn round_trip_and_invalid_file_are_safe() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("profiles.json");
        assert_eq!(load(&path)?, Config::default());
        let config = Config {
            schema_version: 1,
            enabled: true,
            close_to_tray: false,
            minimize_to_tray: true,
            overlay_seconds: 20,
            slots: empty_slots(),
            hotkeys: default_hotkeys(),
            rules: vec![Rule {
                executable: r"C:\Игры\app.exe".into(),
                display_id: "display-1".into(),
                mode: Mode {
                    width: 1920,
                    height: 1080,
                    refresh_num: 60000,
                    refresh_den: 1001,
                },
                enabled: true,
            }],
        };
        save(&path, &config)?;
        assert_eq!(load(&path)?, config);
        let invalid = Config {
            schema_version: 42,
            ..config
        };
        assert!(save(&path, &invalid).is_err());
        assert_eq!(load(&path)?.schema_version, 1);
        fs::write(&path, b"{bad json")?;
        assert!(load(&path).is_err());
        assert_eq!(fs::read(&path)?, b"{bad json");
        Ok(())
    }
}
