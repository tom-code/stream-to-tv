//! The remote control: a web page for phones and tablets, and the JSON API
//! behind it. It browses the library, starts a video on a TV with a chosen
//! audio track, and controls playback.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{Query, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::audio::AudioSettings;
use crate::didl;
use crate::http::AppState;
use crate::library::{Kind, Library, Listing, ROOT_ID, Tracks};
use crate::push::{DISCOVER_WAIT, Seek, hint, seek_target, state_name};
use crate::renderer::{self, Renderer};
use crate::soap::UpnpError;

/// A TV may still report "stopped" for a while after it was told to play.
const LOAD_GRACE: Duration = Duration::from_secs(20);

type St = State<Arc<AppState>>;

/// What was last started on a TV from here.
#[derive(Clone)]
struct Playing {
    title: String,
    duration: Option<f64>,
    since: Instant,
}

pub struct RemoteState {
    ip: Ipv4Addr,
    /// TVs found by the last search; None before the first one.
    tvs: Mutex<Option<Vec<Renderer>>>,
    /// Held while searching, so concurrent requests share one search.
    searching: tokio::sync::Mutex<()>,
    /// By TV id.
    playing: Mutex<HashMap<String, Playing>>,
}

impl RemoteState {
    pub fn new(ip: Ipv4Addr) -> Self {
        RemoteState {
            ip,
            tvs: Mutex::new(None),
            searching: tokio::sync::Mutex::new(()),
            playing: Mutex::default(),
        }
    }

    fn known(&self) -> Option<Vec<Renderer>> {
        self.tvs.lock().unwrap().clone()
    }

    async fn search(&self) -> Result<Vec<Renderer>, ApiError> {
        let found = renderer::discover(self.ip, DISCOVER_WAIT).await?;
        *self.tvs.lock().unwrap() = Some(found.clone());
        Ok(found)
    }

    /// The TVs on the network, searching if none are known yet or on request.
    async fn tvs(&self, refresh: bool) -> Result<Vec<Renderer>, ApiError> {
        let known = |s: &Self| s.known().filter(|l| !refresh && !l.is_empty());
        if let Some(list) = known(self) {
            return Ok(list);
        }
        let _guard = self.searching.lock().await;
        match known(self) {
            Some(list) => Ok(list),
            None => self.search().await,
        }
    }

    fn known_tv(&self, id: &str) -> Option<Renderer> {
        self.known()?.into_iter().find(|t| t.id == id)
    }

    /// Looks a TV up by id, searching again if it isn't known. Clients only
    /// ever name a TV that was discovered, never an address.
    async fn tv(&self, id: &str) -> Result<Renderer, ApiError> {
        if let Some(tv) = self.known_tv(id) {
            return Ok(tv);
        }
        self.find_again(id).await
    }

    async fn find_again(&self, id: &str) -> Result<Renderer, ApiError> {
        self.tvs(true)
            .await?
            .into_iter()
            .find(|t| t.id == id)
            .ok_or_else(tv_missing)
    }

    fn playing(&self, tv: &str) -> Option<Playing> {
        self.playing.lock().unwrap().get(tv).cloned()
    }
}

#[derive(Debug)]
struct ApiError {
    status: StatusCode,
    error: String,
    hint: Option<&'static str>,
}

impl ApiError {
    fn new(status: StatusCode, error: &str) -> Self {
        ApiError {
            status,
            error: error.into(),
            hint: None,
        }
    }
}

fn tv_missing() -> ApiError {
    ApiError {
        hint: Some("is it switched on and on the same network?"),
        ..ApiError::new(StatusCode::NOT_FOUND, "The TV was not found")
    }
}

/// Failures talking to a TV.
impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        warn!("remote control: {e:#}");
        ApiError {
            status: StatusCode::BAD_GATEWAY,
            error: format!("{e:#}"),
            hint: hint(&e),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = serde_json::json!({ "error": self.error, "hint": self.hint });
        (self.status, Json(body)).into_response()
    }
}

type ApiResult<T> = Result<Json<T>, ApiError>;

pub fn router() -> Router<Arc<AppState>> {
    let api = Router::new()
        .route("/api/browse", get(browse))
        .route("/api/tracks", get(tracks))
        .route("/api/tvs", get(tvs))
        .route("/api/play", post(play))
        .route("/api/control", post(control))
        .route("/api/status", get(status))
        .route("/api/settings", get(settings).post(save_settings))
        .route_layer(middleware::from_fn(check_host));
    Router::new().route("/", get(page)).merge(api)
}

async fn page() -> Response {
    (
        [
            (header::CACHE_CONTROL, "no-cache"),
            (header::X_FRAME_OPTIONS, "DENY"),
        ],
        Html(include_str!("remote.html")),
    )
        .into_response()
}

/// Whether a `Host` header names this machine directly. A public domain name
/// means a website pointed its own name at us (DNS rebinding) to get around
/// the browser's same-origin policy.
fn local_host(host: &str) -> bool {
    let name = if let Some(v6) = host.strip_prefix('[') {
        v6.split(']').next().unwrap_or("")
    } else {
        host.split(':').next().unwrap_or("")
    };
    let name = name.trim_end_matches('.').to_ascii_lowercase();
    !name.is_empty()
        && (name.parse::<IpAddr>().is_ok() || !name.contains('.') || name.ends_with(".local"))
}

/// Together with POST bodies having to be `application/json`, which other
/// sites can't send without a CORS preflight we never grant, this keeps
/// websites from controlling the TV through a visitor's browser.
async fn check_host(headers: HeaderMap, req: Request, next: Next) -> Response {
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok());
    if !host.is_some_and(local_host) {
        return ApiError::new(
            StatusCode::FORBIDDEN,
            "Open this page by the server's IP address",
        )
        .into_response();
    }
    next.run(req).await
}

/// Runs a library lookup, which reads the disk, off the async threads.
async fn lookup<T: Send + 'static>(
    st: &AppState,
    f: impl FnOnce(&Library) -> Option<T> + Send + 'static,
) -> Result<T, ApiError> {
    let lib = st.library.clone();
    tokio::task::spawn_blocking(move || f(&lib))
        .await
        .ok()
        .flatten()
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "Not found; was it moved or deleted?"))
}

#[derive(Deserialize)]
struct IdQuery {
    id: Option<String>,
}

async fn browse(State(st): St, Query(q): Query<IdQuery>) -> ApiResult<Listing> {
    let id = q.id.unwrap_or_else(|| ROOT_ID.into());
    lookup(&st, move |lib| lib.listing(&id)).await.map(Json)
}

async fn tracks(State(st): St, Query(q): Query<IdQuery>) -> ApiResult<Tracks> {
    let id = q.id.unwrap_or_default();
    lookup(&st, move |lib| lib.tracks(&id)).await.map(Json)
}

#[derive(Deserialize)]
struct TvsQuery {
    #[serde(default)]
    refresh: bool,
}

#[derive(Serialize)]
struct TvInfo {
    id: String,
    name: String,
    model: String,
}

async fn tvs(State(st): St, Query(q): Query<TvsQuery>) -> ApiResult<Vec<TvInfo>> {
    let found = st.remote.tvs(q.refresh).await?;
    let list = found.into_iter().map(|t| TvInfo {
        id: t.id,
        name: t.name,
        model: t.model,
    });
    Ok(Json(list.collect()))
}

#[derive(Deserialize)]
struct PlayRequest {
    tv: String,
    id: String,
    /// Audio stream index; None leaves the choice to the server and the TV.
    track: Option<usize>,
}

async fn play(State(st): St, Json(req): Json<PlayRequest>) -> ApiResult<()> {
    let PlayRequest { tv, id, track } = req;
    let entry = lookup(&st, move |lib| lib.video_with_track(&id, track)).await?;
    let (uri, _) = didl::resource(&entry, &st.base_url)
        .ok_or_else(|| ApiError::new(StatusCode::BAD_REQUEST, "Not a video"))?;
    let metadata = didl::render(std::slice::from_ref(&entry), &st.base_url);

    let mut tv = st.remote.tv(&tv).await?;
    // Loading has a long timeout, for the TV's "allow this device?" prompt.
    // Ask something quick first, to notice a TV that is off or has moved.
    if let Err(e) = tv.transport_state().await
        && e.downcast_ref::<UpnpError>().is_none()
    {
        info!("{} does not answer, searching again: {e:#}", tv.name);
        tv = st.remote.find_again(&tv.id).await?;
    }

    info!("loading \"{}\" on {} ({uri})", entry.title, tv.name);
    st.remote.playing.lock().unwrap().remove(&tv.id);
    tv.load_and_play(&uri, &metadata).await?;
    let duration = match entry.kind {
        Kind::Video { duration, .. } => duration,
        Kind::Container { .. } => None,
    };
    st.remote.playing.lock().unwrap().insert(
        tv.id,
        Playing {
            title: entry.title,
            duration,
            since: Instant::now(),
        },
    );
    Ok(Json(()))
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Action {
    Pause,
    Resume,
    Stop,
    /// To `secs` from the start.
    Seek,
    /// By `secs`, back if negative.
    Skip,
}

#[derive(Deserialize)]
struct ControlRequest {
    tv: String,
    action: Action,
    #[serde(default)]
    secs: f64,
}

async fn control(State(st): St, Json(req): Json<ControlRequest>) -> ApiResult<()> {
    let tv = st.remote.tv(&req.tv).await?;
    let seek = match req.action {
        Action::Pause => {
            tv.pause().await?;
            return Ok(Json(()));
        }
        Action::Resume => {
            tv.play().await?;
            return Ok(Json(()));
        }
        Action::Stop => {
            tv.stop().await?;
            st.remote.playing.lock().unwrap().remove(&tv.id);
            return Ok(Json(()));
        }
        Action::Seek => Seek::To(req.secs),
        Action::Skip => Seek::By(req.secs),
    };
    let (pos, duration) = tv.position().await?;
    let duration = duration.or_else(|| st.remote.playing(&tv.id)?.duration);
    tv.seek(seek_target(seek, pos, duration)?).await?;
    Ok(Json(()))
}

#[derive(Deserialize)]
struct StatusQuery {
    tv: String,
}

#[derive(Serialize)]
struct Status {
    /// playing, paused, loading, stopped, ...
    state: String,
    position: Option<f64>,
    duration: Option<f64>,
    /// None when the video was not started from here.
    title: Option<String>,
}

async fn status(State(st): St, Query(q): Query<StatusQuery>) -> ApiResult<Status> {
    // Polled every few seconds, so this must not search for a missing TV.
    let tv = st.remote.known_tv(&q.tv).ok_or_else(tv_missing)?;
    let raw = tv.transport_state().await?;
    let mut state = state_name(&raw);
    let mut playing = st.remote.playing(&tv.id);
    if matches!(state, "stopped" | "no media") {
        if playing
            .as_ref()
            .is_some_and(|p| p.since.elapsed() < LOAD_GRACE)
        {
            state = "loading";
        } else {
            st.remote.playing.lock().unwrap().remove(&tv.id);
            playing = None;
        }
    }
    let (position, duration) = match state {
        "stopped" | "no media" => (None, None),
        _ => tv.position().await.unwrap_or_default(),
    };
    Ok(Json(Status {
        state: state.to_string(),
        position,
        duration: duration.or(playing.as_ref().and_then(|p| p.duration)),
        title: playing.map(|p| p.title),
    }))
}

#[derive(Serialize)]
struct SettingsInfo {
    #[serde(flatten)]
    audio: AudioSettings,
    /// False when nothing is ever converted, so the profile has no effect.
    transcoding: bool,
}

async fn settings(State(st): St) -> Json<SettingsInfo> {
    Json(SettingsInfo {
        audio: st.settings.audio(),
        transcoding: st.library.transcoding(),
    })
}

async fn save_settings(State(st): St, Json(audio): Json<AudioSettings>) -> ApiResult<()> {
    if !audio.is_valid() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "Audio level out of range",
        ));
    }
    let failed = |e: String| {
        warn!("remote control: {e}");
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "The settings could not be saved",
        )
    };
    tokio::task::spawn_blocking(move || st.settings.set_audio(audio))
        .await
        .map_err(|e| failed(e.to_string()))?
        .map_err(|e| failed(format!("{e:#}")))?;
    info!("audio profile set to {}", audio.profile.name());
    Ok(Json(()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;

    use crate::httpc::{self, Url};
    use crate::probe::Prober;
    use crate::renderer::tests::fake_tv;

    #[test]
    fn hosts() {
        for ok in [
            "192.168.1.5:8200",
            "192.168.1.5",
            "localhost:8200",
            "[::1]:8200",
            "tom-mac.local:8200",
            "Tom-Mac.LOCAL.",
            "mac",
        ] {
            assert!(local_host(ok), "{ok}");
        }
        for bad in [
            "evil.com",
            "evil.com:8200",
            "192.168.1.5.evil.com",
            "",
            ":80",
        ] {
            assert!(!local_host(bad), "{bad}");
        }
    }

    const T: Duration = Duration::from_secs(5);

    #[tokio::test]
    async fn plays_and_controls() {
        let (loc, log) = fake_tv().await;
        let (_, doc) = httpc::request("GET", &loc, &[], "", T).await.unwrap();
        let tv = Renderer::from_description(&loc, &doc).unwrap();
        let tv_id = tv.id.clone();

        let dir = std::env::temp_dir().join(format!("stream-remote-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("A & B.mkv"), b"1234").unwrap();
        let prober = Arc::new(Prober::new(false, Vec::new()));
        let library = Library::new(std::slice::from_ref(&dir), prober).unwrap();
        let id = library.listing(ROOT_ID).unwrap().items[0].id.clone();
        let remote = RemoteState::new(Ipv4Addr::LOCALHOST);
        *remote.tvs.lock().unwrap() = Some(vec![tv]);
        let state = Arc::new(AppState {
            settings: crate::settings::Settings::load(None, None, None),
            name: "t".into(),
            uuid: "u".into(),
            base_url: "http://h:1".into(),
            library: Arc::new(library),
            remote,
        });
        let app = crate::http::router(state).into_make_service_with_connect_info::<SocketAddr>();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, app).await });
        let url = |p: &str| Url::parse(&format!("http://127.0.0.1:{port}{p}")).unwrap();
        let json = [("Content-Type", "application/json")];
        let post = async |path: &str, body: serde_json::Value| {
            httpc::request("POST", &url(path), &json, &body.to_string(), T)
                .await
                .unwrap()
        };
        let status = async || -> serde_json::Value {
            let u = url(&format!("/api/status?tv={tv_id}"));
            let (code, body) = httpc::request("GET", &u, &[], "", T).await.unwrap();
            assert_eq!(code, 200, "{body}");
            serde_json::from_str(&body).unwrap()
        };

        assert_eq!(status().await["title"], serde_json::Value::Null);
        let play = serde_json::json!({ "tv": tv_id, "id": id, "track": null });
        // What a form on another website could send.
        let form = [("Content-Type", "text/plain")];
        let (code, _) = httpc::request("POST", &url("/api/play"), &form, &play.to_string(), T)
            .await
            .unwrap();
        assert_eq!(code, 415);

        let (code, body) = post("/api/play", play).await;
        assert_eq!(code, 200, "{body}");
        let s = status().await;
        assert_eq!(s["title"], "A & B");
        assert_eq!(s["state"], "playing");
        assert_eq!(s["position"], 600.0);
        assert_eq!(s["duration"], 6000.0);

        for (action, secs) in [
            ("seek", 9999.0),
            ("skip", -30.0),
            ("pause", 0.0),
            ("stop", 0.0),
        ] {
            let body = serde_json::json!({ "tv": tv_id, "action": action, "secs": secs });
            let (code, body) = post("/api/control", body).await;
            assert_eq!(code, 200, "{action}: {body}");
        }
        assert_eq!(status().await["title"], serde_json::Value::Null);

        let get_settings = async || -> serde_json::Value {
            let u = url("/api/settings");
            let (code, body) = httpc::request("GET", &u, &[], "", T).await.unwrap();
            assert_eq!(code, 200, "{body}");
            serde_json::from_str(&body).unwrap()
        };
        let before = get_settings().await;
        assert_eq!(before["profile"], "neutral");
        assert_eq!(before["transcoding"], false);
        let new = |center: f64| {
            let mix =
                serde_json::json!({ "center_db": center, "surround_db": -9.0, "night": true });
            serde_json::json!({ "profile": "custom", "custom": mix })
        };
        assert_eq!(post("/api/settings", new(40.0)).await.0, 400);
        let u = url("/api/settings");
        let (code, _) = httpc::request("POST", &u, &form, &new(2.0).to_string(), T)
            .await
            .unwrap();
        assert_eq!(code, 415);
        assert_eq!(get_settings().await, before);
        assert_eq!(post("/api/settings", new(2.0)).await.0, 200);
        let after = get_settings().await;
        assert_eq!(after["profile"], "custom");
        assert_eq!(after["custom"], new(2.0)["custom"]);

        let missing = serde_json::json!({ "tv": tv_id, "id": id, "track": 7 });
        assert_eq!(post("/api/play", missing).await.0, 404);
        let track_url = url(&format!("/media/{id}.a7.ts"));
        let (code, _) = httpc::request("GET", &track_url, &[], "", T).await.unwrap();
        assert_eq!(code, 404);

        let log = log.lock().unwrap();
        let of = |a: &str| log.iter().filter(|(n, _)| n == a).collect::<Vec<_>>();
        let set = of("SetAVTransportURI");
        assert_eq!(set.len(), 1);
        assert_eq!(set[0].1["CurrentURI"], format!("http://h:1/media/{id}.mkv"));
        let seeks: Vec<_> = of("Seek").iter().map(|s| s.1["Target"].clone()).collect();
        assert_eq!(seeks, ["1:39:55", "0:09:30"]);
        assert_eq!(of("Pause").len(), 1);
        assert_eq!(of("Stop").len(), 2); // before loading, and at the end
        std::fs::remove_dir_all(dir).unwrap();
    }
}
