//! Persistent idle-screen display settings the Android app can get/set
//! remotely: clock format (24-hour vs AM/PM), how long each idle-screen
//! picture is shown before rotating to the next, and whether a picture is
//! zoomed to fill the display or fit inside it with bars -- see
//! `Opcode::RequestIdleSettings`/`SetIdleSettings`/`IdleSettingsUpdate` and
//! docs/DEVELOPMENT.md's "Idle-screen settings (private extension)".
//!
//! Persisted the same way as the play queue (`queue.rs`): JSON,
//! write-then-rename, reloaded once at `Player::build` so a restart keeps
//! whatever was last set, under the same state directory
//! (`queue::default_state_dir`) rather than a second directory-resolution
//! scheme.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use tracing::warn;

const STATE_FILE_NAME: &str = "idle_settings.json";

/// Default idle-screen picture duration -- 1 minute, per the captain's
/// intent. Also the historical hardcoded wallpaper-rotation interval this
/// setting replaces (`idle_screen.rs`'s old `WALLPAPER_ROTATION_INTERVAL`).
pub const DEFAULT_PICTURE_DURATION_SECS: u32 = 60;

/// The two settings, together, since the wire message
/// (`SetIdleSettingsMessage`) always carries both at once -- same
/// single-combined-message shape as `SetImageWallpaperMessage`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdleSettings {
    /// `true` renders the idle-screen clock in 24-hour time; `false` renders
    /// 12-hour time with an AM/PM suffix. Defaults to `true`: the clock's
    /// pre-setting behavior was always 24-hour (`idle_screen.rs`'s clock
    /// formatting used `tm_hour` 0-23 directly), so this default preserves
    /// that instead of silently changing existing behavior.
    #[serde(default = "default_twenty_four_hour")]
    pub twenty_four_hour: bool,
    /// How long, in seconds, each idle-screen picture is shown before
    /// `idle_screen.rs`'s rotation timer advances to the next tagged
    /// wallpaper image.
    #[serde(default = "default_picture_duration_secs")]
    pub picture_duration_secs: u32,
    /// `true` zooms/crops each idle-screen wallpaper image to fill the
    /// display with no black bars (mpv's `panscan=1`); `false` fits the
    /// whole image inside the canvas, letterboxed/pillarboxed when its
    /// aspect ratio doesn't match the display (mpv's `panscan=0`). Defaults
    /// to `false`: the wallpaper's pre-setting behavior was always fit-with-
    /// bars, so this default preserves that instead of silently changing
    /// existing behavior.
    #[serde(default)]
    pub zoom_to_fill: bool,
}

fn default_twenty_four_hour() -> bool {
    true
}

fn default_picture_duration_secs() -> u32 {
    DEFAULT_PICTURE_DURATION_SECS
}

impl Default for IdleSettings {
    fn default() -> Self {
        Self {
            twenty_four_hour: default_twenty_four_hour(),
            picture_duration_secs: default_picture_duration_secs(),
            zoom_to_fill: false,
        }
    }
}

impl IdleSettings {
    /// Load the persisted settings from `path`, or defaults if there is
    /// nothing there yet (first run), `path` is `None` (no writable state
    /// directory could be resolved), the file can't be read, or its contents
    /// don't parse -- same "never block startup" contract as
    /// `queue::Queue::load`.
    fn load(path: Option<&Path>) -> Self {
        let Some(path) = path else {
            return Self::default();
        };
        match std::fs::read(path) {
            Ok(data) => serde_json::from_slice(&data).unwrap_or_else(|e| {
                warn!(
                    error = %e,
                    ?path,
                    "persisted idle settings did not parse; using defaults"
                );
                Self::default()
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(e) => {
                warn!(
                    error = %e,
                    ?path,
                    "could not read persisted idle settings; using defaults"
                );
                Self::default()
            }
        }
    }

    /// Persist these settings to `path` via write-then-rename, same as
    /// `queue::Queue::save`. A no-op when `path` is `None`; failures are
    /// logged, not propagated, since a setting that can't be saved should not
    /// stop the server from applying it for the rest of this run.
    fn save(&self, path: Option<&Path>) {
        let Some(path) = path else { return };
        if let Err(e) = self.try_save(path) {
            warn!(error = %e, ?path, "failed to persist idle settings");
        }
    }

    fn try_save(&self, path: &Path) -> anyhow::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let data = serde_json::to_vec_pretty(self)?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, &data)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }
}

/// Shared, thread-safe handle to the current `IdleSettings`: `Player` reads
/// and writes it from the FCast get/set opcodes, while `idle_screen.rs`'s
/// render and wallpaper-rotation code reads it live on every redraw (so a
/// remote change takes effect on the next ~1s tick, no restart needed). A
/// plain `Arc<Mutex<IdleSettings>>` rather than e.g. separate atomics per
/// field: both fields always change together (one `SetIdleSettings`
/// message), and reads happen at most once a second.
#[derive(Clone)]
pub(crate) struct SettingsStore {
    state: Arc<Mutex<IdleSettings>>,
    path: Option<PathBuf>,
}

impl SettingsStore {
    pub(crate) fn load(path: Option<PathBuf>) -> Self {
        let settings = IdleSettings::load(path.as_deref());
        Self {
            state: Arc::new(Mutex::new(settings)),
            path,
        }
    }

    pub(crate) fn get(&self) -> IdleSettings {
        *self.state.lock().unwrap()
    }

    pub(crate) fn set(&self, settings: IdleSettings) {
        *self.state.lock().unwrap() = settings;
        settings.save(self.path.as_deref());
    }
}

/// Default idle-settings persistence file: `idle_settings.json` under the
/// same state directory the play queue uses
/// (`queue::default_state_dir`) -- one state-directory knob for the whole
/// server, not one per subsystem. `None` when that resolves to nothing; the
/// settings then stay in-memory only for that run.
pub fn default_state_path() -> Option<PathBuf> {
    crate::queue::default_state_dir().map(|dir| dir.join(STATE_FILE_NAME))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_twenty_four_hour_and_one_minute() {
        let settings = IdleSettings::default();
        assert!(settings.twenty_four_hour);
        assert_eq!(settings.picture_duration_secs, 60);
        assert!(!settings.zoom_to_fill);
    }

    #[test]
    fn missing_state_file_loads_as_defaults() {
        let path = std::env::temp_dir().join(format!(
            "castoff-idle-settings-test-missing-{}.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let settings = IdleSettings::load(Some(&path));
        assert_eq!(settings, IdleSettings::default());
    }

    #[test]
    fn persisted_settings_round_trip_through_a_file() {
        let dir =
            std::env::temp_dir().join(format!("castoff-idle-settings-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("idle_settings.json");

        let settings = IdleSettings {
            twenty_four_hour: false,
            picture_duration_secs: 300,
            zoom_to_fill: true,
        };
        settings.save(Some(&path));

        let reloaded = IdleSettings::load(Some(&path));
        assert_eq!(reloaded, settings);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_partial_legacy_record_falls_back_to_defaults_per_missing_field() {
        let dir = std::env::temp_dir().join(format!(
            "castoff-idle-settings-test-partial-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("idle_settings.json");
        std::fs::write(&path, br#"{"picture_duration_secs": 600}"#).unwrap();

        let reloaded = IdleSettings::load(Some(&path));
        assert!(
            reloaded.twenty_four_hour,
            "a missing field must fall back to its own default, not a parse failure"
        );
        assert_eq!(reloaded.picture_duration_secs, 600);
        assert!(
            !reloaded.zoom_to_fill,
            "a missing field must fall back to its own default, not a parse failure"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn settings_store_set_persists_and_a_fresh_load_sees_it() {
        let dir = std::env::temp_dir().join(format!(
            "castoff-idle-settings-test-store-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("idle_settings.json");

        let store = SettingsStore::load(Some(path.clone()));
        assert_eq!(store.get(), IdleSettings::default());

        store.set(IdleSettings {
            twenty_four_hour: false,
            picture_duration_secs: 10,
            zoom_to_fill: true,
        });
        assert_eq!(
            store.get(),
            IdleSettings {
                twenty_four_hour: false,
                picture_duration_secs: 10,
                zoom_to_fill: true,
            }
        );

        let reloaded_store = SettingsStore::load(Some(path));
        assert_eq!(
            reloaded_store.get(),
            IdleSettings {
                twenty_four_hour: false,
                picture_duration_secs: 10,
                zoom_to_fill: true,
            },
            "a fresh store must see what the previous one persisted"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
