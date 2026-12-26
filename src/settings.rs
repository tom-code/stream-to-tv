//! Settings changed from the remote control page, kept across restarts.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result, ensure};
use tracing::warn;

use crate::audio::{AudioProfile, AudioSettings};

pub struct Settings {
    /// Where to save; None keeps changes in memory only.
    path: Option<PathBuf>,
    audio: Mutex<AudioSettings>,
}

impl Settings {
    /// The profile is `flag` if given, otherwise the saved one, otherwise
    /// `fallback` from the config file.
    pub fn load(
        path: Option<PathBuf>,
        flag: Option<AudioProfile>,
        fallback: Option<AudioProfile>,
    ) -> Self {
        let saved = path.as_deref().and_then(|p| {
            read(p).unwrap_or_else(|e| {
                warn!("ignoring saved settings: {e:#}");
                None
            })
        });
        let mut audio = saved.unwrap_or_else(|| AudioSettings {
            profile: fallback.unwrap_or_default(),
            ..Default::default()
        });
        if let Some(profile) = flag {
            audio.profile = profile;
        }
        Settings {
            path,
            audio: Mutex::new(audio),
        }
    }

    pub fn audio(&self) -> AudioSettings {
        *self.audio.lock().unwrap()
    }

    /// Saves and applies; on failure the current settings stay.
    pub fn set_audio(&self, new: AudioSettings) -> Result<()> {
        ensure!(new.is_valid(), "audio level out of range");
        // Held while writing, so the file and memory can't end up different.
        let mut audio = self.audio.lock().unwrap();
        if let Some(path) = &self.path {
            write(path, &new).with_context(|| format!("saving {}", path.display()))?;
        }
        *audio = new;
        Ok(())
    }
}

fn read(path: &Path) -> Result<Option<AudioSettings>> {
    let context = || format!("reading {}", path.display());
    let text = match std::fs::read_to_string(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        r => r.with_context(context)?,
    };
    let audio: AudioSettings = serde_json::from_str(&text).with_context(context)?;
    ensure!(
        audio.is_valid(),
        "{}: audio level out of range",
        path.display()
    );
    Ok(Some(audio))
}

fn write(path: &Path, audio: &AudioSettings) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // Renamed into place, so a crash can't leave half a file.
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(audio)?)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use AudioProfile::{Custom, Dialogue, Neutral, Night};

    #[test]
    fn saves_and_loads() {
        let dir = std::env::temp_dir().join(format!("stream-settings-{}", std::process::id()));
        let path = dir.join("sub/settings.json");
        let load = |flag, fallback| Settings::load(Some(path.clone()), flag, fallback);

        assert_eq!(load(None, None).audio().profile, Neutral);
        assert_eq!(load(None, Some(Night)).audio().profile, Night);

        let s = load(None, None);
        let mut new = s.audio();
        new.profile = Custom;
        new.custom.center_db = 3.0;
        s.set_audio(new).unwrap();
        assert_eq!(s.audio(), new);
        // Saved beats the config file; the flag beats both, but keeps the mix.
        assert_eq!(load(None, Some(Night)).audio(), new);
        let flagged = load(Some(Dialogue), Some(Night)).audio();
        assert_eq!((flagged.profile, flagged.custom), (Dialogue, new.custom));

        let mut bad = new;
        bad.custom.center_db = 50.0;
        assert!(s.set_audio(bad).is_err());
        assert_eq!(s.audio(), new);

        std::fs::write(&path, "{ nope").unwrap();
        assert_eq!(load(None, Some(Night)).audio().profile, Night);

        // Can't be saved: a file is where the folder should be.
        let blocked = Settings::load(Some(path.join("settings.json")), None, None);
        let before = blocked.audio();
        assert!(blocked.set_audio(new).is_err());
        assert_eq!(blocked.audio(), before);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
