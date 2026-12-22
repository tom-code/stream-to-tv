//! DIDL-Lite metadata for ContentDirectory Browse results.

use crate::library::{Entry, Kind};
use crate::xml::escape;

/// DLNA flags: streaming transfer mode, byte-range seeking, DLNA 1.5.
pub const DLNA_FLAGS: &str =
    "DLNA.ORG_OP=01;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000000000000000000000000000";

/// DLNA flags for ffmpeg output: time-based seek only, converted content.
pub const TRANSCODE_FLAGS: &str =
    "DLNA.ORG_OP=10;DLNA.ORG_CI=1;DLNA.ORG_FLAGS=01700000000000000000000000000000";

pub const TRANSCODE_MIME: &str = "video/mp2t";

pub fn protocol_info(mime: &str) -> String {
    format!("http-get:*:{mime}:{DLNA_FLAGS}")
}

pub fn transcode_protocol_info() -> String {
    format!("http-get:*:{TRANSCODE_MIME}:{TRANSCODE_FLAGS}")
}

/// Seconds as a DIDL/NPT duration, `H:MM:SS.mmm`.
pub fn fmt_duration(secs: f64) -> String {
    let ms = (secs.max(0.0) * 1000.0).round() as u64;
    format!(
        "{}:{:02}:{:02}.{:03}",
        ms / 3_600_000,
        ms / 60_000 % 60,
        ms / 1000 % 60,
        ms % 1000
    )
}

/// Parses a time: plain seconds ("123.4") or "H:MM:SS(.ms)", as used in
/// DLNA NPT ranges and AVTransport position info.
pub fn parse_time(s: &str) -> Option<f64> {
    let s = s.trim();
    let secs = if s.contains(':') {
        let parts: Vec<&str> = s.split(':').collect();
        let [h, m, sec] = parts[..] else {
            return None;
        };
        h.parse::<u64>().ok()? as f64 * 3600.0
            + m.parse::<u64>().ok()? as f64 * 60.0
            + sec.parse::<f64>().ok()?
    } else {
        s.parse::<f64>().ok()?
    };
    (secs.is_finite() && secs >= 0.0).then_some(secs)
}

/// Whole seconds as `H:MM:SS`, the AVTransport Seek REL_TIME target format.
pub fn fmt_hms(secs: f64) -> String {
    let s = secs.max(0.0).round() as u64;
    format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

pub fn media_url(base_url: &str, id: &str, ext: &str) -> String {
    format!("{base_url}/media/{id}.{ext}")
}

/// URL and protocolInfo a renderer should use to play a video entry.
pub fn resource(e: &Entry, base_url: &str) -> Option<(String, String)> {
    match &e.kind {
        Kind::Video {
            transcode: Some(t), ..
        } => {
            // The track is part of the URL, so every seek request keeps it.
            let ext = format!("a{}.ts", t.audio_index);
            Some((media_url(base_url, &e.id, &ext), transcode_protocol_info()))
        }
        Kind::Video { mime, ext, .. } => {
            Some((media_url(base_url, &e.id, ext), protocol_info(mime)))
        }
        Kind::Container { .. } => None,
    }
}

pub fn render(entries: &[Entry], base_url: &str) -> String {
    let mut out = String::from(
        r#"<DIDL-Lite xmlns="urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/" xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:upnp="urn:schemas-upnp-org:metadata-1-0/upnp/" xmlns:dlna="urn:schemas-dlna-org:metadata-1-0/" xmlns:sec="http://www.sec.co.kr/">"#,
    );
    for e in entries {
        let id = escape(&e.id);
        let parent = escape(&e.parent_id);
        let title = escape(&e.title);
        match &e.kind {
            Kind::Container { child_count } => out.push_str(&format!(
                r#"<container id="{id}" parentID="{parent}" restricted="1" searchable="0" childCount="{child_count}"><dc:title>{title}</dc:title><upnp:class>object.container.storageFolder</upnp:class></container>"#
            )),
            Kind::Video {
                size,
                duration,
                transcode,
                ..
            } => {
                let duration = transcode
                    .as_ref()
                    .map(|t| t.duration)
                    .unwrap_or(*duration)
                    .map(|d| format!(r#" duration="{}""#, fmt_duration(d)))
                    .unwrap_or_default();
                let (url, pi) = resource(e, base_url).unwrap_or_default();
                let size = if transcode.is_some() {
                    String::new()
                } else {
                    format!(r#" size="{size}""#)
                };
                let (url, pi) = (escape(&url), escape(&pi));
                out.push_str(&format!(
                    r#"<item id="{id}" parentID="{parent}" restricted="1"><dc:title>{title}</dc:title><upnp:class>object.item.videoItem.movie</upnp:class><res protocolInfo="{pi}"{size}{duration}>{url}</res></item>"#
                ));
            }
        }
    }
    out.push_str("</DIDL-Lite>");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_titles() {
        let e = Entry {
            id: "abc".into(),
            parent_id: "0".into(),
            title: "Fast & <Furious>".into(),
            kind: Kind::Video {
                size: 10,
                mime: "video/mp4",
                ext: "mp4".into(),
                duration: None,
                transcode: None,
            },
        };
        let x = render(&[e], "http://1.2.3.4:8200");
        assert!(x.contains("<dc:title>Fast &amp; &lt;Furious&gt;</dc:title>"));
        assert!(x.contains(">http://1.2.3.4:8200/media/abc.mp4</res>"));
        assert!(x.contains(r#"size="10""#));
        assert!(!x.contains("duration="));
    }

    #[test]
    fn transcoded_item() {
        let e = Entry {
            id: "abc".into(),
            parent_id: "0".into(),
            title: "Movie".into(),
            kind: Kind::Video {
                size: 10,
                mime: "video/x-mkv",
                ext: "mkv".into(),
                duration: Some(5423.12),
                transcode: Some(crate::probe::TranscodeInfo {
                    duration: Some(5423.12),
                    audio_index: 1,
                    copy_audio: false,
                }),
            },
        };
        let x = render(&[e], "http://1.2.3.4:8200");
        assert!(x.contains(">http://1.2.3.4:8200/media/abc.a1.ts</res>"));
        assert!(x.contains(r#"duration="1:30:23.120""#));
        assert!(x.contains("video/mp2t:DLNA.ORG_OP=10"));
        assert!(!x.contains("size="));
    }

    #[test]
    fn resource_matches_render() {
        let e = Entry {
            id: "abc".into(),
            parent_id: "0".into(),
            title: "M".into(),
            kind: Kind::Video {
                size: 1,
                mime: "video/mp4",
                ext: "mp4".into(),
                duration: None,
                transcode: None,
            },
        };
        let (url, pi) = resource(&e, "http://h:1").unwrap();
        let x = render(&[e], "http://h:1");
        assert!(x.contains(&format!(">{url}</res>")));
        assert!(x.contains(&format!(r#"protocolInfo="{pi}""#)));
    }

    #[test]
    fn times() {
        assert_eq!(parse_time("1:02:03.5"), Some(3723.5));
        assert_eq!(parse_time("42"), Some(42.0));
        assert_eq!(parse_time("NOT_IMPLEMENTED"), None);
        assert_eq!(fmt_hms(3723.6), "1:02:04");
        assert_eq!(fmt_hms(-3.0), "0:00:00");
    }

    #[test]
    fn durations() {
        assert_eq!(fmt_duration(0.0), "0:00:00.000");
        assert_eq!(fmt_duration(61.5), "0:01:01.500");
        assert_eq!(fmt_duration(36000.0), "10:00:00.000");
    }
}
