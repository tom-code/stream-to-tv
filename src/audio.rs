//! Audio profiles: how transcoded audio is mixed down to stereo.

use clap::ValueEnum;
use serde::Deserialize;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AudioProfile {
    /// ITU downmix: centre and surrounds at -3 dB, LFE at -6 dB
    #[default]
    Neutral,
    /// Clearer speech: centre at 0 dB, surrounds at -6 dB
    Dialogue,
    /// Dialogue plus compression and a limiter, for quiet listening
    Night,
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

impl AudioProfile {
    pub fn name(self) -> &'static str {
        match self {
            AudioProfile::Neutral => "neutral",
            AudioProfile::Dialogue => "dialogue",
            AudioProfile::Night => "night",
        }
    }

    /// The ffmpeg `-af` filter chain.
    pub fn filter(self) -> String {
        match self {
            AudioProfile::Neutral => downmix(0.707, 0.707),
            AudioProfile::Dialogue => downmix(1.0, 0.5),
            AudioProfile::Night => format!("{},{NIGHT}", downmix(1.0, 0.5)),
        }
    }

    /// Whether a TV-friendly stereo track may be copied untouched. Only the
    /// night profile changes stereo, so it always re-encodes.
    pub fn copies_stereo(self) -> bool {
        self != AudioProfile::Night
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters() {
        assert!(
            AudioProfile::Neutral
                .filter()
                .contains("clev=0.707:slev=0.707")
        );
        assert!(AudioProfile::Dialogue.filter().contains("clev=1:slev=0.5"));
        let night = AudioProfile::Night.filter();
        assert!(night.starts_with(&AudioProfile::Dialogue.filter()));
        assert!(night.contains("acompressor") && night.contains("alimiter"));
        assert!(!AudioProfile::Night.copies_stereo());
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
