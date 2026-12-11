//! Files that notes show: pictures are fetched and kept here once loaded;
//! videos and other files are opened in the browser or the system's player.

use std::collections::HashMap;
use std::io::Cursor;
use std::sync::Arc;

use clown_core::{BLOB_PREFIX, BlobTicket, blob_id_of};
use gpui_kit::*;

use crate::net::Api;

/// What a note shows for a file it refers to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MediaKind {
    Image,
    Video,
    Audio,
    File,
}

/// What a file is, from the name at the end of its address.
pub fn kind_of(url: &str) -> MediaKind {
    let name = url.split(['?', '#']).next().unwrap_or(url);
    let mime = crate::net::mime_of(name.rsplit('/').next().unwrap_or(name));
    if mime.starts_with("image/") {
        MediaKind::Image
    } else if mime.starts_with("video/") {
        MediaKind::Video
    } else if mime.starts_with("audio/") {
        MediaKind::Audio
    } else {
        MediaKind::File
    }
}

/// The file name at the end of an address, for showing.
pub fn file_name(url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    crate::page::percent_decode(path.rsplit('/').next().unwrap_or(path))
}

#[derive(Clone)]
pub enum Loaded {
    Loading,
    Ready { image: Arc<Image>, width: f32, height: f32 },
    Failed,
}

#[derive(Default)]
struct Media {
    api: Option<Api>,
    /// The public link pages are read through, when there is no account.
    share: Option<String>,
    images: HashMap<String, Loaded>,
}

impl Global for Media {}

/// Sets who fetches files: a signed-in session, or a public link.
pub fn set_source(api: Api, share: Option<String>, cx: &mut App) {
    let media = cx.default_global::<Media>();
    let source = |api: &Api| (api.base().to_owned(), api.token().map(str::to_owned), api.is_local());
    if media.share != share || media.api.as_ref().map(source) != Some(source(&api)) {
        media.images.clear();
    }
    media.api = Some(api);
    media.share = share;
}

/// Forgets the account being left, so that its local notes can close.
pub fn clear_source(cx: &mut App) {
    let media = cx.default_global::<Media>();
    media.images.clear();
    media.api = None;
    media.share = None;
}

/// The server path that fetches `url` for whoever is reading.
fn fetch_path(url: &str, share: Option<&str>) -> String {
    match (share, url.find(BLOB_PREFIX)) {
        (Some(token), Some(at)) => format!("/api/public/{token}/blobs/{}", &url[at + BLOB_PREFIX.len()..]),
        (None, Some(at)) => url[at..].to_owned(),
        _ => url.to_owned(),
    }
}

/// A picture, as far as it has loaded. Starts loading it the first time.
pub fn image(url: &str, cx: &mut App) -> Loaded {
    let media = cx.default_global::<Media>();
    if let Some(state) = media.images.get(url) {
        return state.clone();
    }
    let Some(api) = media.api.clone() else { return Loaded::Failed };
    if !url.starts_with('/') && blob_id_of(url).is_none() {
        // Pictures from elsewhere on the web are not fetched.
        return Loaded::Failed;
    }
    let path = fetch_path(url, media.share.as_deref());
    media.images.insert(url.to_owned(), Loaded::Loading);
    let key = url.to_owned();
    cx.spawn(async move |cx| {
        let outcome = api.get_bytes(&path).await;
        let state = match outcome {
            Ok(bytes) => decode(bytes),
            Err(error) => {
                log::warn!("could not load {path}: {error}");
                Loaded::Failed
            }
        };
        let _ = cx.update(|cx| {
            cx.default_global::<Media>().images.insert(key, state);
            cx.refresh_windows();
        });
    })
    .detach();
    Loaded::Loading
}

/// Tries pictures that failed to load again: a file from another device
/// has arrived (local notes synced through Google Drive).
pub fn retry_failed(cx: &mut App) {
    let Some(media) = cx.try_global::<Media>() else { return };
    if !media.images.values().any(|state| matches!(state, Loaded::Failed)) {
        return;
    }
    cx.default_global::<Media>().images.retain(|_, state| !matches!(state, Loaded::Failed));
    cx.refresh_windows();
}

/// What has loaded so far, without starting anything (for views that can
/// only read).
pub fn peek(url: &str, cx: &App) -> Option<Loaded> {
    cx.try_global::<Media>()?.images.get(url).cloned()
}

fn decode(bytes: Vec<u8>) -> Loaded {
    let Ok(reader) = image::ImageReader::new(Cursor::new(&bytes)).with_guessed_format() else { return Loaded::Failed };
    let svg = bytes.starts_with(b"<svg") || bytes.starts_with(b"<?xml");
    let format = match reader.format() {
        Some(image::ImageFormat::Png) => ImageFormat::Png,
        Some(image::ImageFormat::Jpeg) => ImageFormat::Jpeg,
        Some(image::ImageFormat::WebP) => ImageFormat::Webp,
        Some(image::ImageFormat::Gif) => ImageFormat::Gif,
        Some(image::ImageFormat::Bmp) => ImageFormat::Bmp,
        Some(image::ImageFormat::Tiff) => ImageFormat::Tiff,
        Some(image::ImageFormat::Ico) => ImageFormat::Ico,
        _ if svg => ImageFormat::Svg,
        _ => return Loaded::Failed,
    };
    let (width, height) = if svg { (600, 400) } else { reader.into_dimensions().unwrap_or((0, 0)) };
    if width == 0 || height == 0 {
        return Loaded::Failed;
    }
    Loaded::Ready { image: Arc::new(Image::from_bytes(format, bytes)), width: width as f32, height: height as f32 }
}

/// Opens a file in the browser (or the system's player): a video to watch,
/// a document to read or download.
pub fn open(url: &str, cx: &mut App) {
    let Some(media) = cx.try_global::<Media>() else { return };
    let Some(api) = media.api.clone() else { return };
    let base = api.base().to_owned();
    if let Some(token) = &media.share {
        cx.open_url(&format!("{base}{}", fetch_path(url, Some(token))));
        return;
    }
    let Some(id) = blob_id_of(url).map(str::to_owned) else {
        cx.open_url(url);
        return;
    };
    // A browser tab or player cannot send the session's token, so the
    // server hands out a short-lived address instead.
    cx.spawn(async move |cx| {
        let ticket = api.post::<BlobTicket>(&format!("/api/blob-tickets/{id}"), &()).await;
        let _ = cx.update(|cx| match ticket {
            // A local workspace answers with a `file://` address of its own.
            Ok(ticket) if ticket.path.contains("://") => cx.open_url(&ticket.path),
            Ok(ticket) => cx.open_url(&format!("{base}{}", ticket.path)),
            Err(error) => log::warn!("could not open the file: {error}"),
        });
    })
    .detach();
}

/// Shows a size in bytes the way people read it.
pub fn format_size(bytes: i64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut size = bytes as f64 / 1024.;
    let mut unit = 0;
    while size >= 1024. && unit + 1 < UNITS.len() {
        size /= 1024.;
        unit += 1;
    }
    if size >= 100. { format!("{size:.0} {}", UNITS[unit]) } else { format!("{size:.1} {}", UNITS[unit]) }
}

/// What a paste brings: a picture, files to attach, or text.
#[derive(Debug, PartialEq)]
pub enum Pasted {
    Image(Arc<Image>),
    /// Files on this computer: a file copied in a file manager, or an
    /// image viewer's copy (which offers the picture's path as text).
    Files(Vec<std::path::PathBuf>),
    Text(String),
    Nothing,
}

/// Sorts out what is on the clipboard. Linux clipboards hand over text
/// when there is any, so a path or `file://` address to an existing file
/// stands for the file itself.
pub fn pasted(item: &ClipboardItem) -> Pasted {
    let mut paths = Vec::new();
    for entry in item.entries() {
        match entry {
            ClipboardEntry::Image(image) => return Pasted::Image(Arc::new(image.clone())),
            ClipboardEntry::ExternalPaths(external) => paths.extend(external.paths().iter().cloned()),
            _ => {}
        }
    }
    if !paths.is_empty() && cfg!(not(target_family = "wasm")) {
        return Pasted::Files(paths);
    }
    match item.text() {
        Some(text) => match local_files(&text) {
            Some(files) => Pasted::Files(files),
            None => Pasted::Text(text),
        },
        None => Pasted::Nothing,
    }
}

/// The files `text` names, when it is nothing but paths or `file://`
/// addresses of files that exist (one per line).
fn local_files(text: &str) -> Option<Vec<std::path::PathBuf>> {
    if cfg!(target_family = "wasm") {
        return None;
    }
    let lines: Vec<&str> = text.lines().map(str::trim).filter(|line| !line.is_empty() && !line.starts_with('#')).collect();
    if lines.is_empty() {
        return None;
    }
    lines
        .iter()
        .map(|line| {
            let path = match line.strip_prefix("file://") {
                // file://host/path: only this computer's files.
                Some(rest) => {
                    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
                    rest.starts_with('/').then(|| crate::page::percent_decode(rest))?
                }
                None if line.starts_with('/') => (*line).to_owned(),
                None => return None,
            };
            let path = std::path::PathBuf::from(path);
            path.is_file().then_some(path)
        })
        .collect()
}

/// A picture file as an image to place on a whiteboard, by its extension.
#[cfg(not(target_family = "wasm"))]
pub fn image_file(path: &std::path::Path) -> Option<Image> {
    let format = match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "png" => ImageFormat::Png,
        "jpg" | "jpeg" => ImageFormat::Jpeg,
        "webp" => ImageFormat::Webp,
        "gif" => ImageFormat::Gif,
        "svg" => ImageFormat::Svg,
        "bmp" => ImageFormat::Bmp,
        _ => return None,
    };
    Some(Image::from_bytes(format, std::fs::read(path).ok()?))
}

#[cfg(test)]
mod tests {
    // Not `super::*`: GPUI's own `test` attribute would come with it.
    use super::{MediaKind, Pasted, fetch_path, file_name, format_size, kind_of, pasted};
    use gpui_kit::{ClipboardEntry, ClipboardItem, Image, ImageFormat};

    #[test]
    fn files_are_told_apart_by_name() {
        assert_eq!(kind_of("/api/blobs/abc/photo.JPG"), MediaKind::Image);
        assert_eq!(kind_of("/api/blobs/abc/clip.mp4"), MediaKind::Video);
        assert_eq!(kind_of("/api/blobs/abc/report.pdf"), MediaKind::File);
        assert_eq!(file_name("/api/blobs/abc/my-file.pdf?x=1"), "my-file.pdf");
        assert_eq!(fetch_path("/api/blobs/abc/a.png", Some("cnl_1")), "/api/public/cnl_1/blobs/abc/a.png");
        assert_eq!(fetch_path("http://h:1/api/blobs/abc/a.png", None), "/api/blobs/abc/a.png");
        assert_eq!(format_size(1536), "1.5 KB");
        assert_eq!(format_size(5 * 1024 * 1024), "5.0 MB");
    }

    #[test]
    fn a_paste_of_a_files_path_brings_the_file() {
        let dir = std::env::temp_dir().join(format!("clown-paste-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("my picture.png");
        std::fs::write(&file, b"png").unwrap();
        let path = file.to_string_lossy().into_owned();
        let uri = format!("file://{}", path.replace(' ', "%20"));

        // An image viewer's copy: its path, or a file:// address.
        assert_eq!(pasted(&ClipboardItem::new_string(path.clone())), Pasted::Files(vec![file.clone()]));
        assert_eq!(pasted(&ClipboardItem::new_string(format!("{uri}\r\n"))), Pasted::Files(vec![file.clone()]));
        // Text that only looks like one stays text.
        let gone = dir.join("gone.png").to_string_lossy().into_owned();
        assert_eq!(pasted(&ClipboardItem::new_string(gone.clone())), Pasted::Text(gone));
        assert_eq!(pasted(&ClipboardItem::new_string(format!("see {path}"))), Pasted::Text(format!("see {path}")));
        assert_eq!(pasted(&ClipboardItem::new_string("file://server/x.png".into())), Pasted::Text("file://server/x.png".into()));
        // A picture alone (Discord's "Copy image").
        let image = Image::from_bytes(ImageFormat::Png, b"png".to_vec());
        let item = ClipboardItem { entries: vec![ClipboardEntry::Image(image.clone())] };
        assert_eq!(pasted(&item), Pasted::Image(std::sync::Arc::new(image)));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
