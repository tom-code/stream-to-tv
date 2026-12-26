# stream — DLNA movie server

A small DLNA/UPnP media server in Rust. It shows up as a source on a DLNA TV, where you browse your movie folders and play files directly, with seeking. You can also use your phone as the remote: open the server's web page, pick a movie and an audio track, and it starts on the TV, with pause, stop and seek on the phone (see [Remote control from a phone](#remote-control-from-a-phone)). Files with multichannel or TV-unsupported audio (DTS, TrueHD) are served with a stereo downmix (see [Audio transcoding](#audio-transcoding)).

## Run

```sh
cargo build --release
./target/release/stream --media /Volumes/data/movies --media ~/Videos --name "Mac Movies"
```

Options (CLI overrides the config file):

| flag | default | |
|---|---|---|
| `-m, --media <DIR>` | – | media folder, repeatable |
| `-n, --name` | `Rust DLNA` | name shown on the TV |
| `-p, --port` | `8200` | HTTP port |
| `--ip` | auto | LAN IPv4 to advertise (set this if auto-detection picks the wrong interface, e.g. VPN) |
| `--no-transcode` | off | never transcode; serve every file as it is |
| `--audio-profile <P>` | `neutral` | how transcoded audio is mixed: `neutral`, `dialogue`, `night`, `custom` |
| `--audio-lang <LANG>` | `eng` | preferred audio language for transcoded files (ISO 639-2, repeatable for fallbacks) |
| `-c, --config <FILE>` | – | TOML config |

Example `stream.toml`:

```toml
media_dirs = ["/Volumes/data/movies"]
name = "Mac Movies"
port = 8200
# ip = "192.168.1.23"
# transcode = false
# audio_lang = ["eng", "cze"]
# audio_profile = "dialogue"
```

## Push to TV

Instead of browsing on the TV, you can start a movie from the Mac:

```sh
./target/release/stream tvs                          # list TVs / renderers on the network
./target/release/stream play --media /Volumes/data/movies "/Volumes/data/movies/Some Movie.mkv"
./target/release/stream play --media /Volumes/data/movies --tv living "/Volumes/data/movies/Some Movie.mkv"
```

`play` starts the normal server, finds the TV over SSDP, and tells it, through UPnP AVTransport, to play the file from this server. Transcoding, seeking and the audio options work as they do when browsing. The file must be inside one of the media folders. `--tv` matches part of the TV's name; it is needed when more than one renderer answers, and speakers such as Sonos also show up. `play` exits when the movie ends or is stopped on the TV. Ctrl-C stops the TV and exits.

While it plays, type a command and press Enter:

| command | |
|---|---|
| `p`, `pause` / `r`, `resume` | pause, resume |
| `seek 1:05:00`, `seek 65:00`, `seek 3900` | jump to a time |
| `+30`, `-2:00`, `seek +5:00` | jump forward or back |
| `s`, `status` | state and position, e.g. `playing  0:42:10 / 1:58:03 (36%)` |
| `q`, `stop` | stop the TV and exit |

The first time, a Samsung TV asks whether to allow the device. If you refused, change it under Settings → General → External Device Manager → Device Connection Manager. The TV must be switched on; in standby it doesn't answer.

## Remote control from a phone

While the server runs, open `http://<mac-ip>:8200/` on a phone or tablet on the same network (the address is printed at startup). Browse to a movie and tap it, and it starts on the TV. If it has more than one audio track, you choose one first. The bar at the bottom pauses, stops and seeks.

- The TV must be switched on. With more than one TV, choose it under **⚙ Settings**; the phone remembers the choice. ⟳ searches again.
- **⚙ Settings** also sets the [audio profile](#audio-transcoding), for the whole server. A movie that is playing changes at the next seek.
- The choice lists every audio track. A track the TV wouldn't start with by itself, or can't play, is streamed through `ffmpeg` as described below, without embedded subtitles.
- When the video can't be copied into MPEG-TS (VP9, AV1), or without `ffmpeg` or with `--no-transcode`, there is no choice: the TV plays the file and picks the track.
- There is no login: anyone on your network can use it. Other websites can't. Open it by IP address, `localhost` or a `.local` name; other host names are refused.

## Audio transcoding

The server runs `ffprobe` on each file it lists, if `ffmpeg` and `ffprobe` are in `PATH`. Some files need their audio converted: those whose default audio track has more than 2 channels, or uses DTS or TrueHD. Those files are streamed through `ffmpeg` as MPEG-TS. The video is copied untouched, and the audio becomes AAC 256k stereo with a neutral ITU downmix: centre and surrounds at −3 dB, LFE at −6 dB, normalized so it can't clip. Seeking uses DLNA time seek. Stereo files the TV can play are served directly, as before.

Audio profiles (the remote control's settings page, `--audio-profile`, or `audio_profile` in the config file):

| profile | what it does |
|---|---|
| `neutral` (default) | the ITU downmix above |
| `dialogue` | centre at 0 dB and surrounds at −6 dB: speech sits about 6 dB further forward. Stereo sources are unchanged |
| `night` | `dialogue` plus a compressor (above −36 dB, 3:1, +12 dB make-up) and a −1 dB limiter. Dialogue gets about 10 dB louder, and the gap to explosions shrinks from about 26 dB to about 9 dB. Stereo tracks are re-encoded too, so they get the compression. Lower the TV volume when switching to it |
| `custom` | centre (−6 to +6 dB), surrounds (−20 to 0 dB) and the `night` compression, as set on the settings page |

A profile chosen on the settings page is saved in `~/Library/Application Support/stream/settings.json` and overrides the config file. `--audio-profile` overrides both when the server starts; the page can still change it while the server runs.

Profiles only affect files that go through ffmpeg. Stereo files the TV plays directly are untouched.

The server picks one audio track per file: the first track tagged with the preferred language (`--audio-lang`, default `eng`, tried in order), otherwise the first audio track. Whether a file gets transcoded depends on that track. A file also goes through ffmpeg when its preferred-language track isn't the one the TV would start with: the first audio track, unless another track is flagged default. If that track is already stereo AAC, AC3, E-AC3 or MP3, it is copied as it is, without re-encoding. Other files are served directly with all their tracks, and the TV picks one.

This only works when the video can be copied into MPEG-TS (H.264, HEVC, MPEG-2, MPEG-4, VC-1). Embedded subtitles are dropped from transcoded streams. Probe results are cached in memory, so the first listing of a large folder takes a moment.

On the TV, open **Source** (or Media / Connected Devices) and pick the server.

Notes:
- On macOS, allow incoming connections when the firewall prompts on first run.
- The Mac and the TV must be on the same network/subnet (SSDP multicast).
- Supported: mp4, m4v, mkv, avi, mov, ts/m2ts, wmv, mpg, webm, flv, 3gp. Whether a file plays depends on the TV's codec support.
- The device UUID is kept in `~/Library/Application Support/stream/uuid`, so the TV sees the same server across restarts.
