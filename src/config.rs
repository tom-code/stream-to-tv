use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use serde::Deserialize;

use crate::audio::AudioProfile;

/// DLNA media server for streaming movies to a TV.
#[derive(Parser, Debug)]
#[command(version, about)]
pub struct Cli {
    #[command(subcommand)]
    pub cmd: Option<Command>,

    /// Folder with movies (repeat for several folders)
    #[arg(short, long = "media", value_name = "DIR", global = true)]
    pub media: Vec<PathBuf>,

    /// Server name shown on the TV
    #[arg(short, long, global = true)]
    pub name: Option<String>,

    /// HTTP port
    #[arg(short, long, global = true)]
    pub port: Option<u16>,

    /// LAN IPv4 address to advertise (auto-detected by default)
    #[arg(long, global = true)]
    pub ip: Option<Ipv4Addr>,

    /// Never transcode; serve every file as it is
    #[arg(long, global = true)]
    pub no_transcode: bool,

    /// Preferred audio language for transcoded files, as an ISO 639-2 code
    /// like "eng" (repeat for fallbacks; default eng)
    #[arg(long = "audio-lang", value_name = "LANG", global = true)]
    pub audio_lang: Vec<String>,

    /// How transcoded audio is mixed to stereo
    #[arg(long, value_enum, value_name = "PROFILE", global = true)]
    pub audio_profile: Option<AudioProfile>,

    /// Optional TOML config file
    #[arg(short, long, value_name = "FILE", global = true)]
    pub config: Option<PathBuf>,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// List TVs (DLNA media renderers) on the network
    Tvs {
        /// Seconds to wait for TVs to answer
        #[arg(long, default_value_t = 3)]
        wait: u64,
    },
    /// Play a video from the media folders on a TV
    Play {
        /// The video file; it must be inside one of the media folders
        file: PathBuf,
        /// Part of the TV's name, when there is more than one TV
        #[arg(long)]
        tv: Option<String>,
    },
}

#[derive(Deserialize, Default, Debug)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    #[serde(default)]
    media_dirs: Vec<PathBuf>,
    name: Option<String>,
    port: Option<u16>,
    ip: Option<Ipv4Addr>,
    transcode: Option<bool>,
    #[serde(default)]
    audio_lang: Vec<String>,
    audio_profile: Option<AudioProfile>,
}

#[derive(Debug)]
pub struct Config {
    pub media_dirs: Vec<PathBuf>,
    pub name: String,
    pub port: u16,
    pub ip: Option<Ipv4Addr>,
    pub transcode: bool,
    pub audio_lang: Vec<String>,
    /// From the command line; overrides the saved settings.
    pub audio_profile_flag: Option<AudioProfile>,
    /// From the config file; used until something is saved.
    pub audio_profile_file: Option<AudioProfile>,
}

impl Config {
    /// CLI values take precedence over the config file.
    pub fn load(cli: Cli) -> Result<Self> {
        let file = match &cli.config {
            Some(path) => read_file(path)?,
            None => FileConfig::default(),
        };
        let media_dirs = if cli.media.is_empty() {
            file.media_dirs
        } else {
            cli.media
        };
        Ok(Config {
            media_dirs,
            name: cli.name.or(file.name).unwrap_or_else(|| "Rust DLNA".into()),
            port: cli.port.or(file.port).unwrap_or(8200),
            ip: cli.ip.or(file.ip),
            transcode: !cli.no_transcode && file.transcode.unwrap_or(true),
            audio_profile_flag: cli.audio_profile,
            audio_profile_file: file.audio_profile,
            audio_lang: if !cli.audio_lang.is_empty() {
                cli.audio_lang
            } else if !file.audio_lang.is_empty() {
                file.audio_lang
            } else {
                vec!["eng".into()]
            },
        })
    }
}

impl Config {
    pub fn require_media(&self) -> Result<()> {
        if self.media_dirs.is_empty() {
            anyhow::bail!(
                "no media folders given; use --media <DIR> or media_dirs in the config file"
            );
        }
        Ok(())
    }
}

fn read_file(path: &Path) -> Result<FileConfig> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading config {}", path.display()))?;
    toml::from_str(&text).with_context(|| format!("parsing config {}", path.display()))
}
