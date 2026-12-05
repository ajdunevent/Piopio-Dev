//! Sharing files in a conversation: what's about to be sent, the dialog
//! that asks first (showing a picture, playing a recording), and sending.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};

use adw::prelude::*;
use adw::{gdk, glib, gtk};
use piopio_dbus::{ConversationProxy, DaemonProxy};
use zbus::zvariant::Value;

use crate::client::{self, run};

/// Runs slow file work (reading, decoding) on a worker thread, not the
/// window's or the D-Bus one.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    gtk::gio::spawn_blocking(f).await.ok()
}
use crate::window::Window;

/// Pictures over this size offer to be shrunk before sending.
const COMPRESS_OVER: u64 = 1_000_000;
/// The longest side of the picture shown in the dialog.
const PREVIEW_SIDE: u32 = 720;

/// A file about to be sent.
#[derive(Clone, Debug)]
pub struct Outgoing {
    pub path: PathBuf,
    /// What it's called in the conversation.
    pub name: String,
    /// Made for sending (pasted, just taken or recorded), so ours to
    /// remove once sent or not wanted.
    pub temporary: bool,
    /// What it is, for asking about something just made ("Photo").
    pub what: Option<&'static str>,
}

impl Outgoing {
    /// A file the user chose: sent under its own name, and left alone.
    pub fn chosen(path: PathBuf) -> Self {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".into());
        Self {
            path,
            name,
            temporary: false,
            what: None,
        }
    }

    fn kind(&self) -> Kind {
        let ext = Path::new(&self.name)
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        match ext.as_str() {
            "jpg" | "jpeg" | "png" | "webp" => Kind::Photo,
            "gif" | "apng" => Kind::Picture,
            "mp4" | "m4v" | "webm" | "mov" | "mkv" => Kind::Video,
            "ogg" | "oga" | "opus" | "mp3" | "m4a" | "aac" | "wav" | "flac" => Kind::Audio,
            _ => Kind::Other,
        }
    }

    /// Its kind, looking inside a picture to see whether it moves (reads
    /// the file: not on the window's thread).
    fn sniffed_kind(&self) -> Kind {
        match self.kind() {
            Kind::Photo | Kind::Picture if crate::animation::is_animated(&self.path) => {
                Kind::Moving
            }
            kind => kind,
        }
    }

    fn size(&self) -> u64 {
        std::fs::metadata(&self.path).map_or(0, |m| m.len())
    }

    fn discard(&self) {
        if self.temporary {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// A still picture that shrinking helps.
    Photo,
    /// A picture that may move, by its name ([`Kind::Moving`] if it does,
    /// once looked at); never shrunk.
    Picture,
    /// A picture that moves: shown moving, never shrunk.
    Moving,
    Video,
    Audio,
    Other,
}

/// A new file in the temporary folder, named for when it was made, as
/// `<what>-YYYYMMDD-HHMMSS.<ext>` (lowercase). The folder is the sandbox's
/// own.
pub fn new_temporary(what: &'static str, ext: &str) -> Outgoing {
    let stamp = glib::DateTime::now_local()
        .ok()
        .and_then(|d| d.format("%Y%m%d-%H%M%S").ok())
        .map(|s| s.to_string())
        .unwrap_or_default();
    let name = format!("{}-{stamp}.{ext}", what.to_lowercase());
    let dir = glib::tmp_dir().join(format!("piopio-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    Outgoing {
        path: dir.join(format!("{}-{name}", glib::monotonic_time())),
        name,
        temporary: true,
        what: Some(what),
    }
}

/// Asks before sending, showing what's sent: a picture, a player for a
/// recording, or the names. A large photo can be shrunk first; that
/// choice is remembered.
pub fn offer(window: &Rc<Window>, proxy: ConversationProxy<'static>, files: Vec<Outgoing>) {
    if files.is_empty() {
        return;
    }
    let weak = Rc::downgrade(window);
    glib::spawn_future_local(async move {
        let bus = proxy.inner().connection().clone();
        let compress = run(async move { DaemonProxy::new(&bus).await?.compress_images().await })
            .await
            .unwrap_or(true);
        let sizes: Vec<(Kind, u64)> = {
            let files = files.clone();
            blocking(move || files.iter().map(|f| (f.sniffed_kind(), f.size())).collect())
                .await
                .unwrap_or_default()
        };
        let Some(window) = weak.upgrade() else {
            files.iter().for_each(Outgoing::discard);
            return;
        };
        ask(&window, proxy, files, &sizes, compress);
    });
}

fn ask(
    window: &Rc<Window>,
    proxy: ConversationProxy<'static>,
    files: Vec<Outgoing>,
    sizes: &[(Kind, u64)],
    compress: bool,
) {
    let (heading, body) = match files.as_slice() {
        [one] => match one.what {
            Some(what) => (format!("Send {what}?"), None),
            None => (format!("Send “{}”?", one.name), None),
        },
        many => (
            format!("Send {} Files?", many.len()),
            Some(
                many.iter()
                    .map(|f| f.name.as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
        ),
    };
    let ask = adw::AlertDialog::new(Some(&heading), body.as_deref());
    let extra = gtk::Box::new(gtk::Orientation::Vertical, 12);
    let mut shown = false;
    if let ([one], [(kind, _)]) = (files.as_slice(), sizes) {
        shown = *kind != Kind::Other;
        match kind {
            Kind::Moving => extra.append(&crate::animation::looping(&one.path)),
            Kind::Photo | Kind::Picture => extra.append(&picture_preview(&one.path)),
            Kind::Video => {
                let video = gtk::Video::for_filename(Some(&one.path));
                video.set_autoplay(false);
                video.set_size_request(-1, 220);
                extra.append(&video);
            }
            Kind::Audio => {
                let media = gtk::MediaFile::for_filename(&one.path);
                let controls = gtk::MediaControls::new(Some(&media));
                extra.append(&controls);
            }
            Kind::Other => {}
        }
    }
    let shrinkable = sizes
        .iter()
        .any(|&(kind, size)| kind == Kind::Photo && size > COMPRESS_OVER);
    let check = gtk::CheckButton::builder()
        .label("_Compress before sending")
        .use_underline(true)
        .active(compress)
        .halign(gtk::Align::Center)
        .visible(shrinkable)
        .build();
    extra.append(&check);
    if shown || shrinkable {
        ask.set_extra_child(Some(&extra));
    }
    ask.add_responses(&[("cancel", "_Cancel"), ("send", "_Send")]);
    ask.set_response_appearance("send", adw::ResponseAppearance::Suggested);
    ask.set_default_response(Some("send"));
    ask.set_close_response("cancel");
    let weak = Rc::downgrade(window);
    ask.connect_response(None, move |ask, response| {
        // Stops a recording that's playing.
        if let Some(extra) = ask.extra_child() {
            stop_media(&extra);
        }
        if response != "send" {
            files.iter().for_each(Outgoing::discard);
            return;
        }
        let compress = shrinkable && check.is_active();
        if shrinkable {
            remember(&proxy, check.is_active());
        }
        for file in &files {
            send(proxy.clone(), weak.clone(), file.clone(), compress);
        }
    });
    ask.present(Some(&window.window));
}

fn stop_media(widget: &gtk::Widget) {
    if let Some(video) = widget.downcast_ref::<gtk::Video>()
        && let Some(stream) = video.media_stream()
    {
        stream.pause();
    }
    if let Some(controls) = widget.downcast_ref::<gtk::MediaControls>()
        && let Some(stream) = controls.media_stream()
    {
        stream.pause();
    }
    let mut child = widget.first_child();
    while let Some(c) = child {
        stop_media(&c);
        child = c.next_sibling();
    }
}

fn remember(proxy: &ConversationProxy<'static>, on: bool) {
    let bus = proxy.inner().connection().clone();
    glib::spawn_future_local(async move {
        let _ =
            run(async move { DaemonProxy::new(&bus).await?.set_compress_images(on).await }).await;
    });
}

/// The picture, decoded away from the window's thread (a phone's photo
/// takes a while) and shown once it's ready.
fn picture_preview(path: &Path) -> gtk::Picture {
    let picture = gtk::Picture::builder()
        .can_shrink(true)
        .content_fit(gtk::ContentFit::Contain)
        .height_request(220)
        .css_classes(["attachment-picture"])
        .build();
    let path = path.to_owned();
    let weak = picture.downgrade();
    glib::spawn_future_local(async move {
        let decoded = blocking(move || decode_preview(&path)).await.flatten();
        if let (Some((w, h, rgba)), Some(picture)) = (decoded, weak.upgrade()) {
            let texture = gdk::MemoryTexture::new(
                w as i32,
                h as i32,
                gdk::MemoryFormat::R8g8b8a8,
                &glib::Bytes::from_owned(rgba),
                w as usize * 4,
            );
            picture.set_paintable(Some(&texture));
        }
    });
    picture
}

/// The picture, the right way up and small, as RGBA.
fn decode_preview(path: &Path) -> Option<(u32, u32, Vec<u8>)> {
    use image::ImageDecoder;
    let mut decoder = image::ImageReader::open(path)
        .ok()?
        .with_guessed_format()
        .ok()?
        .into_decoder()
        .ok()?;
    let orientation = decoder.orientation().ok()?;
    let mut image = image::DynamicImage::from_decoder(decoder).ok()?;
    image.apply_orientation(orientation);
    let small = image.thumbnail(PREVIEW_SIDE, PREVIEW_SIDE).to_rgba8();
    Some((small.width(), small.height(), small.into_raw()))
}

/// Sends a file; temporary ones are removed once the daemon has them
/// open.
pub fn send(proxy: ConversationProxy<'static>, weak: Weak<Window>, file: Outgoing, compress: bool) {
    glib::spawn_future_local(async move {
        let opened = blocking(move || {
            let f = std::fs::File::open(&file.path);
            file.discard();
            (f, file.name)
        })
        .await;
        let Some((f, name)) = opened else { return };
        let sent = run(async move {
            let f = f.map_err(|e| zbus::Error::Failure(format!("can't read the file: {e}")))?;
            let mut options = HashMap::new();
            if compress {
                options.insert("compress", Value::from(true));
            }
            proxy
                .send_file(zbus::zvariant::Fd::from(&f), &name, options)
                .await
        })
        .await;
        if let (Err(e), Some(w)) = (sent, weak.upgrade()) {
            w.toast(&format!("Not sent: {}", client::explain(&e)));
        }
    });
}

/// A pasted or dropped picture, kept as PNG to offer like any file.
pub fn offer_texture(
    window: &Rc<Window>,
    proxy: ConversationProxy<'static>,
    texture: gdk::Texture,
) {
    offer_bytes(window, proxy, texture.save_to_png_bytes().to_vec(), "png");
}

/// A pasted picture as it came (`ext` names its format), offered like any
/// file.
pub fn offer_bytes(
    window: &Rc<Window>,
    proxy: ConversationProxy<'static>,
    data: Vec<u8>,
    ext: &str,
) {
    let file = new_temporary("Image", ext);
    let weak = Rc::downgrade(window);
    glib::spawn_future_local(async move {
        let written = {
            let path = file.path.clone();
            blocking(move || std::fs::write(&path, &data))
                .await
                .unwrap_or_else(|| Err(std::io::Error::other("stopped")))
        };
        let Some(window) = weak.upgrade() else {
            file.discard();
            return;
        };
        match written {
            Ok(()) => offer(&window, proxy, vec![file]),
            Err(e) => window.toast(&format!("Can't keep the image: {e}")),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_by_name() {
        let f = |n: &str| Outgoing::chosen(PathBuf::from(n)).kind();
        assert!(f("a.JPG") == Kind::Photo);
        assert!(f("a.gif") == Kind::Picture);
        assert!(f("clip.webm") == Kind::Video);
        assert!(f("voice.oga") == Kind::Audio);
        assert!(f("notes.pdf") == Kind::Other);
    }
}
