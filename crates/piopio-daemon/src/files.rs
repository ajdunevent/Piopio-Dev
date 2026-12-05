//! Sharing files: uploads through the server's HTTP upload service
//! (XEP-0363), links with out-of-band data (XEP-0066), and `aesgcm://`
//! links for files shared in encrypted conversations (XEP-0454), as
//! Conversations, Dino, Gajim, Monal and Converse.js do.
//!
//! Received files are downloaded into the data directory (automatically
//! up to the size chosen in the preferences, larger ones when asked), and
//! pictures and videos get a thumbnail here so the UI never decodes a
//! full-size image.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::aes::Aes256;
use aes_gcm::{AesGcm, Nonce};
use futures_util::StreamExt;
use tokio::sync::Mutex;
use tokio_xmpp::jid::Jid;
use tokio_xmpp::minidom::Element;
use tokio_xmpp::parsers::http_upload::{SlotRequest, SlotResult};
use tokio_xmpp::parsers::iq::Iq;
use tokio_xmpp::parsers::message::Message;
use tokio_xmpp::parsers::ns;
use zbus::zvariant::{OwnedValue, Str, Value};

use crate::messages::emit_changed;
use crate::session::{Session, Shared};
use crate::store::{AttachmentRow, MessageRow};

const UPLOAD: &str = "urn:xmpp:http:upload:0";
pub const OOB: &str = "jabber:x:oob";
/// Received files up to this size are fetched without asking; None for
/// none.
fn auto_download_limit() -> Option<u64> {
    let mb =
        crate::settings::get().map_or(crate::settings::AUTO_DOWNLOAD_MB, |s| s.auto_download_mb());
    (mb > 0).then(|| (mb as u64 * 1_000_000).min(MAX_FILE))
}
/// The largest file we fetch or send at all.
pub const MAX_FILE: u64 = 512 * 1024 * 1024;
const THUMBNAIL_SIZE: u32 = 480;

pub mod state {
    /// Known only by its link.
    pub const REMOTE: &str = "remote";
    pub const DOWNLOADING: &str = "downloading";
    pub const UPLOADING: &str = "uploading";
    /// The file is here (Path is set).
    pub const DONE: &str = "done";
    pub const FAILED: &str = "failed";
}

/// The account's upload service, found once per login.
#[derive(Default)]
pub struct Uploads {
    /// None until looked for; then the service and its size limit, if any.
    service: Mutex<Option<Option<Service>>>,
}

/// An upload service and the largest file it takes.
type Service = (Jid, Option<u64>);

impl Uploads {
    pub async fn forget(&self) {
        *self.service.lock().await = None;
    }
}

fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .user_agent("Piopio")
            .connect_timeout(std::time::Duration::from_secs(20))
            .build()
            .expect("an HTTP client")
    })
}

/// Plain HTTP is only for the local test server.
fn allowed(url: &str) -> bool {
    url.starts_with("https://")
        || (url.starts_with("http://")
            && std::env::var("PIOPIO_ALLOW_PLAINTEXT").as_deref() == Ok("1"))
}

pub fn files_dir() -> PathBuf {
    crate::store::data_dir().join("files")
}

fn sanitize(name: &str) -> String {
    let name: String = name
        .chars()
        .map(|c| {
            if c == '/' || c == '\\' || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    let name = name.trim_start_matches('.').trim();
    let name: String = name.chars().take(120).collect();
    if name.is_empty() { "file".into() } else { name }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Some(b) = s
                .get(i + 1..i + 3)
                .and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(b);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The file name a link points at.
pub fn name_of(url: &str) -> String {
    let without = url.split(['#', '?']).next().unwrap_or(url);
    let last = without.rsplit('/').next().unwrap_or("");
    sanitize(&percent_decode(last))
}

pub fn mime_of(name: &str) -> &'static str {
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "apng" => "image/apng",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "heic" => "image/heic",
        "svg" => "image/svg+xml",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "mp3" => "audio/mpeg",
        "m4a" | "aac" => "audio/mp4",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "pdf" => "application/pdf",
        "txt" => "text/plain",
        "zip" => "application/zip",
        _ => "application/octet-stream",
    }
}

fn is_picture(mime: &str) -> bool {
    matches!(
        mime,
        "image/jpeg" | "image/png" | "image/apng" | "image/gif" | "image/webp"
    )
}

/// The link a message shares, if it is only a link to a file: an
/// `aesgcm://` link, or a link the message also carries as OOB data.
pub fn shared_link(message: &Message, body: &str) -> Option<String> {
    let body = body.trim();
    if body.is_empty() || body.contains(char::is_whitespace) {
        return None;
    }
    if body.starts_with("aesgcm://") {
        return Some(body.to_owned());
    }
    let oob = message
        .payloads
        .iter()
        .find(|p| p.is("x", OOB))
        .and_then(|x| x.get_child("url", OOB))
        .map(|u| u.text());
    (oob.as_deref() == Some(body) && allowed(body)).then(|| body.to_owned())
}

/// Whether a body is only an encrypted file's link (useless as a preview).
pub fn is_file_link(body: &str) -> bool {
    let b = body.trim();
    !b.contains(char::is_whitespace) && b.starts_with("aesgcm://")
}

pub fn oob_element(url: &str) -> Element {
    Element::builder("x", OOB)
        .append(Element::builder("url", OOB).append(url).build())
        .build()
}

pub fn dict_entries(a: &AttachmentRow, map: &mut std::collections::HashMap<String, OwnedValue>) {
    let s = |v: &str| OwnedValue::from(Str::from(v.to_owned()));
    map.insert("file-url".into(), s(&a.url));
    map.insert("file-name".into(), s(&a.name));
    map.insert("file-mime".into(), s(&a.mime));
    map.insert("file-size".into(), OwnedValue::from(a.size.unwrap_or(-1)));
    map.insert("file-path".into(), s(&a.path));
    map.insert("file-thumbnail".into(), s(&a.thumbnail));
    map.insert("file-state".into(), s(&a.state));
    map.insert("file-hidden".into(), s(hidden_text(a.hidden)));
    map.insert(
        "file-animated".into(),
        OwnedValue::from(is_animated(&a.path, &a.mime)),
    );
}

/// The file-hidden entry: "hidden" or "shown" when set by hand, "" when
/// following the Hide Images setting.
pub fn hidden_text(hidden: Option<bool>) -> &'static str {
    match hidden {
        Some(true) => "hidden",
        Some(false) => "shown",
        None => "",
    }
}

/// Whether a downloaded picture moves: a GIF with more than one frame, an
/// APNG, or an animated WebP. Only the start of the file is read.
pub fn is_animated(path: &str, mime: &str) -> bool {
    if path.is_empty()
        || !matches!(
            mime,
            "image/gif" | "image/png" | "image/apng" | "image/webp"
        )
    {
        return false;
    }
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    let mut head = Vec::with_capacity(64 * 1024);
    if std::io::Read::read_to_end(&mut std::io::Read::take(file, 64 * 1024), &mut head).is_err() {
        return false;
    }
    animated_bytes(&head)
}

fn animated_bytes(head: &[u8]) -> bool {
    let find = |needle: &[u8]| head.windows(needle.len()).position(|w| w == needle);
    if head.starts_with(b"GIF8") {
        // Each frame has its own graphic control extension.
        return head.windows(3).filter(|w| *w == b"\x21\xF9\x04").count() > 1;
    }
    if head.starts_with(b"\x89PNG") {
        // APNG: an acTL chunk before the image data.
        return match (find(b"acTL"), find(b"IDAT")) {
            (Some(a), Some(d)) => a < d,
            (Some(_), None) => true,
            _ => false,
        };
    }
    if head.len() > 20 && &head[..4] == b"RIFF" && &head[8..16] == b"WEBPVP8X" {
        // The extended header's animation flag.
        return head[20] & 0x02 != 0;
    }
    false
}

fn changes(a: &AttachmentRow) -> std::collections::HashMap<&'static str, Value<'static>> {
    std::collections::HashMap::from([
        ("file-url", Value::from(a.url.clone())),
        ("file-name", Value::from(a.name.clone())),
        ("file-mime", Value::from(a.mime.clone())),
        ("file-size", Value::from(a.size.unwrap_or(-1))),
        ("file-path", Value::from(a.path.clone())),
        ("file-thumbnail", Value::from(a.thumbnail.clone())),
        ("file-state", Value::from(a.state.clone())),
        ("file-hidden", Value::from(hidden_text(a.hidden))),
        ("file-animated", Value::from(is_animated(&a.path, &a.mime))),
    ])
}

/// Stores an attachment and tells the UI.
pub async fn save_attachment(session: &Session, conversation: i64, a: &AttachmentRow) {
    save(session, conversation, a).await;
}

async fn save(session: &Session, conversation: i64, a: &AttachmentRow) {
    if let Err(e) = session.store.set_attachment(a.clone()).await {
        tracing::error!("storing an attachment: {e:#}");
        return;
    }
    emit_changed(session, conversation, a.message_id, changes(a)).await;
}

// --- receiving -------------------------------------------------------------

/// A stored message turned out to share a file: record it, and fetch it
/// if it isn't larger than the preferences allow (it stays to fetch when
/// asked, then).
pub async fn received(session: &Session, conversation: i64, row: &MessageRow, url: String) {
    let name = name_of(&url);
    let mime = mime_of(&name).to_owned();
    let a = AttachmentRow {
        message_id: row.id,
        url,
        name,
        mime: mime.clone(),
        size: None,
        path: String::new(),
        thumbnail: String::new(),
        state: state::REMOTE.into(),
        hidden: None,
    };
    save(session, conversation, &a).await;
    if let Some(limit) = auto_download_limit() {
        let session = session.clone();
        tokio::spawn(async move { download(&session, conversation, a, limit).await });
    }
}

/// The https link and decryption key of an `aesgcm://` link.
fn split_aesgcm(url: &str) -> Option<(String, Vec<u8>, [u8; 32])> {
    let rest = url.strip_prefix("aesgcm://")?;
    let (address, fragment) = rest.split_once('#')?;
    let bytes: Vec<u8> = (0..fragment.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(fragment.get(i..i + 2)?, 16).ok())
        .collect::<Option<_>>()?;
    let (iv, key) = match bytes.len() {
        44 => bytes.split_at(12),
        48 => bytes.split_at(16),
        _ => return None,
    };
    // aesgcm:// stands for https://. The local test server only has http.
    let local = address.starts_with("127.0.0.1") || address.starts_with("localhost");
    let scheme = if local && std::env::var("PIOPIO_ALLOW_PLAINTEXT").as_deref() == Ok("1") {
        "http"
    } else {
        "https"
    };
    Some((
        format!("{scheme}://{address}"),
        iv.to_vec(),
        key.try_into().ok()?,
    ))
}

fn decrypt(iv: &[u8], key: &[u8; 32], data: &[u8]) -> Option<Vec<u8>> {
    match iv.len() {
        12 => AesGcm::<Aes256, aes_gcm::aead::consts::U12>::new(key.into())
            .decrypt(Nonce::from_slice(iv), data)
            .ok(),
        16 => AesGcm::<Aes256, aes_gcm::aead::consts::U16>::new(key.into())
            .decrypt(Nonce::from_slice(iv), data)
            .ok(),
        _ => None,
    }
}

/// Fetches an attachment (up to `limit` bytes) and stores it locally.
pub async fn download(session: &Session, conversation: i64, mut a: AttachmentRow, limit: u64) {
    if a.state == state::DOWNLOADING || a.state == state::DONE {
        return;
    }
    let (url, secret) = match split_aesgcm(&a.url) {
        Some((url, iv, key)) => (url, Some((iv, key))),
        None => (a.url.clone(), None),
    };
    if !allowed(&url) {
        a.state = state::FAILED.into();
        save(session, conversation, &a).await;
        return;
    }
    a.state = state::DOWNLOADING.into();
    save(session, conversation, &a).await;
    let result = fetch(&url, limit).await;
    let data = match result {
        Ok(data) => data,
        Err(e) => {
            tracing::info!("downloading {}: {e:#}", a.name);
            a.state = if e.to_string().contains("too large") {
                state::REMOTE.into()
            } else {
                state::FAILED.into()
            };
            save(session, conversation, &a).await;
            return;
        }
    };
    let data = match secret {
        Some((iv, key)) => match decrypt(&iv, &key, &data) {
            Some(plain) => plain,
            None => {
                tracing::warn!("{} could not be decrypted", a.name);
                a.state = state::FAILED.into();
                save(session, conversation, &a).await;
                return;
            }
        },
        None => data,
    };
    a.size = Some(data.len() as i64);
    match store_file(a.message_id, &a.name, &a.mime, data).await {
        Ok((path, thumbnail)) => {
            a.path = path;
            a.thumbnail = thumbnail;
            a.state = state::DONE.into();
        }
        Err(e) => {
            tracing::error!("saving {}: {e:#}", a.name);
            a.state = state::FAILED.into();
        }
    }
    save(session, conversation, &a).await;
}

async fn fetch(url: &str, limit: u64) -> anyhow::Result<Vec<u8>> {
    let response = client().get(url).send().await?.error_for_status()?;
    if response.content_length().is_some_and(|l| l > limit) {
        anyhow::bail!("too large");
    }
    let mut data = Vec::new();
    let mut body = response.bytes_stream();
    while let Some(chunk) = body.next().await {
        let chunk = chunk?;
        if (data.len() + chunk.len()) as u64 > limit {
            anyhow::bail!("too large");
        }
        data.extend_from_slice(&chunk);
    }
    Ok(data)
}

/// Writes a file into the files directory (and a thumbnail for pictures).
/// Returns their paths.
async fn store_file(
    message: i64,
    name: &str,
    mime: &str,
    data: Vec<u8>,
) -> anyhow::Result<(String, String)> {
    let dir = files_dir();
    let path = dir.join(format!("{message}-{}", sanitize(name)));
    let thumb = dir.join("thumbnails").join(format!("{message}.png"));
    let picture = is_picture(mime);
    let video = mime.starts_with("video/");
    tokio::task::spawn_blocking(move || -> anyhow::Result<(String, String)> {
        std::fs::create_dir_all(dir.join("thumbnails"))?;
        std::fs::write(&path, &data)?;
        let mut thumbnail = String::new();
        let made = if picture {
            Some(make_thumbnail(&data, &thumb))
        } else if video {
            Some(video_thumbnail(&path, &thumb))
        } else {
            None
        };
        match made {
            Some(Ok(())) => thumbnail = thumb.to_string_lossy().into_owned(),
            Some(Err(e)) => tracing::info!("no thumbnail: {e}"),
            None => {}
        }
        Ok((path.to_string_lossy().into_owned(), thumbnail))
    })
    .await?
}

fn make_thumbnail(data: &[u8], to: &Path) -> anyhow::Result<()> {
    let image = decode_upright(data)?;
    let small = image.thumbnail(THUMBNAIL_SIZE, THUMBNAIL_SIZE);
    small.save_with_format(to, image::ImageFormat::Png)?;
    Ok(())
}

/// How long a video gets to show a frame for its thumbnail.
const VIDEO_TIMEOUT: u64 = 10;

/// A frame from early in a video (a second in, or a tenth of the way for
/// a short one, past any black start), saved like a picture's thumbnail.
pub(crate) fn video_thumbnail(video: &Path, to: &Path) -> anyhow::Result<()> {
    use gstreamer as gst;
    use gstreamer::prelude::*;
    use gstreamer_video::prelude::*;
    gst::init()?;
    let location = video.to_string_lossy().replace('"', "\\\"");
    let pipeline = gst::parse::launch(&format!(
        "filesrc location=\"{location}\" ! decodebin ! videoconvert ! videoflip video-direction=auto \
         ! videoscale ! video/x-raw,format=RGB,pixel-aspect-ratio=1/1 \
         ! appsink name=sink sync=false"
    ))?
    .downcast::<gst::Pipeline>()
    .map_err(|_| anyhow::anyhow!("not a pipeline"))?;
    // Stopped however this ends.
    struct Stop(gst::Pipeline);
    impl Drop for Stop {
        fn drop(&mut self) {
            let _ = self.0.set_state(gst::State::Null);
        }
    }
    let pipeline = Stop(pipeline);
    let pipeline = &pipeline.0;
    let bus = pipeline.bus().ok_or_else(|| anyhow::anyhow!("no bus"))?;
    let wait = || -> anyhow::Result<()> {
        let msg = bus
            .timed_pop_filtered(
                gst::ClockTime::from_seconds(VIDEO_TIMEOUT),
                &[gst::MessageType::AsyncDone, gst::MessageType::Error],
            )
            .ok_or_else(|| anyhow::anyhow!("the video didn't open in time"))?;
        if let gst::MessageView::Error(e) = msg.view() {
            anyhow::bail!("{}", e.error());
        }
        Ok(())
    };
    pipeline.set_state(gst::State::Paused)?;
    wait()?;
    if let Some(duration) = pipeline.query_duration::<gst::ClockTime>() {
        let at = gst::ClockTime::from_seconds(1).min(duration / 10);
        if at > gst::ClockTime::ZERO
            && pipeline
                .seek_simple(gst::SeekFlags::FLUSH | gst::SeekFlags::KEY_UNIT, at)
                .is_ok()
        {
            wait()?;
        }
    }
    let sink = pipeline
        .by_name("sink")
        .and_then(|e| e.downcast::<gstreamer_app::AppSink>().ok())
        .ok_or_else(|| anyhow::anyhow!("no sink"))?;
    let sample = sink.pull_preroll()?;
    let info = gstreamer_video::VideoInfo::from_caps(
        sample.caps().ok_or_else(|| anyhow::anyhow!("no caps"))?,
    )?;
    let buffer = sample.buffer().ok_or_else(|| anyhow::anyhow!("no frame"))?;
    let frame = gstreamer_video::VideoFrameRef::from_buffer_ref_readable(buffer, &info)
        .map_err(|_| anyhow::anyhow!("unreadable frame"))?;
    let (w, h) = (frame.width(), frame.height());
    let stride = frame.plane_stride()[0] as usize;
    let data = frame.plane_data(0)?;
    let mut rgb = Vec::with_capacity((w * h * 3) as usize);
    for row in 0..h as usize {
        rgb.extend_from_slice(&data[row * stride..row * stride + w as usize * 3]);
    }
    let image = image::RgbImage::from_raw(w, h, rgb).ok_or_else(|| anyhow::anyhow!("bad frame"))?;
    let mut image = image::DynamicImage::ImageRgb8(image);
    // Smaller, never larger.
    if image.width().max(image.height()) > THUMBNAIL_SIZE {
        image = image.thumbnail(THUMBNAIL_SIZE, THUMBNAIL_SIZE);
    }
    image.save_with_format(to, image::ImageFormat::Png)?;
    Ok(())
}

/// Decodes a picture the right way up: phones save photos as the sensor
/// sees them and say in their EXIF how to turn them.
pub(crate) fn decode_upright(data: &[u8]) -> image::ImageResult<image::DynamicImage> {
    use image::ImageDecoder;
    let mut decoder = image::ImageReader::new(std::io::Cursor::new(data))
        .with_guessed_format()?
        .into_decoder()?;
    let orientation = decoder.orientation()?;
    let mut image = image::DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);
    Ok(image)
}

/// The longest side of a photo shrunk before sending: plenty for a phone
/// or laptop screen.
pub const COMPRESSED_SIDE: u32 = 2048;

/// A photo made smaller to send: no larger than [`COMPRESSED_SIDE`], the
/// right way up, and saved as JPEG (PNG if it has see-through parts),
/// which also leaves out its metadata, where it was taken included. None
/// if it isn't a still picture or wouldn't get smaller.
pub fn compress_image(data: &[u8], name: &str) -> Option<(Vec<u8>, String)> {
    let mime = mime_of(name);
    if !matches!(mime, "image/jpeg" | "image/png" | "image/webp") {
        return None;
    }
    // Only its first frame would be kept.
    if animated_bytes(&data[..data.len().min(64 * 1024)]) {
        return None;
    }
    let mut image = decode_upright(data).ok()?;
    if image.width().max(image.height()) > COMPRESSED_SIDE {
        image = image.resize(
            COMPRESSED_SIDE,
            COMPRESSED_SIDE,
            image::imageops::FilterType::Triangle,
        );
    }
    let see_through = image.color().has_alpha() && image.to_rgba8().pixels().any(|p| p[3] < 255);
    let mut out = Vec::new();
    let ext = if see_through {
        image
            .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .ok()?;
        "png"
    } else {
        let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 85);
        image.to_rgb8().write_with_encoder(encoder).ok()?;
        "jpg"
    };
    if out.len() >= data.len() {
        return None;
    }
    let stem = Path::new(name)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "photo".into());
    Some((out, format!("{stem}.{ext}")))
}

// --- sending ---------------------------------------------------------------

/// Whether the server has an upload service.
pub(crate) async fn has_upload_service(session: &Shared) -> bool {
    service(session).await.is_some()
}

/// Finds the server's upload service and its size limit.
async fn service(session: &Shared) -> Option<Service> {
    // Tests can act as a server without one.
    if std::env::var("PIOPIO_TEST_NO_UPLOAD").as_deref() == Ok("1") {
        return None;
    }
    let mut cached = session.uploads.service.lock().await;
    if let Some(found) = cached.clone() {
        return found;
    }
    let domain = Jid::from(session.jid.domain().to_owned());
    let mut candidates = vec![domain.clone()];
    let items = crate::pep::get(
        Some(domain.clone()),
        Element::builder("query", ns::DISCO_ITEMS).build(),
    );
    if let Ok(Some(reply)) = session.iq(items).await {
        candidates.extend(
            reply
                .children()
                .filter(|c| c.is("item", ns::DISCO_ITEMS))
                .filter_map(|c| c.attr("jid")?.parse::<Jid>().ok()),
        );
    }
    let mut found = None;
    for jid in candidates {
        let info = crate::pep::get(
            Some(jid.clone()),
            Element::builder("query", ns::DISCO_INFO).build(),
        );
        let Ok(Some(reply)) = session.iq(info).await else {
            continue;
        };
        let supports = reply
            .children()
            .any(|c| c.is("feature", ns::DISCO_INFO) && c.attr("var") == Some(UPLOAD));
        if !supports {
            continue;
        }
        let max = reply
            .children()
            .filter(|c| c.is("x", "jabber:x:data"))
            .flat_map(|x| x.children())
            .find(|f| f.attr("var") == Some("max-file-size"))
            .and_then(|f| f.get_child("value", "jabber:x:data"))
            .and_then(|v| v.text().trim().parse().ok());
        found = Some((jid, max));
        break;
    }
    *cached = Some(found.clone());
    found
}

/// The largest file the server's upload service takes, if it says.
pub(crate) async fn upload_limit(session: &Shared) -> Option<u64> {
    service(session).await.and_then(|(_, max)| max)
}

/// Uploads a file; returns the link to share (an `aesgcm://` link when
/// `encrypt` is set).
pub async fn upload(
    session: &Shared,
    name: &str,
    mime: &str,
    data: Vec<u8>,
    encrypt: bool,
) -> anyhow::Result<String> {
    let Some((service, max)) = service(session).await else {
        anyhow::bail!("your server doesn't offer file uploads");
    };
    let (body, secret) = if encrypt {
        let mut iv = [0u8; 12];
        let mut key = [0u8; 32];
        getrandom::fill(&mut iv).map_err(|e| anyhow::anyhow!("{e}"))?;
        getrandom::fill(&mut key).map_err(|e| anyhow::anyhow!("{e}"))?;
        let cipher = AesGcm::<Aes256, aes_gcm::aead::consts::U12>::new((&key).into());
        let encrypted = cipher
            .encrypt(Nonce::from_slice(&iv), data.as_slice())
            .map_err(|_| anyhow::anyhow!("encrypting the file failed"))?;
        let mut secret = iv.to_vec();
        secret.extend_from_slice(&key);
        (encrypted, Some(secret))
    } else {
        (data, None)
    };
    let size = body.len() as u64;
    if max.is_some_and(|m| size > m) {
        anyhow::bail!(
            "the file is larger than your server allows ({} MB)",
            max.unwrap_or(0) / 1_000_000
        );
    }
    // Encrypted files go up as opaque data, as other clients do.
    let content_type = if encrypt {
        "application/octet-stream"
    } else {
        mime
    };
    let request = SlotRequest {
        filename: name.to_owned(),
        size,
        content_type: Some(content_type.to_owned()),
    };
    let iq = Iq::from_get("", request).with_to(service);
    let slot = match session.iq(iq).await {
        Ok(Some(payload)) => SlotResult::try_from(payload)?,
        Ok(None) => anyhow::bail!("the upload service gave no slot"),
        Err(e) => anyhow::bail!("the upload service refused the file: {e}"),
    };
    if !allowed(&slot.put.url) || !allowed(&slot.get.url) {
        anyhow::bail!("the upload service doesn't use https");
    }
    let mut put = client()
        .put(&slot.put.url)
        .header("Content-Type", content_type)
        .body(body);
    for header in &slot.put.headers {
        put = put.header(header.name.as_str(), header.value.as_str());
    }
    put.send().await?.error_for_status()?;
    Ok(match secret {
        Some(secret) => {
            let hex: String = secret.iter().map(|b| format!("{b:02x}")).collect();
            let address = slot
                .get
                .url
                .split_once("://")
                .map(|(_, rest)| rest)
                .unwrap_or(&slot.get.url);
            format!("aesgcm://{address}#{hex}")
        }
        None => slot.get.url,
    })
}

/// Keeps our own copy of a file we send, so it shows without a download.
pub async fn keep_own_copy(
    message: i64,
    name: &str,
    mime: &str,
    data: Vec<u8>,
) -> anyhow::Result<(String, String)> {
    store_file(message, name, mime, data).await
}

#[cfg(test)]
mod animation_tests {
    use super::animated_bytes;

    #[test]
    fn recognises_animations() {
        let gif_one = b"GIF89a....\x21\xF9\x04....,";
        let gif_two = b"GIF89a....\x21\xF9\x04....,....\x21\xF9\x04....,";
        assert!(!animated_bytes(gif_one));
        assert!(animated_bytes(gif_two));
        let apng = b"\x89PNG\r\n\x1a\n....IHDR........acTL........IDAT";
        let png = b"\x89PNG\r\n\x1a\n....IHDR........IDAT";
        assert!(animated_bytes(apng));
        assert!(!animated_bytes(png));
        let mut webp = b"RIFF\0\0\0\0WEBPVP8X\0\0\0\0".to_vec();
        webp.push(0x02);
        webp.extend_from_slice(&[0; 8]);
        assert!(animated_bytes(&webp));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_come_from_the_link() {
        assert_eq!(
            name_of("https://up.example/abc/My%20Photo.jpg"),
            "My Photo.jpg"
        );
        assert_eq!(name_of("aesgcm://up.example/x/a.png#00ff"), "a.png");
        assert_eq!(name_of("https://up.example/x/..%2F..%2Fetc"), "_.._etc");
        assert_eq!(mime_of("A.JPG"), "image/jpeg");
    }

    #[test]
    fn aesgcm_links_split_and_decrypt() {
        let key = [7u8; 32];
        let iv = [9u8; 12];
        let cipher = AesGcm::<Aes256, aes_gcm::aead::consts::U12>::new((&key).into());
        let data = cipher
            .encrypt(Nonce::from_slice(&iv), &b"hello"[..])
            .unwrap();
        let hex: String = iv
            .iter()
            .chain(key.iter())
            .map(|b| format!("{b:02x}"))
            .collect();
        let (url, got_iv, got_key) = split_aesgcm(&format!("aesgcm://h/p.txt#{hex}")).unwrap();
        assert_eq!(url, "https://h/p.txt");
        assert_eq!(decrypt(&got_iv, &got_key, &data).unwrap(), b"hello");
        assert!(split_aesgcm("aesgcm://h/p#abcd").is_none());
    }

    #[test]
    fn only_lone_links_are_files() {
        let mut m = Message::chat(None);
        assert!(shared_link(&m, "aesgcm://h/p#00").is_some());
        assert!(shared_link(&m, "look aesgcm://h/p#00").is_none());
        assert!(shared_link(&m, "https://h/p.jpg").is_none(), "needs OOB");
        m.payloads.push(oob_element("https://h/p.jpg"));
        assert!(shared_link(&m, "https://h/p.jpg").is_some());
    }
}

#[cfg(test)]
mod compress_tests {
    use super::*;

    fn photo(w: u32, h: u32) -> Vec<u8> {
        // Noise, so it doesn't compress to nothing as PNG.
        let mut seed = 1u32;
        let img = image::RgbImage::from_fn(w, h, |_, _| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            let b = (seed >> 16) as u8;
            image::Rgb([b, b.wrapping_mul(3), b.wrapping_add(90)])
        });
        let mut out = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        out
    }

    #[test]
    fn shrinks_a_big_photo_to_jpeg() {
        let data = photo(3000, 1000);
        let (small, name) = compress_image(&data, "beach.png").unwrap();
        assert_eq!(name, "beach.jpg");
        assert!(small.len() < data.len());
        let back = image::load_from_memory(&small).unwrap();
        assert_eq!((back.width(), back.height()), (2048, 683));
    }

    #[test]
    fn leaves_what_it_cannot_shrink() {
        assert!(compress_image(b"not a picture", "notes.txt").is_none());
        assert!(compress_image(b"GIF89a", "funny.gif").is_none());
        // A tiny JPEG doesn't get smaller.
        let mut tiny = Vec::new();
        image::RgbImage::new(4, 4)
            .write_to(
                &mut std::io::Cursor::new(&mut tiny),
                image::ImageFormat::Jpeg,
            )
            .unwrap();
        assert!(compress_image(&tiny, "dot.jpg").is_none());
    }

    #[test]
    fn keeps_see_through_pictures_png() {
        let img = image::RgbaImage::from_fn(2500, 300, |x, _| {
            image::Rgba([
                (x % 251) as u8,
                (x * 7 % 253) as u8,
                9,
                if x % 2 == 0 { 0 } else { 255 },
            ])
        });
        let mut data = Vec::new();
        img.write_to(
            &mut std::io::Cursor::new(&mut data),
            image::ImageFormat::Png,
        )
        .unwrap();
        let (_, name) = compress_image(&data, "sticker.png").unwrap();
        assert_eq!(name, "sticker.png");
    }
}

#[cfg(test)]
mod video_tests {
    use super::*;

    /// A short test video gets a thumbnail from its frames.
    #[test]
    fn a_frame_from_a_video() {
        use gstreamer as gst;
        use gstreamer::prelude::*;
        gst::init().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let video = dir.path().join("clip.webm");
        let make = gst::parse::launch(&format!(
            "videotestsrc num-buffers=60 pattern=smpte ! video/x-raw,width=320,height=240,framerate=30/1 \
             ! vp8enc ! webmmux ! filesink location={}",
            video.display()
        ))
        .unwrap();
        make.set_state(gst::State::Playing).unwrap();
        make.bus()
            .unwrap()
            .timed_pop_filtered(gst::ClockTime::from_seconds(20), &[gst::MessageType::Eos])
            .expect("the test video was made");
        make.set_state(gst::State::Null).unwrap();
        let thumb = dir.path().join("thumb.png");
        video_thumbnail(&video, &thumb).unwrap();
        let back = image::open(&thumb).unwrap();
        assert_eq!((back.width(), back.height()), (320, 240));
        // Not a file that plays: no thumbnail, and no hang.
        std::fs::write(dir.path().join("bad.mp4"), b"nothing").unwrap();
        assert!(video_thumbnail(&dir.path().join("bad.mp4"), &thumb).is_err());
    }
}
