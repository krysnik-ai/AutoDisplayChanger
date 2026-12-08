use crate::localization::Language;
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

fn default_restore_on_minimize() -> bool {
    true
}
fn default_close_to_tray() -> bool {
    true
}

/// Windows RegisterHotKey modifier bits (Alt=1, Ctrl=2, Shift=4, Win=8).
#[derive(Clone, Copy, Debug, Serialize, Deserialize, Eq, PartialEq, Hash)]
pub struct Hotkey {
    pub modifiers: u32,
    pub key: u32,
}
impl Hotkey {
    pub fn valid(self) -> bool {
        self.modifiers > 0
            && self.modifiers <= 15
            && (1..=254).contains(&self.key)
            && !matches!(self.key, 0x10..=0x12 | 0x5b..=0x5c | 0xa0..=0xa5 | 0x7b)
    }
}
fn default_info_hotkey() -> Option<Hotkey> {
    Some(Hotkey {
        modifiers: 3,
        key: u32::from(b'I'),
    })
}
fn legacy_hotkey(value: u8) -> Option<Hotkey> {
    if !(1..=30).contains(&value) {
        return None;
    }
    let pair = (value - 1) / 10;
    let digit = (value - 1) % 10;
    Some(Hotkey {
        modifiers: [3, 6, 5][usize::from(pair)],
        key: u32::from(b'0' + digit),
    })
}
pub fn default_hotkeys() -> [Option<Hotkey>; SLOT_COUNT] {
    std::array::from_fn(|i| {
        if i < 4 {
            legacy_hotkey(i as u8 + 2)
        } else {
            None
        }
    })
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
fn deserialize_hotkeys<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<[Option<Hotkey>; SLOT_COUNT], D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Entry {
        Legacy(u8),
        Current(Hotkey),
        Disabled(()),
    }
    let values = Vec::<Entry>::deserialize(d)?;
    if values.len() != 4 && values.len() != SLOT_COUNT {
        return Err(serde::de::Error::custom(
            "expected four legacy shortcuts or twelve shortcuts",
        ));
    }
    let mut output = [None; SLOT_COUNT];
    for (target, value) in output.iter_mut().zip(values) {
        *target = match value {
            Entry::Legacy(0) | Entry::Disabled(()) => None,
            Entry::Legacy(n) => Some(
                legacy_hotkey(n)
                    .ok_or_else(|| serde::de::Error::custom("invalid legacy shortcut"))?,
            ),
            Entry::Current(key) => Some(key),
        };
    }
    Ok(output)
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
    // Older settings omit this field; serde then selects Auto without changing profiles.
    #[serde(default)]
    pub language: Language,
    #[serde(default)]
    pub restore_on_focus_loss: bool,
    #[serde(default = "default_restore_on_minimize")]
    pub restore_on_minimize: bool,
    #[serde(default = "default_close_to_tray")]
    pub close_to_tray: bool,
    #[serde(default)]
    pub minimize_to_tray: bool,
    #[serde(default = "default_overlay_seconds")]
    pub overlay_seconds: u8,
    #[serde(default = "default_info_hotkey")]
    pub info_hotkey: Option<Hotkey>,
    pub rules: Vec<Rule>,
    #[serde(default = "empty_slots", deserialize_with = "deserialize_slots")]
    pub slots: [Option<ManualSlot>; SLOT_COUNT],
    #[serde(default = "default_hotkeys", deserialize_with = "deserialize_hotkeys")]
    pub hotkeys: [Option<Hotkey>; SLOT_COUNT],
}
impl Default for Config {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            enabled: false,
            language: Language::Auto,
            restore_on_focus_loss: false,
            restore_on_minimize: true,
            close_to_tray: true,
            minimize_to_tray: false,
            overlay_seconds: default_overlay_seconds(),
            info_hotkey: default_info_hotkey(),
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
        if let Some(key) = self.info_hotkey {
            if !key.valid() || !used.insert(key) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid display info hotkey",
                ));
            }
        }
        for key in self.hotkeys.into_iter().flatten() {
            if !key.valid() || !used.insert(key) {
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
        assert_eq!(config.language, Language::Auto);
        assert!(!config.restore_on_focus_loss);
        assert!(config.restore_on_minimize);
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
        let mut config: Config = serde_json::from_str(
            r#"{"schema_version":1,"enabled":false,"rules":[],"hotkeys":[2,3,4,5]}"#,
        )?;
        assert_eq!(config.hotkeys, default_hotkeys());
        config.hotkeys[5] = Some(Hotkey {
            modifiers: 6,
            key: 0x74,
        });
        config.validate()?;
        assert_eq!(
            serde_json::from_str::<Config>(&serde_json::to_string(&config)?)?,
            config
        );
        config.hotkeys[6] = config.hotkeys[5];
        assert!(config.validate().is_err());
        config.hotkeys[6] = Some(Hotkey {
            modifiers: 0,
            key: 0x41,
        });
        assert!(config.validate().is_err());
        assert!(serde_json::from_str::<Config>(
            r#"{"schema_version":1,"enabled":false,"rules":[],"hotkeys":[31,0,0,0]}"#
        )
        .is_err());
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
        assert_eq!(&config.hotkeys[..4], &default_hotkeys()[..4]);
        assert_eq!(&config.hotkeys[4..], &[None; 8]);
        config.slots[11] = Some(ManualSlot {
            display_id: "monitor".into(),
            mode: Mode {
                width: 1920,
                height: 1080,
                refresh_num: 60000,
                refresh_den: 1001,
            },
        });
        config.hotkeys[11] = legacy_hotkey(30);
        config.validate()?;
        assert_eq!(
            serde_json::from_str::<Config>(&serde_json::to_string(&config)?)?,
            config
        );
        config.hotkeys[10] = legacy_hotkey(30);
        assert!(config.validate().is_err());
        assert!(serde_json::from_str::<Config>(
            r#"{"schema_version":1,"enabled":false,"rules":[],"slots":[null]}"#
        )
        .is_err());
        Ok(())
    }
    #[test]
    fn info_hotkey_defaults_can_be_changed_and_conflicts_are_rejected(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut config: Config =
            serde_json::from_str(r#"{"schema_version":1,"enabled":false,"rules":[]}"#)?;
        assert_eq!(config.info_hotkey, default_info_hotkey());
        config.info_hotkey = Some(Hotkey {
            modifiers: 6,
            key: 0x75,
        });
        config.validate()?;
        assert_eq!(
            serde_json::from_str::<Config>(&serde_json::to_string(&config)?)?,
            config
        );
        config.hotkeys[8] = config.info_hotkey;
        assert!(config.validate().is_err());
        config.hotkeys[8] = None;
        config.info_hotkey = None;
        config.validate()?;
        assert_eq!(
            serde_json::from_str::<Config>(&serde_json::to_string(&config)?)?.info_hotkey,
            None
        );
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
            language: Language::Fr,
            restore_on_focus_loss: true,
            restore_on_minimize: false,
            close_to_tray: false,
            minimize_to_tray: true,
            overlay_seconds: 20,
            info_hotkey: default_info_hotkey(),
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
