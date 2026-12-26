use std::io::SeekFrom;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::Router;
use axum::body::Body;
use axum::body::Bytes;
use axum::extract::{ConnectInfo, Path, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use futures_util::StreamExt;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncSeekExt};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio_util::io::ReaderStream;
use tracing::{debug, info, warn};

use crate::audio::AudioSettings;
use crate::descriptions::{self, CD_SCPD, CM_SCPD, SAMSUNG_FEATURES};
use crate::didl::{self, DLNA_FLAGS};
use crate::library::{Library, video_mime};
use crate::probe::TranscodeInfo;
use crate::remote;
use crate::settings::Settings;
use crate::soap;

pub struct AppState {
    pub settings: Settings,
    pub name: String,
    pub uuid: String,
    pub base_url: String,
    pub library: Arc<Library>,
    pub remote: remote::RemoteState,
}

type St = State<Arc<AppState>>;

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/description.xml", get(description))
        .route("/cd.xml", get(|| async { xml(CD_SCPD.to_string()) }))
        .route("/cm.xml", get(|| async { xml(CM_SCPD.to_string()) }))
        .route("/control/cd", post(control_cd))
        .route("/control/cm", post(control_cm))
        .route("/event/{svc}", any(event))
        .route("/media/{file}", get(media))
        .merge(remote::router())
        .with_state(state)
}

fn xml(body: String) -> Response {
    (
        [(header::CONTENT_TYPE, r#"text/xml; charset="utf-8""#)],
        body,
    )
        .into_response()
}

async fn description(State(st): St, ConnectInfo(peer): ConnectInfo<SocketAddr>) -> Response {
    debug!("{peer} fetched device description");
    xml(descriptions::device(&st.name, &st.uuid))
}

async fn control_cd(
    State(st): St,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: String,
) -> Response {
    let Some((service, action)) = soap::action(&headers) else {
        return soap::fault(401, "Invalid Action");
    };
    let args = crate::xml::action_args(&body, &action);
    match action.as_str() {
        "Browse" => {
            let object_id = args.get("ObjectID").cloned().unwrap_or_else(|| "0".into());
            let flag = args.get("BrowseFlag").cloned().unwrap_or_default();
            let start: usize = args
                .get("StartingIndex")
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(0);
            let count: usize = args
                .get("RequestedCount")
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(0);
            info!("{peer} Browse {flag} id={object_id} start={start} count={count}");

            let lib = st.library.clone();
            let oid = object_id.clone();
            let result = match flag.as_str() {
                "BrowseMetadata" => {
                    tokio::task::spawn_blocking(move || lib.metadata(&oid).map(|e| (vec![e], 1)))
                        .await
                        .ok()
                        .flatten()
                }
                "BrowseDirectChildren" => tokio::task::spawn_blocking(move || {
                    lib.children(&oid).map(|all| {
                        let total = all.len();
                        let take = if count == 0 { usize::MAX } else { count };
                        (
                            all.into_iter().skip(start).take(take).collect::<Vec<_>>(),
                            total,
                        )
                    })
                })
                .await
                .ok()
                .flatten(),
                _ => return soap::fault(402, "Invalid Args"),
            };
            let Some((entries, total)) = result else {
                warn!("no such object {object_id}");
                return soap::fault(701, "No such object");
            };
            soap::ok(
                &service,
                &action,
                &[
                    ("Result", didl::render(&entries, &st.base_url)),
                    ("NumberReturned", entries.len().to_string()),
                    ("TotalMatches", total.to_string()),
                    ("UpdateID", "1".into()),
                ],
            )
        }
        "GetSystemUpdateID" => soap::ok(&service, &action, &[("Id", "1".into())]),
        "GetSearchCapabilities" => soap::ok(&service, &action, &[("SearchCaps", String::new())]),
        "GetSortCapabilities" => soap::ok(&service, &action, &[("SortCaps", "dc:title".into())]),
        "X_GetFeatureList" => soap::ok(
            &service,
            &action,
            &[("FeatureList", SAMSUNG_FEATURES.into())],
        ),
        other => {
            warn!("{peer} unsupported ContentDirectory action {other}");
            soap::fault(401, "Invalid Action")
        }
    }
}

const SOURCE_MIMES: &[&str] = &[
    "video/mp4",
    "video/x-mkv",
    "video/x-msvideo",
    "video/quicktime",
    "video/mp2t",
    "video/x-ms-wmv",
    "video/mpeg",
    "video/webm",
    "video/x-flv",
    "video/3gpp",
];

async fn control_cm(headers: HeaderMap) -> Response {
    let Some((service, action)) = soap::action(&headers) else {
        return soap::fault(401, "Invalid Action");
    };
    match action.as_str() {
        "GetProtocolInfo" => {
            let source = SOURCE_MIMES
                .iter()
                .map(|m| didl::protocol_info(m))
                .chain(std::iter::once(didl::transcode_protocol_info()))
                .collect::<Vec<_>>()
                .join(",");
            soap::ok(
                &service,
                &action,
                &[("Source", source), ("Sink", String::new())],
            )
        }
        "GetCurrentConnectionIDs" => soap::ok(&service, &action, &[("ConnectionIDs", "0".into())]),
        "GetCurrentConnectionInfo" => soap::ok(
            &service,
            &action,
            &[
                ("RcsID", "-1".into()),
                ("AVTransportID", "-1".into()),
                ("ProtocolInfo", String::new()),
                ("PeerConnectionManager", String::new()),
                ("PeerConnectionID", "-1".into()),
                ("Direction", "Output".into()),
                ("Status", "OK".into()),
            ],
        ),
        _ => soap::fault(401, "Invalid Action"),
    }
}

/// GENA eventing stub: accept subscriptions so clients are happy; we never
/// send events because the library has no change tracking.
async fn event(method: Method) -> Response {
    match method.as_str() {
        "SUBSCRIBE" => {
            let sid = format!("uuid:{}", uuid::Uuid::new_v4());
            (
                StatusCode::OK,
                [("SID", sid), ("TIMEOUT", "Second-1800".to_string())],
            )
                .into_response()
        }
        "UNSUBSCRIBE" => StatusCode::OK.into_response(),
        _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
}

/// Parses a single `bytes=` range. `Ok(None)` means "ignore the header and
/// send the whole file"; `Err(())` means the range is unsatisfiable.
fn parse_range(value: &str, size: u64) -> Result<Option<(u64, u64)>, ()> {
    let Some(spec) = value.trim().strip_prefix("bytes=") else {
        return Ok(None);
    };
    if spec.contains(',') {
        return Ok(None); // multi-range: just send everything
    }
    let Some((a, b)) = spec.trim().split_once('-') else {
        return Ok(None);
    };
    let (a, b) = (a.trim(), b.trim());
    let (start, end) = if a.is_empty() {
        let Ok(n) = b.parse::<u64>() else {
            return Ok(None);
        };
        if n == 0 {
            return Err(());
        }
        (size.saturating_sub(n), size.saturating_sub(1))
    } else {
        let Ok(start) = a.parse::<u64>() else {
            return Ok(None);
        };
        let end = if b.is_empty() {
            size.saturating_sub(1)
        } else {
            match b.parse::<u64>() {
                Ok(e) => e.min(size.saturating_sub(1)),
                Err(_) => return Ok(None),
            }
        };
        (start, end)
    };
    if size == 0 || start >= size || start > end {
        return Err(());
    }
    Ok(Some((start, end)))
}

/// Splits a media file name: `<id>.<ext>`, or `<id>.a<track>.ts` for a
/// stream with a particular audio track.
fn parse_media_name(file: &str) -> Option<(&str, Option<usize>, &str)> {
    let (id, rest) = file.split_once('.').unwrap_or((file, ""));
    match rest.split_once('.') {
        None => Some((id, None, rest)),
        Some((track, ext)) if ext.eq_ignore_ascii_case("ts") => {
            Some((id, Some(track.strip_prefix('a')?.parse().ok()?), ext))
        }
        Some(_) => None,
    }
}

async fn media(
    State(st): St,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(file): Path<String>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    let hdr = |n: &str| headers.get(n).and_then(|v| v.to_str().ok()).unwrap_or("-");
    info!(
        "{peer} {method} /media/{file} ua={:?} range={} timeseek={} features={}",
        hdr("user-agent"),
        hdr("range"),
        hdr("timeseekrange.dlna.org"),
        hdr("getcontentfeatures.dlna.org"),
    );
    let Some((id, track, ext)) = parse_media_name(&file) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let id = id.to_string();
    let wants_ts = ext.eq_ignore_ascii_case("ts");
    let lib = st.library.clone();
    let found = tokio::task::spawn_blocking(move || lib.media(&id, track))
        .await
        .ok()
        .flatten();
    let Some((path, transcode)) = found else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if wants_ts && let Some(info) = transcode {
        // Read per request, so a changed profile applies from the next seek.
        let audio = st.settings.audio();
        return transcode_response(peer, &path, &info, &audio, &method, &headers);
    }
    let mut f = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(e) => {
            warn!("open {}: {e}", path.display());
            return StatusCode::NOT_FOUND.into_response();
        }
    };
    let size = match f.metadata().await {
        Ok(m) => m.len(),
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    let mime = path
        .extension()
        .and_then(|e| e.to_str())
        .and_then(video_mime)
        .unwrap_or("application/octet-stream");

    let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    let (status, start, len) = match range.map(|r| parse_range(r, size)) {
        Some(Ok(Some((s, e)))) => (StatusCode::PARTIAL_CONTENT, s, e - s + 1),
        Some(Err(())) => {
            return (
                StatusCode::RANGE_NOT_SATISFIABLE,
                [(header::CONTENT_RANGE, format!("bytes */{size}"))],
            )
                .into_response();
        }
        _ => (StatusCode::OK, 0, size),
    };
    info!(
        "{peer} {method} {} [{}]",
        path.file_name().unwrap_or_default().to_string_lossy(),
        range.unwrap_or("full")
    );

    let mut resp = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, mime)
        .header(header::CONTENT_LENGTH, len)
        .header(header::ACCEPT_RANGES, "bytes")
        .header("transferMode.dlna.org", "Streaming")
        .header("contentFeatures.dlna.org", DLNA_FLAGS);
    if status == StatusCode::PARTIAL_CONTENT {
        resp = resp.header(
            header::CONTENT_RANGE,
            format!("bytes {start}-{}/{size}", start + len - 1),
        );
    }
    if let Ok(modified) = tokio::fs::metadata(&path).await.and_then(|m| m.modified())
        && let Ok(v) = HeaderValue::from_str(&httpdate::fmt_http_date(modified))
    {
        resp = resp.header(header::LAST_MODIFIED, v);
    }

    let body = if method == Method::HEAD {
        Body::empty()
    } else {
        if start > 0 && f.seek(SeekFrom::Start(start)).await.is_err() {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
        Body::from_stream(ReaderStream::with_capacity(f.take(len), 256 * 1024))
    };
    resp.body(body)
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// Start time from a `TimeSeekRange.dlna.org: npt=<start>-[<end>]` header.
fn parse_npt(value: &str) -> Option<f64> {
    let spec = value.trim().strip_prefix("npt=")?;
    let (start, _) = spec.split_once('-').unwrap_or((spec, ""));
    didl::parse_time(start)
}

fn transcode_response(
    peer: SocketAddr,
    path: &std::path::Path,
    info: &TranscodeInfo,
    audio: &AudioSettings,
    method: &Method,
    headers: &HeaderMap,
) -> Response {
    let copy_audio = info.copy_audio && audio.copies_stereo();
    let seek = headers
        .get("TimeSeekRange.dlna.org")
        .and_then(|v| v.to_str().ok())
        .and_then(parse_npt)
        .filter(|&s| s > 0.0);
    if let (Some(s), Some(d)) = (seek, info.duration)
        && s >= d
    {
        return StatusCode::RANGE_NOT_SATISFIABLE.into_response();
    }
    info!(
        "{peer} {method} {} [{}, audio #{}, from {}]",
        path.file_name().unwrap_or_default().to_string_lossy(),
        if copy_audio {
            "remux".to_string()
        } else {
            format!("transcode {}", audio.profile.name())
        },
        info.audio_index,
        didl::fmt_duration(seek.unwrap_or(0.0))
    );

    let mut resp = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, didl::TRANSCODE_MIME)
        .header("transferMode.dlna.org", "Streaming")
        .header("contentFeatures.dlna.org", didl::TRANSCODE_FLAGS);
    if let Some(d) = info.duration {
        let d = didl::fmt_duration(d);
        let start = didl::fmt_duration(seek.unwrap_or(0.0));
        if seek.is_some() || headers.contains_key("TimeSeekRange.dlna.org") {
            resp = resp.header("TimeSeekRange.dlna.org", format!("npt={start}-{d}/{d}"));
        }
        resp = resp.header("X-Content-Duration", d);
    }
    if method == Method::HEAD {
        // A body of unknown length, so HEAD advertises the same framing as
        // GET (chunked). `Body::empty()` would make hyper send
        // `Content-Length: 0`, and Samsung TVs then treat the file as empty.
        let unknown = futures_util::stream::empty::<Result<axum::body::Bytes, std::io::Error>>();
        return resp
            .body(Body::from_stream(unknown))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }

    let mut cmd = tokio::process::Command::new("ffmpeg");
    cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin"]);
    if let Some(s) = seek {
        // -copyts keeps the source timestamps, so the stream starts at the
        // seek position instead of 0; the TV shows its position from them.
        // -noaccurate_seek: the copied video can only start at the keyframe
        // before the seek point, so let the transcoded audio start there too.
        // Otherwise audio is trimmed to the exact seek time and the stream
        // opens with up to a GOP (several seconds) of video without audio,
        // which makes Samsung TVs abort with "network error".
        cmd.arg("-ss")
            .arg(format!("{s:.3}"))
            .args(["-noaccurate_seek", "-copyts"]);
    }
    cmd.arg("-i")
        .arg(path)
        .args(["-map", "0:v:0", "-map"])
        .arg(format!("0:{}", info.audio_index))
        .args(["-c:v", "copy"]);
    if copy_audio {
        cmd.args(["-c:a", "copy"]);
    } else {
        cmd.arg("-af").arg(audio.filter());
        cmd.args(["-c:a", "aac", "-b:a", "256k", "-ac", "2"]);
    }
    cmd.args(["-sn", "-dn", "-f", "mpegts", "pipe:1"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            warn!("spawning ffmpeg: {e}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let name = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    // Set once the client has gone away: ffmpeg's "Broken pipe" errors that
    // follow are expected (every seek closes the previous stream), not warnings.
    let ended = Arc::new(AtomicBool::new(false));
    let ended_log = ended.clone();
    tokio::spawn(async move {
        let mut lines = tokio::io::BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if ended_log.load(Ordering::Relaxed) {
                debug!("ffmpeg [{name}]: {line}");
            } else {
                warn!("ffmpeg [{name}]: {line}");
            }
        }
    });
    // The child lives as long as the body stream: when the TV disconnects the
    // stream is dropped and ffmpeg is killed.
    let mut guard = StreamGuard {
        _child: child,
        ended,
        peer,
        name: path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
        sent: 0,
        started: std::time::Instant::now(),
    };
    let stream = read_ahead(stdout).map(move |chunk| {
        let g = &mut guard; // capture the whole guard, not just one field
        if let Ok(c) = &chunk {
            g.sent += c.len() as u64;
        }
        chunk
    });
    resp.body(Body::from_stream(stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// How much of ffmpeg's output may be buffered ahead of the TV, per stream.
const READ_AHEAD: u32 = 32 * 1024 * 1024;

/// Reads `src` in a separate task, up to `READ_AHEAD` bytes ahead of the
/// consumer. ffmpeg's stdout pipe holds only ~64 KiB, so without this ffmpeg
/// runs in lockstep with the TV and any stall on its side (disk, encoder,
/// muxer) reaches the TV directly. With it, ffmpeg (which copies video far
/// faster than real time) keeps a large backlog ready for the TV's bursts.
/// The task ends when `src` ends or the returned stream is dropped.
fn read_ahead<R>(src: R) -> impl futures_util::Stream<Item = std::io::Result<Bytes>> + Send
where
    R: tokio::io::AsyncRead + Send + Unpin + 'static,
{
    let budget = Arc::new(Semaphore::new(READ_AHEAD as usize));
    // The byte budget is the real limit; the count only has to be large enough
    // never to bind first, even when the pipe yields small reads.
    let (tx, rx) = mpsc::channel::<(std::io::Result<Bytes>, OwnedSemaphorePermit)>(8192);
    tokio::spawn(async move {
        let mut chunks = ReaderStream::with_capacity(src, 256 * 1024);
        while let Some(chunk) = chunks.next().await {
            let n = chunk.as_ref().map_or(0, |b| b.len()) as u32;
            let Ok(permit) = budget.clone().acquire_many_owned(n).await else {
                break;
            };
            if tx.send((chunk, permit)).await.is_err() {
                break; // client gone
            }
        }
    });
    futures_util::stream::unfold(rx, |mut rx| async move {
        // The permit is dropped here, returning its bytes to the budget as the
        // chunk is handed to the HTTP body.
        let (chunk, _permit) = rx.recv().await?;
        Some((chunk, rx))
    })
}

/// Owns the ffmpeg process for one response; logs how much was sent when the
/// stream ends or the client goes away, then kills ffmpeg (kill_on_drop).
struct StreamGuard {
    _child: tokio::process::Child,
    ended: Arc<AtomicBool>,
    peer: SocketAddr,
    name: String,
    sent: u64,
    started: std::time::Instant,
}

impl Drop for StreamGuard {
    fn drop(&mut self) {
        self.ended.store(true, Ordering::Relaxed);
        info!(
            "{} transcode of {} ended: {:.1} MB in {:.1}s",
            self.peer,
            self.name,
            self.sent as f64 / 1e6,
            self.started.elapsed().as_secs_f64()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{READ_AHEAD, parse_media_name, parse_npt, parse_range, read_ahead};
    use futures_util::StreamExt;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn read_ahead_passes_data_through() {
        let data: Vec<u8> = (0..3_000_000u32).map(|i| i as u8).collect();
        let out: Vec<u8> = read_ahead(std::io::Cursor::new(data.clone()))
            .map(|c| c.unwrap().to_vec())
            .concat()
            .await;
        assert_eq!(out, data);
    }

    #[tokio::test]
    async fn read_ahead_stops_at_budget() {
        let (mut w, r) = tokio::io::duplex(64 * 1024);
        let _stream = read_ahead(r); // never polled: nothing is consumed
        let total = READ_AHEAD as usize + 4 * 1024 * 1024;
        let writer = tokio::spawn(async move {
            let buf = vec![0u8; 64 * 1024];
            let mut written = 0;
            while written < total && w.write_all(&buf).await.is_ok() {
                written += buf.len();
            }
            written
        });
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert!(!writer.is_finished(), "reader buffered past its budget");
        writer.abort();
    }

    #[test]
    fn media_names() {
        assert_eq!(parse_media_name("abc.mkv"), Some(("abc", None, "mkv")));
        assert_eq!(parse_media_name("abc.ts"), Some(("abc", None, "ts")));
        assert_eq!(parse_media_name("abc.a2.ts"), Some(("abc", Some(2), "ts")));
        assert_eq!(parse_media_name("abc"), Some(("abc", None, "")));
        assert_eq!(parse_media_name("abc.a2.mkv"), None);
        assert_eq!(parse_media_name("abc.ax.ts"), None);
        assert_eq!(parse_media_name("abc.2.ts"), None);
    }

    #[test]
    fn npt() {
        assert_eq!(parse_npt("npt=0-"), Some(0.0));
        assert_eq!(parse_npt("npt=123.5-"), Some(123.5));
        assert_eq!(parse_npt("npt=1:02:03.5-"), Some(3723.5));
        assert_eq!(parse_npt("npt=00:10:00.000-01:00:00.000"), Some(600.0));
        assert_eq!(parse_npt(" npt=10"), Some(10.0));
        assert_eq!(parse_npt("bytes=0-"), None);
        assert_eq!(parse_npt("npt=abc-"), None);
        assert_eq!(parse_npt("npt=1:2-"), None);
    }

    #[test]
    fn ranges() {
        assert_eq!(parse_range("bytes=0-", 100), Ok(Some((0, 99))));
        assert_eq!(parse_range("bytes=10-19", 100), Ok(Some((10, 19))));
        assert_eq!(parse_range("bytes=90-200", 100), Ok(Some((90, 99))));
        assert_eq!(parse_range("bytes=-10", 100), Ok(Some((90, 99))));
        assert_eq!(parse_range("bytes=-500", 100), Ok(Some((0, 99))));
        assert_eq!(parse_range("bytes=100-", 100), Err(()));
        assert_eq!(parse_range("bytes=20-10", 100), Err(()));
        assert_eq!(parse_range("bytes=0-1,5-6", 100), Ok(None));
        assert_eq!(parse_range("items=0-1", 100), Ok(None));
        assert_eq!(parse_range("bytes=abc", 100), Ok(None));
    }
}
