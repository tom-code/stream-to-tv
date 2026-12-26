//! `stream tvs` and `stream play`: push a video to a TV and control it with
//! typed commands while it plays.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::io::{AsyncBufReadExt, BufReader};
use tracing::{info, warn};

use crate::config::Config;
use crate::didl::{self, fmt_hms};
use crate::library::Kind;
use crate::renderer::{self, Renderer};
use crate::soap::UpnpError;

pub(crate) const DISCOVER_WAIT: Duration = Duration::from_secs(3);
const POLL_EVERY: Duration = Duration::from_secs(2);
/// Seeks never go closer to the end than this, so the TV doesn't just stop.
const END_MARGIN: f64 = 5.0;

const HELP: &str =
    "commands: p/pause, r/resume, seek <time>, +<time>, -<time>, s/status, q/stop, help
  times: 1:05:00, 65:00 or 3900 (seconds); seek +5:00 and -30 are relative";

pub async fn tvs(cfg: &Config, wait: u64) -> Result<()> {
    let ip = crate::advertised_ip(cfg)?;
    let found = renderer::discover(ip, Duration::from_secs(wait)).await?;
    if found.is_empty() {
        println!("no TVs found (is the TV on and on the same network as {ip}?)");
    }
    for r in found {
        let model = if r.model.is_empty() { "?" } else { &r.model };
        println!("{} — {model} — {}", r.name, r.avt.host);
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Seek {
    To(f64),
    By(f64),
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Cmd {
    Pause,
    Resume,
    Seek(Seek),
    Status,
    Stop,
    Help,
}

/// A clock time as typed: `H:MM:SS`, `M:SS` or plain seconds.
fn parse_clock(s: &str) -> Option<f64> {
    let parts: Vec<&str> = s.split(':').collect();
    if parts.len() > 3 || parts.iter().any(|p| p.is_empty()) {
        return None;
    }
    let mut secs = 0.0;
    for (i, p) in parts.iter().enumerate() {
        let v: f64 = if i + 1 == parts.len() {
            p.parse().ok()?
        } else {
            p.parse::<u32>().ok()? as f64
        };
        if v < 0.0 || (i > 0 && v >= 60.0) {
            return None;
        }
        secs = secs * 60.0 + v;
    }
    secs.is_finite().then_some(secs)
}

fn parse_seek(arg: &str) -> Result<Seek> {
    let arg = arg.trim();
    let bad = || anyhow::anyhow!("bad time \"{arg}\"; use 1:05:00, 65:00 or 3900");
    if let Some(t) = arg.strip_prefix('+') {
        Ok(Seek::By(parse_clock(t).ok_or_else(bad)?))
    } else if let Some(t) = arg.strip_prefix('-') {
        Ok(Seek::By(-parse_clock(t).ok_or_else(bad)?))
    } else {
        Ok(Seek::To(parse_clock(arg).ok_or_else(bad)?))
    }
}

/// Parses a typed command; an empty line gives None.
fn parse_cmd(line: &str) -> Result<Option<Cmd>> {
    let line = line.trim();
    if line.is_empty() {
        return Ok(None);
    }
    if line.starts_with(['+', '-']) {
        return Ok(Some(Cmd::Seek(parse_seek(line)?)));
    }
    let (word, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
    let rest = rest.trim();
    let cmd = match word.to_lowercase().as_str() {
        "p" | "pause" => Cmd::Pause,
        "r" | "resume" | "play" => Cmd::Resume,
        "s" | "status" => Cmd::Status,
        "q" | "quit" | "stop" => Cmd::Stop,
        "h" | "help" | "?" => Cmd::Help,
        "seek" if rest.is_empty() => bail!("seek needs a time, e.g. seek 1:05:00"),
        "seek" => return Ok(Some(Cmd::Seek(parse_seek(rest)?))),
        other => bail!("unknown command \"{other}\"; type help"),
    };
    if !rest.is_empty() {
        bail!("\"{word}\" takes no argument");
    }
    Ok(Some(cmd))
}

/// The absolute target of a seek, kept inside the movie.
pub(crate) fn seek_target(seek: Seek, pos: Option<f64>, duration: Option<f64>) -> Result<f64> {
    let t = match seek {
        Seek::To(t) => t,
        Seek::By(d) => pos.context("the TV does not report its position")? + d,
    };
    let max = duration.map_or(f64::INFINITY, |d| (d - END_MARGIN).max(0.0));
    Ok(t.clamp(0.0, max))
}

pub(crate) fn state_name(s: &str) -> &str {
    match s {
        "PLAYING" => "playing",
        "PAUSED_PLAYBACK" => "paused",
        "STOPPED" => "stopped",
        "TRANSITIONING" => "loading",
        "NO_MEDIA_PRESENT" => "no media",
        other => other,
    }
}

async fn print_status(tv: &Renderer, state: &str) {
    match tv.position().await {
        Ok((Some(pos), Some(dur))) => println!(
            "{:<8} {} / {} ({:.0}%)",
            state_name(state),
            fmt_hms(pos),
            fmt_hms(dur),
            100.0 * pos / dur
        ),
        Ok((Some(pos), None)) => println!("{:<8} {}", state_name(state), fmt_hms(pos)),
        _ => println!("{}", state_name(state)),
    }
}

/// Explains errors the TV gives when it won't accept a push.
pub(crate) fn hint(e: &anyhow::Error) -> Option<&'static str> {
    match e.downcast_ref::<UpnpError>().and_then(|u| u.code) {
        Some(710) => Some("the TV can't seek in this stream"),
        Some(c) if (700..800).contains(&c) => Some(
            "check that the TV allows this Mac: Settings → General → External Device Manager → Device Connection Manager",
        ),
        Some(_) => None,
        None => e
            .to_string()
            .contains("timed out")
            .then_some("if the TV shows an \"allow this device?\" prompt, accept it and try again"),
    }
}

fn report(e: &anyhow::Error) {
    match hint(e) {
        Some(h) => println!("{e:#}\n  ({h})"),
        None => println!("{e:#}"),
    }
}

async fn run_cmd(tv: &Renderer, cmd: Cmd) -> Result<()> {
    match cmd {
        Cmd::Pause => tv.pause().await?,
        Cmd::Resume => tv.play().await?,
        Cmd::Seek(s) => {
            let (pos, dur) = match s {
                Seek::By(_) => tv.position().await?,
                Seek::To(_) => (None, tv.position().await.ok().and_then(|p| p.1)),
            };
            let t = seek_target(s, pos, dur)?;
            println!("seeking to {}", fmt_hms(t));
            tv.seek(t).await?;
        }
        Cmd::Status | Cmd::Stop | Cmd::Help => {}
    }
    Ok(())
}

pub async fn play(cfg: Config, file: PathBuf, tv_name: Option<String>) -> Result<()> {
    cfg.require_media()?;
    if !file.is_file() {
        bail!("no such file: {}", file.display());
    }
    let srv = crate::start_server(&cfg).await?;
    let result = push_and_control(&cfg, &srv, file, tv_name).await;
    srv.ssdp.byebye().await;
    result
}

async fn push_and_control(
    cfg: &Config,
    srv: &crate::Server,
    file: PathBuf,
    tv_name: Option<String>,
) -> Result<()> {
    let lib = srv.state.library.clone();
    let path = file.clone();
    let entry = tokio::task::spawn_blocking(move || lib.metadata(&lib.id_for_path(&path)?))
        .await?
        .with_context(|| {
            let dirs: Vec<_> = cfg
                .media_dirs
                .iter()
                .map(|d| d.display().to_string())
                .collect();
            format!(
                "{} is not a video inside the media folders ({})",
                file.display(),
                dirs.join(", ")
            )
        })?;
    let (uri, _) = didl::resource(&entry, &srv.state.base_url).context("not a video")?;
    let metadata = didl::render(std::slice::from_ref(&entry), &srv.state.base_url);
    if let Kind::Video {
        transcode: Some(_), ..
    } = entry.kind
    {
        info!(
            "streaming with audio converted to stereo ({})",
            srv.state.settings.audio().profile.name()
        );
    }

    let tv = renderer::pick(
        renderer::discover(srv.ip, DISCOVER_WAIT).await?,
        tv_name.as_deref(),
    )?;
    info!("loading \"{}\" on {} ({uri})", entry.title, tv.name);
    if let Err(e) = tv.load_and_play(&uri, &metadata).await {
        report(&e);
        return Err(e.context(format!("could not start playback on {}", tv.name)));
    }
    println!("playing \"{}\" on {}. {HELP}", entry.title, tv.name);

    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut stdin_open = true;
    let mut poll = tokio::time::interval(POLL_EVERY);
    let mut state = String::new();
    let mut started = false;
    let ctrl_c = tokio::signal::ctrl_c();
    let term = crate::sigterm();
    tokio::pin!(ctrl_c, term);

    let stop_tv = loop {
        tokio::select! {
            _ = poll.tick() => match tv.transport_state().await {
                Ok(s) => {
                    if s != state {
                        state = s;
                        print_status(&tv, &state).await;
                    }
                    started |= matches!(state.as_str(), "PLAYING" | "PAUSED_PLAYBACK");
                    if started && matches!(state.as_str(), "STOPPED" | "NO_MEDIA_PRESENT") {
                        println!("playback ended");
                        break false;
                    }
                }
                Err(e) => warn!("asking the TV for its state: {e:#}"),
            },
            line = lines.next_line(), if stdin_open => match line {
                Ok(Some(line)) => match parse_cmd(&line) {
                    Ok(None) => {}
                    Ok(Some(Cmd::Stop)) => break true,
                    Ok(Some(Cmd::Help)) => println!("{HELP}"),
                    Ok(Some(cmd)) => {
                        match run_cmd(&tv, cmd).await {
                            Ok(()) => {
                                // Let the TV settle before asking where it is.
                                if cmd != Cmd::Status {
                                    tokio::time::sleep(Duration::from_millis(500)).await;
                                }
                                match tv.transport_state().await {
                                    Ok(s) => state = s,
                                    Err(e) => warn!("asking the TV for its state: {e:#}"),
                                }
                                print_status(&tv, &state).await;
                            }
                            Err(e) => report(&e),
                        }
                    }
                    Err(e) => println!("{e}"),
                },
                Ok(None) | Err(_) => stdin_open = false,
            },
            _ = &mut ctrl_c => break true,
            _ = &mut term => break true,
        }
    };
    if stop_tv {
        match tv.stop().await {
            Ok(()) => println!("stopped"),
            Err(e) => warn!("stopping the TV: {e:#}"),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clocks() {
        assert_eq!(parse_clock("1:05:00"), Some(3900.0));
        assert_eq!(parse_clock("65:00"), Some(3900.0));
        assert_eq!(parse_clock("3900"), Some(3900.0));
        assert_eq!(parse_clock("1:30.5"), Some(90.5));
        assert_eq!(parse_clock("1:60"), None);
        assert_eq!(parse_clock("1::0"), None);
        assert_eq!(parse_clock("1:2:3:4"), None);
        assert_eq!(parse_clock("abc"), None);
    }

    #[test]
    fn commands() {
        let c = |s| parse_cmd(s).unwrap();
        assert_eq!(c(""), None);
        assert_eq!(c("p"), Some(Cmd::Pause));
        assert_eq!(c(" PAUSE "), Some(Cmd::Pause));
        assert_eq!(c("resume"), Some(Cmd::Resume));
        assert_eq!(c("play"), Some(Cmd::Resume));
        assert_eq!(c("s"), Some(Cmd::Status));
        assert_eq!(c("q"), Some(Cmd::Stop));
        assert_eq!(c("help"), Some(Cmd::Help));
        assert_eq!(c("seek 1:05:00"), Some(Cmd::Seek(Seek::To(3900.0))));
        assert_eq!(c("seek 65:00"), Some(Cmd::Seek(Seek::To(3900.0))));
        assert_eq!(c("seek 3900"), Some(Cmd::Seek(Seek::To(3900.0))));
        assert_eq!(c("+30"), Some(Cmd::Seek(Seek::By(30.0))));
        assert_eq!(c("-2:00"), Some(Cmd::Seek(Seek::By(-120.0))));
        assert_eq!(c("seek +5:00"), Some(Cmd::Seek(Seek::By(300.0))));
        assert!(parse_cmd("seek").is_err());
        assert!(parse_cmd("seek soon").is_err());
        assert!(parse_cmd("pause now").is_err());
        assert!(parse_cmd("rewind").is_err());
    }

    #[test]
    fn seek_targets() {
        assert_eq!(
            seek_target(Seek::To(60.0), None, Some(100.0)).unwrap(),
            60.0
        );
        assert_eq!(
            seek_target(Seek::To(500.0), None, Some(100.0)).unwrap(),
            95.0
        );
        assert_eq!(seek_target(Seek::To(500.0), None, None).unwrap(), 500.0);
        assert_eq!(
            seek_target(Seek::By(-30.0), Some(10.0), Some(100.0)).unwrap(),
            0.0
        );
        assert_eq!(
            seek_target(Seek::By(30.0), Some(10.0), Some(100.0)).unwrap(),
            40.0
        );
        assert!(seek_target(Seek::By(30.0), None, Some(100.0)).is_err());
    }

    #[test]
    fn hints() {
        let e = |code| {
            anyhow::Error::new(UpnpError {
                action: "X".into(),
                code: Some(code),
                desc: String::new(),
            })
        };
        assert!(hint(&e(716)).unwrap().contains("Device Connection Manager"));
        assert!(hint(&e(710)).unwrap().contains("seek"));
        assert!(hint(&e(501)).is_none());
        assert!(
            hint(&anyhow::anyhow!("POST x: timed out after 30s"))
                .unwrap()
                .contains("allow")
        );
    }
}
