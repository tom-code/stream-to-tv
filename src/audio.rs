//! Audio profiles: how transcoded audio is mixed down to stereo.

use clap::ValueEnum;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AudioProfile {
    /// ITU downmix: centre and surrounds at -3 dB, LFE at -6 dB
    #[default]
    Neutral,
    /// Clearer speech: centre at 0 dB, surrounds at -6 dB
    Dialogue,
    /// Dialogue plus compression and a limiter, for quiet listening
    Night,
    /// The levels set on the remote control's settings page
    Custom,
}

/// The adjustable mix behind the custom profile. Levels are in dB.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CustomMix {
    pub center_db: f64,
    pub surround_db: f64,
    /// Add the night profile's compressor and limiter.
    pub night: bool,
}

/// Starts out as the dialogue mix.
impl Default for CustomMix {
    fn default() -> Self {
        CustomMix {
            center_db: 0.0,
            surround_db: -6.0,
            night: false,
        }
    }
}

/// The profile in use, and the custom mix even while another one is selected.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct AudioSettings {
    pub profile: AudioProfile,
    #[serde(default)]
    pub custom: CustomMix,
}

/// Downmix to stereo, normalized (`rematrix_maxval=1`) so it can't clip.
/// Works for any input layout; a stereo input passes through unchanged.
fn downmix(clev: f64, slev: f64) -> String {
    format!(
        "aresample=out_chlayout=stereo:clev={clev}:slev={slev}:lfe_mix_level=0.5:rematrix_maxval=1.0"
    )
}

/// Compressor: above -36 dB (where film dialogue sits after the normalized
/// downmix), ratio 3:1, 20 ms attack, 250 ms release, +12 dB make-up gain.
/// On film-like levels this narrows the dialogue-to-explosion gap from about
/// 26 dB to about 9 dB and raises dialogue by about 10 dB.
/// Limiter: peaks held at -1 dBFS, with its look-ahead delay compensated so
/// audio stays in sync. No auto-levelling, so nothing adapts
/// slowly and the sound is right immediately after a seek.
const NIGHT: &str = "acompressor=threshold=0.0158:ratio=3:attack=20:release=250:makeup=4,\
                     alimiter=limit=0.891:level=0:latency=1";

/// A level in dB as a linear factor, rounded to keep the filter readable.
fn linear(db: f64) -> f64 {
    (10f64.powf(db / 20.0) * 1e4).round() / 1e4
}

impl AudioProfile {
    pub fn name(self) -> &'static str {
        match self {
            AudioProfile::Neutral => "neutral",
            AudioProfile::Dialogue => "dialogue",
            AudioProfile::Night => "night",
            AudioProfile::Custom => "custom",
        }
    }
}

impl AudioSettings {
    /// Whether the custom levels are within the range offered.
    pub fn is_valid(&self) -> bool {
        (-6.0..=6.0).contains(&self.custom.center_db)
            && (-20.0..=0.0).contains(&self.custom.surround_db)
    }

    /// Whether the compressor and limiter are applied.
    fn compresses(&self) -> bool {
        match self.profile {
            AudioProfile::Neutral | AudioProfile::Dialogue => false,
            AudioProfile::Night => true,
            AudioProfile::Custom => self.custom.night,
        }
    }

    /// The ffmpeg `-af` filter chain.
    pub fn filter(&self) -> String {
        let mix = match self.profile {
            AudioProfile::Neutral => downmix(0.707, 0.707),
            AudioProfile::Dialogue | AudioProfile::Night => downmix(1.0, 0.5),
            AudioProfile::Custom => downmix(
                linear(self.custom.center_db),
                linear(self.custom.surround_db),
            ),
        };
        if self.compresses() {
            format!("{mix},{NIGHT}")
        } else {
            mix
        }
    }

    /// Whether a TV-friendly stereo track may be copied untouched. Only
    /// compression changes stereo, so only that forces re-encoding.
    pub fn copies_stereo(&self) -> bool {
        !self.compresses()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn preset(profile: AudioProfile) -> AudioSettings {
        AudioSettings {
            profile,
            ..Default::default()
        }
    }

    #[test]
    fn filters() {
        let neutral = preset(AudioProfile::Neutral);
        assert!(neutral.filter().contains("clev=0.707:slev=0.707"));
        let dialogue = preset(AudioProfile::Dialogue);
        assert!(dialogue.filter().contains("clev=1:slev=0.5"));
        assert!(dialogue.copies_stereo());
        let night = preset(AudioProfile::Night);
        assert!(night.filter().starts_with(&dialogue.filter()));
        assert!(night.filter().contains("acompressor") && night.filter().contains("alimiter"));
        assert!(!night.copies_stereo());
    }

    #[test]
    fn custom() {
        let mut s = preset(AudioProfile::Custom);
        s.custom.center_db = 6.0;
        s.custom.surround_db = -20.0;
        assert!(s.is_valid());
        assert!(s.filter().contains("clev=1.9953:slev=0.1:"));
        assert!(!s.filter().contains("acompressor") && s.copies_stereo());
        s.custom.night = true;
        assert!(s.filter().contains("acompressor") && !s.copies_stereo());
        // The custom mix doesn't leak into the presets.
        s.profile = AudioProfile::Neutral;
        assert_eq!(s.filter(), preset(AudioProfile::Neutral).filter());
        assert!(s.copies_stereo());
        for (center_db, surround_db) in [(6.5, 0.0), (-7.0, 0.0), (0.0, 1.0), (f64::NAN, 0.0)] {
            s.custom.center_db = center_db;
            s.custom.surround_db = surround_db;
            assert!(!s.is_valid(), "{center_db} {surround_db}");
        }
    }

    #[test]
    fn parses_from_toml() {
        #[derive(Deserialize)]
        struct T {
            p: AudioProfile,
        }
        let t: T = toml::from_str(r#"p = "night""#).unwrap();
        assert_eq!(t.p, AudioProfile::Night);
    }
}
