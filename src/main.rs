mod audio;
mod config;
mod descriptions;
mod didl;
mod http;
mod httpc;
mod library;
mod probe;
mod push;
mod remote;
mod renderer;
mod settings;
mod soap;
mod ssdp;
mod xml;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::Parser;
use tracing::{info, warn};

use crate::config::{Cli, Command, Config};
use crate::http::AppState;
use crate::library::Library;
use crate::settings::Settings;

/// Where the server keeps a file of its own.
fn data_file(name: &str) -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("stream").join(name))
}

/// A stable device UUID, so the TV keeps recognizing the same server.
fn device_uuid() -> String {
    let path = data_file("uuid");
    if let Some(p) = &path
        && let Ok(s) = std::fs::read_to_string(p)
        && let Ok(u) = uuid::Uuid::parse_str(s.trim())
    {
        return u.to_string();
    }
    let u = uuid::Uuid::new_v4().to_string();
    if let Some(p) = &path {
        let saved = p
            .parent()
            .map(std::fs::create_dir_all)
            .transpose()
            .and_then(|_| std::fs::write(p, &u));
        if let Err(e) = saved {
            warn!("could not save device UUID to {}: {e}", p.display());
        }
    }
    u
}

fn lan_ip() -> Result<Ipv4Addr> {
    match local_ip_address::local_ip().context("detecting LAN IP address (use --ip)")? {
        IpAddr::V4(ip) => Ok(ip),
        IpAddr::V6(_) => anyhow::bail!("no IPv4 LAN address found; use --ip"),
    }
}

async fn sigterm() {
    match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        Ok(mut s) => {
            s.recv().await;
        }
        Err(_) => std::future::pending().await,
    }
}

/// A running media server: HTTP plus SSDP announcements.
pub struct Server {
    pub ip: Ipv4Addr,
    pub state: Arc<AppState>,
    pub ssdp: Arc<ssdp::Ssdp>,
    pub http: tokio::task::JoinHandle<std::io::Result<()>>,
}

pub fn advertised_ip(cfg: &Config) -> Result<Ipv4Addr> {
    match cfg.ip {
        Some(ip) => Ok(ip),
        None => lan_ip(),
    }
}

async fn start_server(cfg: &Config) -> Result<Server> {
    cfg.require_media()?;
    let transcode = cfg.transcode && probe::tools_available();
    if cfg.transcode && !transcode {
        warn!("ffmpeg/ffprobe not found in PATH; audio transcoding disabled");
    }
    let prober = Arc::new(probe::Prober::new(transcode, cfg.audio_lang.clone()));
    let library = Arc::new(Library::new(&cfg.media_dirs, prober.clone())?);
    let ip = advertised_ip(cfg)?;
    let uuid = device_uuid();
    let base_url = format!("http://{ip}:{}", cfg.port);

    let state = Arc::new(AppState {
        settings: Settings::load(
            data_file("settings.json"),
            cfg.audio_profile_flag,
            cfg.audio_profile_file,
        ),
        name: cfg.name.clone(),
        uuid: uuid.clone(),
        base_url: base_url.clone(),
        library: library.clone(),
        remote: remote::RemoteState::new(ip),
    });

    let listener =
        tokio::net::TcpListener::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, cfg.port)))
            .await
            .with_context(|| {
                format!(
                    "binding HTTP port {} (is another stream server running? use --port)",
                    cfg.port
                )
            })?;
    let app = http::router(state.clone()).into_make_service_with_connect_info::<SocketAddr>();
    let http = tokio::spawn(async move { axum::serve(listener, app).await });

    let ssdp = ssdp::Ssdp::bind(ip, &uuid, format!("{base_url}/description.xml"))?;
    tokio::spawn(ssdp.clone().run());

    info!("\"{}\" serving at {base_url}", cfg.name);
    info!("  remote control: {base_url}/");
    info!(
        "  audio transcoding (stereo downmix): {}",
        if prober.enabled() { "on" } else { "off" }
    );
    if prober.enabled() {
        info!("  preferred audio language: {}", cfg.audio_lang.join(", "));
        info!("  audio profile: {}", state.settings.audio().profile.name());
    }
    for root in library.roots() {
        info!("  media folder: {}", root.path.display());
    }
    Ok(Server {
        ip,
        state,
        ssdp,
        http,
    })
}

async fn serve(cfg: Config) -> Result<()> {
    let mut srv = start_server(&cfg).await?;
    tokio::select! {
        r = &mut srv.http => r.context("HTTP server task")?.context("HTTP server")?,
        _ = tokio::signal::ctrl_c() => info!("shutting down"),
        _ = sigterm() => info!("terminated"),
    }
    srv.ssdp.byebye().await;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt().with_target(false).init();

    let mut cli = Cli::parse();
    let cmd = cli.cmd.take();
    let cfg = Config::load(cli)?;
    match cmd {
        None => serve(cfg).await,
        Some(Command::Tvs { wait }) => push::tvs(&cfg, wait).await,
        Some(Command::Play { file, tv }) => push::play(cfg, file, tv).await,
    }
}
