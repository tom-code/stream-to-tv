//! ffprobe-based inspection: decides which files get their audio downmixed.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use tracing::{debug, warn};

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AudioTrack {
    /// Stream index in the file, as ffmpeg's `-map 0:<index>` takes it.
    pub index: usize,
    pub codec: String,
    pub channels: u32,
    /// Language tag as written in the file, usually ISO 639-2.
    pub language: Option<String>,
    pub title: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Probe {
    pub duration: Option<f64>,
    pub video_codec: Option<String>,
    pub audio: Vec<AudioTrack>,
    /// Index of the track picked automatically: a preferred language, or the
    /// first track.
    pub chosen: Option<usize>,
    /// `chosen` is in a preferred language, not just the first track.
    pub chosen_preferred: bool,
    /// Index of the track the TV starts with when it plays the file itself,
    /// when that is certain.
    pub tv_pick: Option<usize>,
}

/// What the HTTP layer needs to serve a file through ffmpeg.
#[derive(Debug, Clone, PartialEq)]
pub struct TranscodeInfo {
    pub duration: Option<f64>,
    pub audio_index: usize,
    /// The track is already TV-friendly stereo: copy it instead of re-encoding.
    pub copy_audio: bool,
}

/// Audio codecs Samsung TVs can't decode.
const UNSUPPORTED_AUDIO: &[&str] = &["dts", "truehd", "mlp"];
/// Video codecs that can be stream-copied into MPEG-TS.
const TS_VIDEO: &[&str] = &["h264", "hevc", "mpeg2video", "mpeg4", "vc1"];
/// Audio codecs the TV plays that can be stream-copied into MPEG-TS.
const TS_COPY_AUDIO: &[&str] = &["aac", "ac3", "eac3", "mp3", "mp2"];

impl AudioTrack {
    /// The TV can't play the track, or needs it mixed down.
    fn needs_conversion(&self) -> bool {
        self.channels > 2 || UNSUPPORTED_AUDIO.contains(&self.codec.as_str())
    }

    fn can_copy(&self) -> bool {
        self.channels <= 2 && TS_COPY_AUDIO.contains(&self.codec.as_str())
    }
}

impl Probe {
    fn track(&self, index: usize) -> Option<&AudioTrack> {
        self.audio.iter().find(|a| a.index == index)
    }

    /// Whether a particular audio track can be selected, which means
    /// remuxing the video into MPEG-TS.
    pub fn can_choose_audio(&self) -> bool {
        self.video_codec
            .as_deref()
            .is_some_and(|v| TS_VIDEO.contains(&v))
    }

    /// How to serve the file through ffmpeg with the given audio track. None
    /// if there is no such track or the video can't be remuxed.
    pub fn stream_info(&self, index: usize) -> Option<TranscodeInfo> {
        let track = self.track(index)?;
        self.can_choose_audio().then(|| TranscodeInfo {
            duration: self.duration,
            audio_index: index,
            copy_audio: track.can_copy(),
        })
    }

    /// Plan for a track the user asked for: None when the TV starts with that
    /// track, and can play it, if it gets the file directly.
    pub fn transcode_info_for(&self, index: usize) -> Option<TranscodeInfo> {
        let needed = self.tv_pick != Some(index) || self.track(index)?.needs_conversion();
        self.stream_info(index).filter(|_| needed)
    }

    /// Plan for the automatically chosen track. Without a preferred-language
    /// track, the TV may start with whichever track it likes.
    pub fn transcode_info(&self) -> Option<TranscodeInfo> {
        let index = self.chosen?;
        if self.chosen_preferred {
            return self.transcode_info_for(index);
        }
        self.stream_info(index)
            .filter(|_| self.track(index).is_some_and(AudioTrack::needs_conversion))
    }
}

#[derive(Deserialize)]
struct FfOutput {
    #[serde(default)]
    streams: Vec<FfStream>,
    format: Option<FfFormat>,
}

#[derive(Deserialize)]
struct FfStream {
    index: usize,
    codec_type: Option<String>,
    codec_name: Option<String>,
    channels: Option<u32>,
    #[serde(default)]
    disposition: HashMap<String, i64>,
    #[serde(default)]
    tags: HashMap<String, String>,
}

#[derive(Deserialize)]
struct FfFormat {
    duration: Option<String>,
}

/// Picks the audio track: the first whose language tag matches one of
/// `langs` (in order of preference), otherwise the first audio track.
fn parse(json: &str, langs: &[String]) -> Option<Probe> {
    let out: FfOutput = serde_json::from_str(json).ok()?;
    let kind = |s: &FfStream, k: &str| s.codec_type.as_deref() == Some(k);
    let video_codec = out
        .streams
        .iter()
        .find(|s| kind(s, "video") && s.disposition.get("attached_pic") != Some(&1))
        .and_then(|s| s.codec_name.clone());
    let audios: Vec<&FfStream> = out.streams.iter().filter(|s| kind(s, "audio")).collect();
    let lang_of = |s: &FfStream| s.tags.get("language").map(|l| l.to_ascii_lowercase());
    let preferred = langs.iter().find_map(|want| {
        audios
            .iter()
            .find(|s| lang_of(s).is_some_and(|l| l.eq_ignore_ascii_case(want)))
    });
    // The track the TV starts with when it plays the file itself. To be safe,
    // a track only counts when it is first and nothing else claims default.
    let is_default = |s: &FfStream| s.disposition.get("default") == Some(&1);
    let tv_pick = audios
        .first()
        .filter(|first| is_default(first) || !audios.iter().any(|s| is_default(s)));
    let tv_pick = tv_pick.map(|s| s.index);
    let chosen = preferred.or(audios.first()).map(|s| s.index);
    let chosen_preferred = preferred.is_some();
    let audio = audios
        .iter()
        .map(|s| {
            let tag = |k: &str| {
                let v = s.tags.iter().find(|(name, _)| name.eq_ignore_ascii_case(k));
                v.map(|(_, v)| v.trim().to_string())
                    .filter(|v| !v.is_empty())
            };
            AudioTrack {
                index: s.index,
                codec: s.codec_name.clone().unwrap_or_default(),
                channels: s.channels.unwrap_or(0),
                language: tag("language"),
                title: tag("title"),
            }
        })
        .collect();
    let duration = out
        .format
        .and_then(|f| f.duration)
        .and_then(|d| d.parse::<f64>().ok())
        .filter(|d| d.is_finite() && *d > 0.0);
    Some(Probe {
        duration,
        video_codec,
        audio,
        chosen,
        chosen_preferred,
        tv_pick,
    })
}

type CacheKey = (Option<SystemTime>, u64);
type Cache = HashMap<PathBuf, (CacheKey, Option<Arc<Probe>>)>;

pub struct Prober {
    enabled: bool,
    audio_langs: Vec<String>,
    cache: Mutex<Cache>,
}

impl Prober {
    pub fn new(enabled: bool, audio_langs: Vec<String>) -> Self {
        Prober {
            enabled,
            audio_langs,
            cache: Mutex::new(HashMap::new()),
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Probe result for a file; cached until its size or mtime changes.
    /// `None` when disabled or ffprobe failed (the file is then served directly).
    pub fn probe(&self, path: &Path) -> Option<Arc<Probe>> {
        if !self.enabled {
            return None;
        }
        let meta = std::fs::metadata(path).ok()?;
        let key = (meta.modified().ok(), meta.len());
        if let Some((k, p)) = self.cache.lock().unwrap().get(path)
            && *k == key
        {
            return p.clone();
        }
        let result = run_ffprobe(path, &self.audio_langs).map(Arc::new);
        debug!("probed {}: {result:?}", path.display());
        self.cache
            .lock()
            .unwrap()
            .insert(path.to_path_buf(), (key, result.clone()));
        result
    }

    /// Probes many files in parallel to warm the cache before a folder listing.
    pub fn probe_many(&self, paths: &[PathBuf]) {
        if !self.enabled || paths.is_empty() {
            return;
        }
        let next = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..paths.len().min(8) {
                s.spawn(|| {
                    loop {
                        let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(p) = paths.get(i) else { break };
                        self.probe(p);
                    }
                });
            }
        });
    }
}

fn run_ffprobe(path: &Path, langs: &[String]) -> Option<Probe> {
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
        ])
        .arg(path)
        .output();
    match out {
        Ok(o) if o.status.success() => parse(&String::from_utf8_lossy(&o.stdout), langs),
        Ok(o) => {
            warn!(
                "ffprobe {}: {}",
                path.display(),
                String::from_utf8_lossy(&o.stderr).trim()
            );
            None
        }
        Err(e) => {
            warn!("ffprobe {}: {e}", path.display());
            None
        }
    }
}

/// True when both ffmpeg and ffprobe can be run.
pub fn tools_available() -> bool {
    ["ffmpeg", "ffprobe"].iter().all(|t| {
        Command::new(t)
            .arg("-version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(index: usize, codec: &str, channels: u32) -> AudioTrack {
        AudioTrack {
            index,
            codec: codec.into(),
            channels,
            language: None,
            title: None,
        }
    }

    fn probe(video: &str, audio: &str, ch: u32) -> Probe {
        Probe {
            duration: Some(60.0),
            video_codec: Some(video.into()),
            audio: vec![track(1, audio, ch)],
            chosen: Some(1),
            chosen_preferred: true,
            tv_pick: Some(1),
        }
    }

    #[test]
    fn decision() {
        let needs = |v, a, ch| probe(v, a, ch).transcode_info().is_some();
        assert!(!needs("h264", "aac", 2));
        assert!(needs("h264", "ac3", 6));
        assert!(needs("hevc", "dts", 2));
        assert!(needs("h264", "truehd", 8));
        assert!(!needs("vp9", "ac3", 6));
        let mut hidden = probe("h264", "aac", 2);
        hidden.tv_pick = None;
        assert!(hidden.transcode_info().unwrap().copy_audio);
        hidden.chosen_preferred = false;
        assert!(hidden.transcode_info().is_none());
        assert!(!probe("h264", "ac3", 6).transcode_info().unwrap().copy_audio);
        assert!(!probe("h264", "dts", 2).transcode_info().unwrap().copy_audio);
        let mut no_audio = probe("h264", "aac", 2);
        no_audio.audio.clear();
        no_audio.chosen = None;
        assert!(no_audio.transcode_info().is_none());
    }

    #[test]
    fn decision_per_track() {
        let mut p = probe("h264", "aac", 2);
        p.audio.push(track(2, "ac3", 6));
        p.audio.push(track(3, "aac", 2));
        // The TV's own track is served directly, unless it needs converting.
        assert!(p.transcode_info_for(1).is_none());
        let second = p.transcode_info_for(2).unwrap();
        assert_eq!((second.audio_index, second.copy_audio), (2, false));
        let third = p.transcode_info_for(3).unwrap();
        assert_eq!((third.audio_index, third.copy_audio), (3, true));
        // Any existing track can be streamed; the video stream is not one.
        assert!(p.stream_info(1).is_some());
        assert!(p.stream_info(0).is_none());
        assert!(p.stream_info(9).is_none());
        p.video_codec = Some("vp9".into());
        assert!(!p.can_choose_audio());
        assert!(p.stream_info(2).is_none());
    }

    const JSON: &str = r#"{"streams":[
        {"index":0,"codec_type":"video","codec_name":"h264","disposition":{"default":1}},
        {"index":1,"codec_type":"audio","codec_name":"aac","channels":2,"disposition":{"default":1},"tags":{"language":"cze"}},
        {"index":2,"codec_type":"audio","codec_name":"dts","channels":6,"disposition":{"default":0},"tags":{"language":"ENG"}},
        {"index":3,"codec_type":"audio","codec_name":"ac3","channels":6,"tags":{"language":"ger","title":"Kommentar"}},
        {"index":4,"codec_type":"video","codec_name":"mjpeg","disposition":{"attached_pic":1}}
    ],"format":{"duration":"5423.120000"}}"#;

    fn picked(langs: &[&str]) -> usize {
        let langs: Vec<String> = langs.iter().map(|s| s.to_string()).collect();
        parse(JSON, &langs).unwrap().chosen.unwrap()
    }

    #[test]
    fn parses_ffprobe_json() {
        let p = parse(JSON, &["eng".into()]).unwrap();
        assert_eq!(p.video_codec.as_deref(), Some("h264"));
        assert_eq!(p.duration, Some(5423.12));
        assert_eq!((p.chosen, p.tv_pick), (Some(2), Some(1)));
        assert_eq!(p.audio.len(), 3);
        let a = &p.audio[1];
        assert_eq!((a.index, a.codec.as_str(), a.channels), (2, "dts", 6));
        assert_eq!(a.language.as_deref(), Some("ENG"));
        assert_eq!(p.audio[2].title.as_deref(), Some("Kommentar"));
    }

    #[test]
    fn language_preference() {
        assert_eq!(picked(&["eng"]), 2);
        assert_eq!(picked(&["ger", "eng"]), 3);
        assert_eq!(picked(&["fre", "eng"]), 2);
        // No match: first audio track, not the default-flagged one.
        assert_eq!(picked(&["fre"]), 1);
        assert_eq!(picked(&[]), 1);
    }

    fn hidden(json: &str) -> bool {
        parse(json, &["eng".into()])
            .unwrap()
            .transcode_info()
            .is_some()
    }

    #[test]
    fn english_hidden_behind_other_track() {
        let v = r#"{"index":0,"codec_type":"video","codec_name":"h264"}"#;
        let a = |i: u32, lang: &str, def: u8| {
            format!(
                r#"{{"index":{i},"codec_type":"audio","codec_name":"aac","channels":2,"disposition":{{"default":{def}}},"tags":{{"language":"{lang}"}}}}"#
            )
        };
        let doc = |s: &[String]| format!(r#"{{"streams":[{v},{}]}}"#, s.join(","));
        // English first and default: TV plays it anyway.
        assert!(!hidden(&doc(&[a(1, "eng", 1), a(2, "cze", 0)])));
        // English first, no defaults at all.
        assert!(!hidden(&doc(&[a(1, "eng", 0), a(2, "cze", 0)])));
        // English second.
        assert!(hidden(&doc(&[a(1, "cze", 1), a(2, "eng", 0)])));
        // English first but another track is flagged default.
        assert!(hidden(&doc(&[a(1, "eng", 0), a(2, "cze", 1)])));
        // No English: nothing to force.
        assert!(!hidden(&doc(&[a(1, "cze", 1), a(2, "ger", 0)])));
    }
}
