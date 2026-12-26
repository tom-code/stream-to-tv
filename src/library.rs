//! Maps UPnP object IDs to folders and files on disk.
//!
//! ID `0` is the root. Every other ID is base64url("<root index>/<relative path>"),
//! so IDs are stable across restarts and no database is needed.

use std::cmp::Ordering;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

use std::sync::Arc;

use anyhow::{Context, Result};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Serialize;

use crate::probe::{AudioTrack, Prober, TranscodeInfo};

pub const ROOT_ID: &str = "0";

pub struct Root {
    pub name: String,
    pub path: PathBuf,
}

pub struct Library {
    roots: Vec<Root>,
    prober: Arc<Prober>,
}

#[derive(Debug, Clone)]
pub enum Kind {
    Container {
        child_count: usize,
    },
    Video {
        size: u64,
        mime: &'static str,
        ext: String,
        /// Probed duration in seconds, if known.
        duration: Option<f64>,
        /// Set when the file is served through ffmpeg with a stereo downmix.
        transcode: Option<TranscodeInfo>,
    },
}

#[derive(Debug, Clone)]
pub struct Entry {
    pub id: String,
    pub parent_id: String,
    pub title: String,
    pub kind: Kind,
}

/// A folder's contents by name only, for the remote control page.
#[derive(Debug, Serialize)]
pub struct Listing {
    /// From the top level down to this folder.
    pub path: Vec<Crumb>,
    pub items: Vec<Item>,
}

#[derive(Debug, Serialize)]
pub struct Crumb {
    pub id: String,
    pub title: String,
}

#[derive(Debug, Serialize)]
pub struct Item {
    pub id: String,
    pub title: String,
    pub folder: bool,
}

/// The audio tracks of a video that can be asked for.
#[derive(Debug, Serialize)]
pub struct Tracks {
    pub title: String,
    pub duration: Option<f64>,
    /// Empty when no particular track can be selected.
    pub tracks: Vec<AudioTrack>,
    /// Index of the track that is picked automatically.
    pub default: Option<usize>,
}

/// MIME type for a supported video extension. Samsung TVs are picky:
/// `video/x-mkv` and `video/x-msvideo` work better than the official types.
pub fn video_mime(ext: &str) -> Option<&'static str> {
    Some(match ext.to_ascii_lowercase().as_str() {
        "mp4" | "m4v" => "video/mp4",
        "mkv" => "video/x-mkv",
        "avi" | "divx" => "video/x-msvideo",
        "mov" => "video/quicktime",
        "ts" | "m2ts" | "mts" => "video/mp2t",
        "wmv" => "video/x-ms-wmv",
        "mpg" | "mpeg" | "vob" => "video/mpeg",
        "webm" => "video/webm",
        "flv" => "video/x-flv",
        "3gp" => "video/3gpp",
        _ => return None,
    })
}

fn ext_of(path: &Path) -> Option<String> {
    path.extension()
        .and_then(OsStr::to_str)
        .map(str::to_ascii_lowercase)
}

fn is_hidden(name: &OsStr) -> bool {
    // Also skips macOS "._foo" resource-fork files on external drives.
    name.as_bytes().first() == Some(&b'.')
}

fn encode_id(root: usize, rel: &Path) -> String {
    let mut raw = format!("{root}/").into_bytes();
    raw.extend_from_slice(rel.as_os_str().as_bytes());
    URL_SAFE_NO_PAD.encode(raw)
}

/// Decodes an ID into (root index, relative path); rejects anything that
/// could escape the root (`..`, absolute paths).
fn decode_id(id: &str) -> Option<(usize, PathBuf)> {
    let raw = URL_SAFE_NO_PAD.decode(id).ok()?;
    let slash = raw.iter().position(|&b| b == b'/')?;
    let root: usize = std::str::from_utf8(&raw[..slash]).ok()?.parse().ok()?;
    let rel = PathBuf::from(OsStr::from_bytes(&raw[slash + 1..]));
    if !rel.components().all(|c| matches!(c, Component::Normal(_))) {
        return None;
    }
    Some((root, rel))
}

/// Case-insensitive natural ordering ("Movie 2" < "Movie 10").
fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (mut a, mut b) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (a.peek().copied(), b.peek().copied()) {
            (None, None) => return Ordering::Equal,
            (None, _) => return Ordering::Less,
            (_, None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let take = |it: &mut std::iter::Peekable<std::str::Chars>| {
                    let mut s = String::new();
                    while let Some(c) = it.peek().copied().filter(char::is_ascii_digit) {
                        s.push(c);
                        it.next();
                    }
                    s
                };
                let (na, nb) = (take(&mut a), take(&mut b));
                let (ta, tb) = (na.trim_start_matches('0'), nb.trim_start_matches('0'));
                let ord = ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb));
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            (Some(x), Some(y)) => {
                let ord = x.to_lowercase().cmp(y.to_lowercase());
                if ord != Ordering::Equal {
                    return ord;
                }
                a.next();
                b.next();
            }
        }
    }
}

impl Library {
    pub fn new(dirs: &[PathBuf], prober: Arc<Prober>) -> Result<Self> {
        let mut roots = Vec::new();
        for dir in dirs {
            let path = dir
                .canonicalize()
                .with_context(|| format!("media folder {}", dir.display()))?;
            anyhow::ensure!(path.is_dir(), "{} is not a folder", path.display());
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string());
            roots.push(Root { name, path });
        }
        Ok(Library { roots, prober })
    }

    /// Whether files can be converted with ffmpeg at all.
    pub fn transcoding(&self) -> bool {
        self.prober.enabled()
    }

    pub fn roots(&self) -> &[Root] {
        &self.roots
    }

    /// Absolute, canonical path for an ID, guaranteed to be inside its root.
    fn resolve(&self, id: &str) -> Option<(usize, PathBuf, PathBuf)> {
        let (root, rel) = decode_id(id)?;
        let base = &self.roots.get(root)?.path;
        let abs = base.join(&rel).canonicalize().ok()?;
        abs.starts_with(base).then_some((root, rel, abs))
    }

    /// Path of a playable video file.
    pub fn file_path(&self, id: &str) -> Option<PathBuf> {
        let (_, _, abs) = self.resolve(id)?;
        (abs.is_file() && ext_of(&abs).as_deref().and_then(video_mime).is_some()).then_some(abs)
    }

    /// ID of a playable video file given by its path on disk, if it lies
    /// inside one of the roots.
    pub fn id_for_path(&self, p: &Path) -> Option<String> {
        let abs = p.canonicalize().ok()?;
        let (root, rel) = self
            .roots
            .iter()
            .enumerate()
            .find_map(|(i, r)| abs.strip_prefix(&r.path).ok().map(|rel| (i, rel)))?;
        let id = encode_id(root, rel);
        self.file_path(&id).is_some().then_some(id)
    }

    /// Path of a video file plus its transcode plan (None = serve directly).
    /// With `track`, the plan is always to stream that audio track.
    pub fn media(
        &self,
        id: &str,
        track: Option<usize>,
    ) -> Option<(PathBuf, Option<TranscodeInfo>)> {
        let path = self.file_path(id)?;
        let probe = self.prober.probe(&path);
        let info = match track {
            Some(index) => Some(probe?.stream_info(index)?),
            None => probe.and_then(|p| p.transcode_info()),
        };
        Some((path, info))
    }

    /// The entry of a video, to be played with the given audio track (None =
    /// picked automatically).
    pub fn video_with_track(&self, id: &str, track: Option<usize>) -> Option<Entry> {
        let path = self.file_path(id)?;
        let mut entry = self.metadata(id)?;
        if let (Some(index), Kind::Video { transcode, .. }) = (track, &mut entry.kind) {
            let probe = self.prober.probe(&path)?;
            probe.stream_info(index)?;
            *transcode = probe.transcode_info_for(index);
        }
        Some(entry)
    }

    /// The audio tracks to offer for a video.
    pub fn tracks(&self, id: &str) -> Option<Tracks> {
        let path = self.file_path(id)?;
        let title = path.file_stem()?.to_string_lossy().into_owned();
        let probe = self.prober.probe(&path);
        let selectable = probe.as_ref().filter(|p| p.can_choose_audio());
        Some(Tracks {
            title,
            duration: probe.as_ref().and_then(|p| p.duration),
            tracks: selectable.map(|p| p.audio.clone()).unwrap_or_default(),
            default: selectable.and_then(|p| p.chosen),
        })
    }

    /// Lists a folder without probing its files, so it is fast even for large
    /// folders. A single media folder is the top level itself.
    pub fn listing(&self, id: &str) -> Option<Listing> {
        let single = self.roots.len() == 1;
        let mut path = vec![Crumb {
            id: ROOT_ID.into(),
            title: if single {
                self.roots[0].name.clone()
            } else {
                "Movies".into()
            },
        }];
        if id == ROOT_ID && !single {
            let items = self.roots.iter().enumerate().map(|(i, r)| Item {
                id: encode_id(i, Path::new("")),
                title: r.name.clone(),
                folder: true,
            });
            return Some(Listing {
                path,
                items: items.collect(),
            });
        }
        let (root, rel, abs) = if id == ROOT_ID {
            (0, PathBuf::new(), self.roots[0].path.clone())
        } else {
            self.resolve(id)?
        };
        if !abs.is_dir() {
            return None;
        }
        if !single {
            path.push(Crumb {
                id: encode_id(root, Path::new("")),
                title: self.roots[root].name.clone(),
            });
        }
        let mut above = PathBuf::new();
        for part in rel.components() {
            above.push(part);
            path.push(Crumb {
                id: encode_id(root, &above),
                title: part.as_os_str().to_string_lossy().into_owned(),
            });
        }
        let items = self.list(&abs).into_iter().map(|(folder, name)| {
            let shown = if folder {
                name.to_string_lossy()
            } else {
                Path::new(&name)
                    .file_stem()
                    .unwrap_or_default()
                    .to_string_lossy()
            };
            Item {
                id: encode_id(root, &rel.join(&name)),
                title: shown.into_owned(),
                folder,
            }
        });
        Some(Listing {
            path,
            items: items.collect(),
        })
    }

    fn parent_id(root: usize, rel: &Path) -> String {
        match rel.parent() {
            _ if rel.as_os_str().is_empty() => ROOT_ID.to_string(),
            Some(p) => encode_id(root, p),
            None => encode_id(root, Path::new("")),
        }
    }

    /// Builds an entry for something on disk, or None if it's not a folder or video.
    fn entry(&self, root: usize, rel: &Path, abs: &Path) -> Option<Entry> {
        let meta = std::fs::metadata(abs).ok()?;
        let id = encode_id(root, rel);
        let parent_id = Self::parent_id(root, rel);
        if meta.is_dir() {
            let title = if rel.as_os_str().is_empty() {
                self.roots[root].name.clone()
            } else {
                abs.file_name()?.to_string_lossy().into_owned()
            };
            let child_count = self.list(abs).len();
            return Some(Entry {
                id,
                parent_id,
                title,
                kind: Kind::Container { child_count },
            });
        }
        let ext = ext_of(abs)?;
        let mime = video_mime(&ext)?;
        let title = abs.file_stem()?.to_string_lossy().into_owned();
        let probe = self.prober.probe(abs);
        Some(Entry {
            id,
            parent_id,
            title,
            kind: Kind::Video {
                size: meta.len(),
                mime,
                ext,
                duration: probe.as_ref().and_then(|p| p.duration),
                transcode: probe.as_ref().and_then(|p| p.transcode_info()),
            },
        })
    }

    /// Visible folders and video files in a folder: folders first, natural order.
    fn list(&self, dir: &Path) -> Vec<(bool, std::ffi::OsString)> {
        let Ok(read) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut items: Vec<(bool, std::ffi::OsString)> = read
            .filter_map(|e| e.ok())
            .filter(|e| !is_hidden(&e.file_name()))
            .filter_map(|e| {
                let path = e.path();
                let is_dir = std::fs::metadata(&path).ok()?.is_dir();
                if is_dir || ext_of(&path).as_deref().and_then(video_mime).is_some() {
                    Some((is_dir, e.file_name()))
                } else {
                    None
                }
            })
            .collect();
        items.sort_by(|(da, na), (db, nb)| {
            db.cmp(da)
                .then_with(|| natural_cmp(&na.to_string_lossy(), &nb.to_string_lossy()))
        });
        items
    }

    pub fn metadata(&self, id: &str) -> Option<Entry> {
        if id == ROOT_ID {
            return Some(Entry {
                id: ROOT_ID.into(),
                parent_id: "-1".into(),
                title: "Root".into(),
                kind: Kind::Container {
                    child_count: self.roots.len(),
                },
            });
        }
        let (root, rel, abs) = self.resolve(id)?;
        self.entry(root, &rel, &abs)
    }

    pub fn children(&self, id: &str) -> Option<Vec<Entry>> {
        if id == ROOT_ID {
            return Some(
                (0..self.roots.len())
                    .filter_map(|i| self.entry(i, Path::new(""), &self.roots[i].path))
                    .collect(),
            );
        }
        let (root, rel, abs) = self.resolve(id)?;
        if !abs.is_dir() {
            return None;
        }
        let items = self.list(&abs);
        let files: Vec<PathBuf> = items
            .iter()
            .filter(|(is_dir, _)| !is_dir)
            .map(|(_, name)| abs.join(name))
            .collect();
        self.prober.probe_many(&files);
        Some(
            items
                .into_iter()
                .filter_map(|(_, name)| self.entry(root, &rel.join(&name), &abs.join(&name)))
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn id_roundtrip() {
        let id = encode_id(3, Path::new("Films/Ünïcode & co/x.mkv"));
        let (r, p) = decode_id(&id).unwrap();
        assert_eq!(r, 3);
        assert_eq!(p, Path::new("Films/Ünïcode & co/x.mkv"));
        assert_eq!(
            decode_id(&encode_id(0, Path::new(""))).unwrap().1,
            PathBuf::new()
        );
    }

    #[test]
    fn rejects_traversal() {
        assert!(decode_id(&URL_SAFE_NO_PAD.encode("0/../etc/passwd")).is_none());
        assert!(decode_id(&URL_SAFE_NO_PAD.encode("0//etc/passwd")).is_none());
        assert!(decode_id(&URL_SAFE_NO_PAD.encode("0/a/../../b")).is_none());
        assert!(decode_id("not base64!").is_none());
    }

    #[test]
    fn natural_order() {
        let mut v = vec!["Movie 10", "movie 2", "Movie 1", "Alpha"];
        v.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(v, ["Alpha", "Movie 1", "movie 2", "Movie 10"]);
    }

    #[test]
    fn listings() {
        let dir = std::env::temp_dir().join(format!("stream-listing-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("Sub/Déjà & <vu>")).unwrap();
        std::fs::write(dir.join("b.part1.mkv"), b"1").unwrap();
        std::fs::write(dir.join("Sub/c.mkv"), b"1").unwrap();
        let prober = || Arc::new(Prober::new(false, Vec::new()));
        let names = |l: &Listing| -> (Vec<String>, Vec<String>) {
            (
                l.path.iter().map(|c| c.title.clone()).collect(),
                l.items.iter().map(|i| i.title.clone()).collect(),
            )
        };

        let one = Library::new(std::slice::from_ref(&dir), prober()).unwrap();
        let root = one.roots()[0].name.clone();
        let top = one.listing(ROOT_ID).unwrap();
        assert_eq!(
            names(&top),
            (vec![root.clone()], vec!["Sub".into(), "b.part1".into()])
        );
        assert!(top.items[0].folder && !top.items[1].folder);
        assert!(one.listing(&top.items[1].id).is_none());
        let sub = one.listing(&top.items[0].id).unwrap();
        assert_eq!(
            names(&sub),
            (
                vec![root.clone(), "Sub".into()],
                vec!["Déjà & <vu>".into(), "c".into()]
            )
        );
        assert_eq!(sub.path[1].id, top.items[0].id);

        let two = Library::new(&[dir.clone(), dir.join("Sub")], prober()).unwrap();
        let top = two.listing(ROOT_ID).unwrap();
        assert_eq!(names(&top).1, [root.clone(), "Sub".into()]);
        let second = two.listing(&top.items[1].id).unwrap();
        assert_eq!(names(&second).0, ["Movies", "Sub"]);
        assert_eq!(second.items.len(), 2);

        // Without ffprobe there is nothing to choose from, but it still plays.
        let id = &sub.items[1].id;
        assert!(one.tracks(id).unwrap().tracks.is_empty());
        assert!(one.video_with_track(id, None).is_some());
        assert!(one.video_with_track(id, Some(1)).is_none());
        assert!(one.media(id, Some(1)).is_none());
        assert!(one.video_with_track(&top.items[0].id, None).is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn browse_tempdir() {
        let dir = std::env::temp_dir().join(format!("stream-test-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("Sub")).unwrap();
        std::fs::write(dir.join("b.mkv"), b"1234").unwrap();
        std::fs::write(dir.join("a.txt"), b"x").unwrap();
        std::fs::write(dir.join("._b.mkv"), b"x").unwrap();
        let lib = Library::new(
            std::slice::from_ref(&dir),
            Arc::new(Prober::new(false, Vec::new())),
        )
        .unwrap();
        let top = lib.children(ROOT_ID).unwrap();
        assert_eq!(top.len(), 1);
        let kids = lib.children(&top[0].id).unwrap();
        let titles: Vec<_> = kids.iter().map(|e| e.title.as_str()).collect();
        assert_eq!(titles, ["Sub", "b"]);
        assert_eq!(kids[0].parent_id, top[0].id);
        assert!(lib.file_path(&kids[1].id).is_some());
        assert!(lib.file_path(&kids[0].id).is_none());
        let txt = encode_id(0, Path::new("a.txt"));
        assert!(lib.file_path(&txt).is_none());
        assert_eq!(
            lib.id_for_path(&dir.join("b.mkv")).as_deref(),
            Some(kids[1].id.as_str())
        );
        assert_eq!(
            lib.id_for_path(&dir.join("Sub/../b.mkv")).as_deref(),
            Some(kids[1].id.as_str())
        );
        assert!(lib.id_for_path(&dir.join("a.txt")).is_none());
        assert!(lib.id_for_path(&dir.join("Sub")).is_none());
        assert!(lib.id_for_path(&std::env::temp_dir()).is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
