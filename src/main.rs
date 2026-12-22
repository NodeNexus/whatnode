#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![recursion_limit = "512"]

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use slint::{ComponentHandle, Image, Model, ModelRc, Rgb8Pixel, SharedPixelBuffer, SharedString, VecModel};
use whatsapp_rust::prelude::*;
use whatsapp_rust::{ProfilePictureRequest, ProfilePictureTarget, ProfilePictureType};

mod store;

slint::include_modules!();

#[derive(Clone, Default)]
struct Msg {
    text: String,
    mine: bool,
    ts: i64,
    sender: String,
    /// WhatsApp message id (None for previews and legacy rows).
    id: Option<String>,
    /// Full address of the author, needed to quote / react to / star the message.
    sender_jid: Option<String>,
    starred: bool,
    reply_id: Option<String>,
    reply_text: Option<String>,
    edited: bool,
    deleted: bool,
    forwarded: bool,
    /// Attachment (photo, document, ...), if the message carries one.
    media: Option<Arc<MediaRec>>,
}

/// What the app knows about one attachment.
struct MediaRec {
    /// "photo", "video", "audio", "voice", "document" or "sticker".
    kind: String,
    /// Encoded protocol sub-message needed to download it (empty once loaded back from the database).
    meta: Vec<u8>,
    thumb: Option<String>,
    path: Option<String>,
}

/// Largest attachment downloaded automatically on click.
const MAX_MEDIA_BYTES: u64 = 100 * 1024 * 1024;
/// Stickers are fetched without asking; never more than this many downloads at once.
const MAX_AUTO_DOWNLOADS: usize = 6;

fn safe_name(s: &str) -> String {
    s.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect()
}

fn media_dir() -> std::path::PathBuf {
    let d = data_dir().join("media");
    let _ = std::fs::create_dir_all(&d);
    d
}

fn ext_for(mime: Option<&str>, file_name: Option<String>) -> String {
    let from_name = file_name
        .as_deref()
        .and_then(|n| n.rsplit_once('.'))
        .map(|(_, e)| e.chars().filter(|c| c.is_ascii_alphanumeric()).take(8).collect::<String>().to_ascii_lowercase())
        .filter(|e| !e.is_empty());
    let from_mime = mime.and_then(|m| {
        let m = m.split(';').next().unwrap_or("").trim();
        Some(match m {
            "image/jpeg" => "jpg",
            "image/png" => "png",
            "image/webp" => "webp",
            "image/gif" => "gif",
            "video/mp4" => "mp4",
            "audio/ogg" => "ogg",
            "audio/mpeg" => "mp3",
            "audio/mp4" | "audio/aac" => "m4a",
            "application/pdf" => "pdf",
            "text/plain" => "txt",
            _ => return None,
        })
    });
    from_name.or(from_mime.map(String::from)).unwrap_or_else(|| "bin".into())
}

/// Attachment details of a received message, plus the path of its saved preview image.
/// The inline thumbnail is written to disk and left out of the stored metadata.
fn media_record(m: &wa::Message, id: &str) -> Option<Arc<MediaRec>> {
    let base = m.get_base_message();
    let (kind, meta, thumb): (&str, Vec<u8>, Option<Vec<u8>>) = if let Some(i) = base.image_message.as_option() {
        let mut c = i.clone();
        let t = c.jpeg_thumbnail.take();
        ("photo", c.encode_to_vec(), t)
    } else if let Some(v) = base.video_message.as_option() {
        let mut c = v.clone();
        let t = c.jpeg_thumbnail.take();
        ("video", c.encode_to_vec(), t)
    } else if let Some(a) = base.audio_message.as_option() {
        (if a.ptt == Some(true) { "voice" } else { "audio" }, a.clone().encode_to_vec(), None)
    } else if let Some(d) = base.document_message.as_option() {
        let mut c = d.clone();
        let t = c.jpeg_thumbnail.take();
        ("document", c.encode_to_vec(), t)
    } else if let Some(st) = base.sticker_message.as_option() {
        let mut c = st.clone();
        c.png_thumbnail = None;
        ("sticker", c.encode_to_vec(), None)
    } else {
        return None;
    };
    let thumb_path = thumb.filter(|t| !t.is_empty()).and_then(|t| {
        let dir = media_dir().join("thumbs");
        std::fs::create_dir_all(&dir).ok()?;
        let p = dir.join(format!("{}.jpg", safe_name(id)));
        std::fs::write(&p, &t[..]).ok()?;
        Some(p.to_string_lossy().into_owned())
    });
    Some(Arc::new(MediaRec { kind: kind.into(), meta, thumb: thumb_path, path: None }))
}

/// Fill in attachment info (kind, preview, downloaded file) for messages loaded from the database.
fn attach_media(jid: &str, msgs: &mut [Msg]) {
    let rows = store::media_for_chat(jid).unwrap_or_default();
    if rows.is_empty() {
        return;
    }
    for m in msgs.iter_mut() {
        let Some(id) = &m.id else { continue };
        if let Some(r) = rows.iter().find(|r| &r.wa_id == id) {
            m.media = Some(Arc::new(MediaRec { kind: r.kind.clone(), meta: Vec::new(), thumb: r.thumb.clone(), path: r.path.clone() }));
        }
    }
}

/// Download one attachment and return (bytes, file extension).
async fn fetch_media(client: &Client, kind: &str, meta: &[u8]) -> Result<(Vec<u8>, String), String> {
    use whatsapp_rust::download::DownloadLimits;
    let limits = DownloadLimits::new(MAX_MEDIA_BYTES + 64 * 1024, MAX_MEDIA_BYTES);
    macro_rules! go {
        ($ty:ty, $name:expr) => {{
            let m = <$ty>::decode_from_slice(meta).map_err(|e| format!("stored attachment is unreadable: {e}"))?;
            if m.file_length.unwrap_or(0) > MAX_MEDIA_BYTES {
                return Err(format!("file is larger than {} MB", MAX_MEDIA_BYTES / 1024 / 1024));
            }
            let ext = ext_for(m.mimetype.as_deref(), $name(&m));
            let data = client.download(&m, limits).await.map_err(|e| e.to_string())?;
            Ok((data, ext))
        }};
    }
    match kind {
        "photo" => go!(wa::message::ImageMessage, |_| None),
        "video" => go!(wa::message::VideoMessage, |_| None),
        "audio" | "voice" => go!(wa::message::AudioMessage, |_| None),
        "document" => go!(wa::message::DocumentMessage, |m: &wa::message::DocumentMessage| m.file_name.clone()),
        "sticker" => go!(wa::message::StickerMessage, |_| None),
        other => Err(format!("unknown attachment type {other}")),
    }
}

const OPENABLE: &[&str] = &["jpg", "jpeg", "png", "gif", "webp", "mp4", "mp3", "ogg", "opus", "m4a", "pdf", "txt"];

/// Open a downloaded file: media and documents of a known harmless type in the default app,
/// anything else only revealed in Explorer (never executed).
fn open_or_reveal(path: &str) {
    let ext = std::path::Path::new(path).extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    let mut cmd = std::process::Command::new("explorer");
    if OPENABLE.contains(&ext.as_str()) {
        cmd.arg(path);
    } else {
        cmd.arg(format!("/select,{path}"));
    }
    let _ = cmd.spawn();
}

thread_local! {
    static UI_WEAK: RefCell<Option<slint::Weak<MainWindow>>> = const { RefCell::new(None) };
    /// Decoded images by file path, so a refresh does not decode the same sticker/preview again.
    static IMG_CACHE: RefCell<std::collections::HashMap<String, Option<Image>>> = RefCell::new(Default::default());
}

fn load_image_cached(path: &str) -> Option<Image> {
    if let Some(hit) = IMG_CACHE.with(|c| c.borrow().get(path).cloned()) {
        return hit;
    }
    let img = Image::load_from_path(std::path::Path::new(path)).ok();
    IMG_CACHE.with(|c| {
        let mut c = c.borrow_mut();
        if c.len() >= 200 {
            c.clear();
        }
        c.insert(path.to_string(), img.clone());
    });
    img
}

/// Stickers are small and shown inline, so they download by themselves (newest first, a few at a time).
fn auto_download_stickers(jid: &str, msgs: &[Msg]) {
    let Some(w) = UI_WEAK.with(|u| u.borrow().clone()) else { return };
    for m in msgs.iter().rev().filter(|m| m.media.as_ref().is_some_and(|r| r.kind == "sticker" && r.path.is_none())).take(30) {
        if let Some(id) = &m.id {
            start_media_download(&w, jid, id, false, true);
        }
    }
}

thread_local! {
    static DOWNLOADING: RefCell<std::collections::HashSet<(String, String)>> = RefCell::new(Default::default());
}

/// Handle a click on an attachment: open it if downloaded, otherwise download it first.
fn media_click(w: &slint::Weak<MainWindow>, jid: &str, id: &str) {
    let existing = store::media_for_chat(jid).ok().and_then(|rows| rows.into_iter().find(|r| r.wa_id == id));
    let Some(row) = existing else { return show_toast(w, "Download failed: attachment details are not stored".into()) };
    if let Some(p) = row.path.as_deref().filter(|p| std::path::Path::new(p).exists()) {
        return open_or_reveal(p);
    }
    start_media_download(w, jid, id, true, false);
}

/// Download one attachment in the background. `open_after`: open it when done (a click). `quiet`: no
/// toasts and no refresh when it starts (automatic downloads such as stickers).
fn start_media_download(w: &slint::Weak<MainWindow>, jid: &str, id: &str, open_after: bool, quiet: bool) {
    let key = (jid.to_string(), id.to_string());
    let busy = DOWNLOADING.with(|d| {
        let d = d.borrow();
        d.contains(&key) || (quiet && d.len() >= MAX_AUTO_DOWNLOADS)
    });
    if busy {
        return;
    }
    let Some(client) = current_client() else {
        if !quiet {
            show_toast(w, "Download failed: not connected".into());
        }
        return;
    };
    let (kind, meta) = match store::media_meta(jid, id) {
        Ok(Some(v)) => v,
        _ => {
            if !quiet {
                show_toast(w, "Download failed: attachment details are not stored".into());
            }
            return;
        }
    };
    DOWNLOADING.with(|d| d.borrow_mut().insert(key.clone()));
    if !quiet {
        if let Some(ui) = w.upgrade() {
            refresh(&ui);
        }
    }
    let (jid2, id2) = (jid.to_string(), id.to_string());
    let (jid3, id3) = (jid.to_string(), id.to_string());
    let w2 = w.clone();
    let Some(rt) = RT.get() else { return };
    rt.spawn(async move {
        let result = async {
            let (data, ext) = fetch_media(&client, &kind, &meta).await?;
            let path = media_dir().join(format!("{}_{}.{}", safe_name(&jid2), safe_name(&id2), ext));
            std::fs::write(&path, &data).map_err(|e| format!("could not save the file: {e}"))?;
            Ok::<String, String>(path.to_string_lossy().into_owned())
        }
        .await;
        let w3 = w2.clone();
        let _ = slint::invoke_from_event_loop(move || {
            DOWNLOADING.with(|d| d.borrow_mut().remove(&(jid3.clone(), id3.clone())));
            match result {
                Ok(path) => {
                    log_line(&format!("Download media: ok ({})", path));
                    if let Err(e) = store::set_media_path(&jid3, &id3, &path) {
                        log_line(&format!("db: set_media_path failed: {e}"));
                    }
                    reload_all();
                    if open_after {
                        open_or_reveal(&path);
                    }
                }
                Err(e) => {
                    log_line(&format!("Download media: FAILED: {e}"));
                    if !quiet {
                        show_toast(&w3, format!("Download failed: {e}"));
                    }
                }
            }
            if let Some(ui) = w3.upgrade() {
                refresh(&ui);
                let tab = MEDIA_TAB.with(|t| t.borrow().clone());
                if !tab.is_empty() {
                    refresh_media_list(&ui, &tab);
                }
            }
        });
    });
}

/// Handle to the network runtime, so UI callbacks can start backend operations.
static RT: std::sync::OnceLock<tokio::runtime::Handle> = std::sync::OnceLock::new();

fn current_client() -> Option<Arc<Client>> {
    CLIENT.lock().unwrap_or_else(|p| p.into_inner()).clone()
}

/// Run one backend operation. On failure the reason is shown to the user (nothing is applied locally);
/// on success `on_ok` runs on the UI thread and the view is refreshed. Never reports success unless
/// the server/protocol call itself succeeded.
fn run_op<Fut>(w: &slint::Weak<MainWindow>, label: &'static str, fut: Fut, on_ok: impl FnOnce() + Send + 'static)
where
    Fut: std::future::Future<Output = Result<(), String>> + Send + 'static,
{
    let Some(rt) = RT.get() else {
        show_toast(w, format!("{label} failed: network runtime not ready"));
        return;
    };
    let w = w.clone();
    rt.spawn(async move {
        match fut.await {
            Ok(()) => {
                log_line(&format!("{label}: ok"));
                let w2 = w.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    on_ok();
                    if let Some(ui) = w2.upgrade() {
                        refresh(&ui);
                    }
                });
            }
            Err(e) => {
                log_line(&format!("{label}: FAILED: {e}"));
                show_toast(&w, format!("{label} failed: {e}"));
            }
        }
    });
}

/// A message being replied to. `sender_jid` is None when it is one of our own messages.
#[derive(Clone, Debug, PartialEq)]
struct ReplyTo {
    id: String,
    sender_jid: Option<String>,
    text: String,
}

/// One outgoing request from the UI to the network task.
struct Outgoing {
    jid: String,
    text: String,
    ts: i64,
    reply: Option<ReplyTo>,
    forwarded: bool,
}

/// Apply an edit (`Some(text)`) or a revoke (`None`) received for a stored message.
/// An edit must come from the message's own author; a revoke may also come from a group admin
/// (the server decides that), so for groups only an unknown id is ignored.
fn apply_remote_change(chat: &str, id: &str, new_text: Option<String>, from_me: bool, sender: &str) {
    let Ok(Some(stored)) = store::get_message(chat, id) else {
        log_line(&format!("remote change for an unknown message {id}: ignored"));
        return;
    };
    let same_author = if stored.mine { from_me } else { !from_me && stored.sender_jid.as_deref() == Some(sender) };
    let result = match new_text {
        Some(t) if same_author => store::set_edited(chat, id, &t),
        Some(_) => {
            log_line(&format!("edit of {id} by a different author: ignored"));
            return;
        }
        None if same_author || chat.ends_with("@g.us") => store::set_deleted(chat, id),
        None => {
            log_line(&format!("revoke of {id} by a different author: ignored"));
            return;
        }
    };
    match result {
        Ok(_) => reload_all(),
        Err(e) => log_line(&format!("db: remote change failed: {e}")),
    }
}

/// WhatsApp only accepts edits for a short time after sending.
const EDIT_WINDOW_SECS: i64 = 15 * 60;

/// Messages loaded from the database when a chat is opened.
const PAGE_SIZE: usize = 100;
/// Newest messages kept per conversation from one history sync.
const HISTORY_PER_CHAT: usize = 500;
/// Hard cap on messages kept in memory for one chat.
const KEEP_IN_MEMORY: usize = 3000;

fn db_path() -> std::path::PathBuf {
    data_dir().join("whatsrust.db")
}

fn to_stored(m: &Msg) -> store::StoredMsg {
    store::StoredMsg {
        ts: m.ts,
        mine: m.mine,
        sender: m.sender.clone(),
        text: m.text.clone(),
        wa_id: m.id.clone(),
        sender_jid: m.sender_jid.clone(),
        starred: m.starred,
        reply_id: m.reply_id.clone(),
        reply_text: m.reply_text.clone(),
        edited: m.edited,
        deleted: m.deleted,
        forwarded: m.forwarded,
    }
}

fn from_stored(m: store::StoredMsg) -> Msg {
    Msg {
        text: m.text,
        mine: m.mine,
        ts: m.ts,
        sender: m.sender,
        id: m.wa_id,
        sender_jid: m.sender_jid,
        starred: m.starred,
        reply_id: m.reply_id,
        reply_text: m.reply_text,
        edited: m.edited,
        deleted: m.deleted,
        forwarded: m.forwarded,
        media: None,
    }
}

/// Store a message. Returns false only when it was already stored (a duplicate);
/// a database error counts as "new" so the message is still shown.
fn persist(jid: &str, name: &str, m: &Msg) -> bool {
    if let (Some(rec), Some(id)) = (&m.media, &m.id) {
        if let Err(e) = store::put_media(jid, id, &rec.kind, &rec.meta, rec.thumb.as_deref()) {
            log_line(&format!("db: put_media failed: {e}"));
        }
    }
    match store::add_message(jid, name, &to_stored(m)) {
        Ok(inserted) => inserted,
        Err(e) => {
            log_line(&format!("db: add_message failed: {e}"));
            true
        }
    }
}

/// Delivery state of one of our own messages: 0 delivered/stored, 1 still sending, 2 failed.
fn send_state(jid: &str, ts: i64, text: &str) -> u8 {
    let key = (jid.to_string(), ts);
    if FAILED.with(|f| f.borrow().get(&key).is_some_and(|t| t == text)) {
        2
    } else if PENDING.with(|p| p.borrow().get(&key).is_some_and(|t| t == text)) {
        1
    } else {
        0
    }
}

/// Reply and forward markers of a received message: (id of the quoted message, preview of its text, forwarded).
fn quote_info(m: &wa::Message) -> (Option<String>, Option<String>, bool) {
    let base = m.get_base_message();
    let ctx = base
        .extended_text_message
        .as_option()
        .and_then(|e| e.context_info.as_option())
        .or_else(|| base.image_message.as_option().and_then(|e| e.context_info.as_option()))
        .or_else(|| base.video_message.as_option().and_then(|e| e.context_info.as_option()))
        .or_else(|| base.document_message.as_option().and_then(|e| e.context_info.as_option()))
        .or_else(|| base.audio_message.as_option().and_then(|e| e.context_info.as_option()));
    let Some(ctx) = ctx else { return (None, None, false) };
    let quoted = ctx.quoted_message.as_option().and_then(describe_message);
    (ctx.stanza_id.clone().filter(|_| quoted.is_some() || ctx.stanza_id.is_some()), quoted, ctx.is_forwarded.unwrap_or(false))
}

/// True for the "[Photo]" style stand-ins `describe_message` creates for media: forwarding one
/// would send that literal text instead of the media, so it is refused.
fn is_media_placeholder(text: &str) -> bool {
    ["[Photo]", "[Video]", "[Voice message]", "[Audio]", "[Document]", "[Sticker]", "[Contact]", "[Location]", "[Poll]"]
        .iter()
        .any(|p| text.starts_with(p))
}

/// "👍 2  ❤" style summary of the reactions to one message.
fn reaction_summary(all: &[(String, String, String)], id: Option<&str>) -> String {
    let Some(id) = id else { return String::new() };
    let mut counts: Vec<(&str, usize)> = Vec::new();
    for (_, _, e) in all.iter().filter(|(m, _, _)| m == id) {
        match counts.iter_mut().find(|(x, _)| x == e) {
            Some(c) => c.1 += 1,
            None => counts.push((e, 1)),
        }
    }
    counts.iter().map(|(e, n)| if *n > 1 { format!("{e} {n}") } else { e.to_string() }).collect::<Vec<_>>().join("  ")
}

/// The emoji we reacted with ("me" is our own reactor id), or "".
fn my_reaction(all: &[(String, String, String)], id: Option<&str>) -> String {
    id.and_then(|id| all.iter().find(|(m, r, _)| m == id && r == "me").map(|(_, _, e)| e.clone())).unwrap_or_default()
}

/// Plain-text stand-in for a message that has no text body, so media is not silently dropped.
/// Returns None for protocol traffic that is not a chat message (reactions, revokes, key shares).
fn describe_message(m: &wa::Message) -> Option<String> {
    let base = m.get_base_message();
    if let Some(t) = m.text_content() {
        return Some(t.to_string());
    }
    let with_caption = |label: &str| match m.get_caption() {
        Some(c) if !c.is_empty() => format!("[{label}] {c}"),
        _ => format!("[{label}]"),
    };
    if base.image_message.as_option().is_some() {
        return Some(with_caption("Photo"));
    }
    if base.video_message.as_option().is_some() {
        return Some(with_caption("Video"));
    }
    if let Some(a) = base.audio_message.as_option() {
        return Some(if a.ptt == Some(true) { "[Voice message]".into() } else { "[Audio]".into() });
    }
    if let Some(d) = base.document_message.as_option() {
        return Some(match d.file_name.as_deref() {
            Some(n) if !n.is_empty() => format!("[Document] {n}"),
            _ => with_caption("Document"),
        });
    }
    if base.sticker_message.as_option().is_some() {
        return Some("[Sticker]".into());
    }
    if base.contact_message.as_option().is_some() || base.contacts_array_message.as_option().is_some() {
        return Some("[Contact]".into());
    }
    if base.location_message.as_option().is_some() || base.live_location_message.as_option().is_some() {
        return Some("[Location]".into());
    }
    if base.poll_creation_message.as_option().is_some() {
        return Some("[Poll]".into());
    }
    None
}

/// Rebuild the in-memory chat list from the database. Only the selected chat
/// gets its message page loaded; every other chat holds just its preview line.
fn reload_all() {
    let chats = match store::load_chats() {
        Ok(c) => c,
        Err(e) => {
            log_line(&format!("db: load_chats failed: {e}"));
            return;
        }
    };
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        let selected = s.selected.clone();
        // The open chat keeps as many messages as are already shown (older pages the user scrolled to).
        let (shown, was_exhausted) = selected
            .as_deref()
            .and_then(|j| s.chats.iter().find(|c| c.jid == j && c.loaded))
            .map(|c| (c.msgs.iter().filter(|m| m.id.is_some()).count(), c.exhausted))
            .unwrap_or((0, false));
        s.chats = chats
            .into_iter()
            .map(|c| {
                let is_sel = selected.as_deref() == Some(c.jid.as_str());
                let name = if c.name.is_empty() { short_id(&c.jid) } else { c.name };
                let msgs: Vec<Msg> = if is_sel {
                    {
                        let mut v: Vec<Msg> = store::recent_messages(&c.jid, shown.max(PAGE_SIZE)).unwrap_or_default().into_iter().map(from_stored).collect();
                        attach_media(&c.jid, &mut v);
                        v
                    }
                } else if c.last_text.is_empty() {
                    vec![]
                } else {
                    vec![Msg { text: c.last_text, mine: c.last_mine, ts: c.last_ts, sender: String::new(), id: None, ..Default::default() }]
                };
                Chat { jid: c.jid, name, unread: c.unread, loaded: is_sel, exhausted: is_sel && was_exhausted, msgs, pinned: c.pinned, archived: c.archived, locked: c.locked, mute_until: c.mute_until, favorite: c.favorite, marked_unread: c.marked_unread }
            })
            .collect();
        // Messages still sending, or that failed, exist only in memory: put them back.
        let unsent: Vec<(String, i64, String)> = PENDING
            .with(|p| p.borrow().iter().map(|((j, t), x)| (j.clone(), *t, x.clone())).collect::<Vec<_>>())
            .into_iter()
            .chain(FAILED.with(|f| f.borrow().iter().map(|((j, t), x)| (j.clone(), *t, x.clone())).collect::<Vec<_>>()))
            .collect();
        for (jid, ts, text) in unsent {
            let jid = canon_jid(&jid);
            if let Some(c) = s.chats.iter_mut().find(|c| c.jid == jid && c.loaded) {
                if !c.msgs.iter().any(|m| m.mine && m.ts == ts && m.text == text) {
                    c.msgs.push(Msg { text, mine: true, ts, sender: String::new(), id: None, ..Default::default() });
                    c.msgs.sort_by_key(|m| m.ts); // stable: keeps arrival order within one second
                }
            }
        }
    });
}

/// Store conversations from a history sync (idempotent) and refresh the list.
fn merge_history(convs: Vec<(String, String, Vec<Msg>)>) {
    let batch: Vec<(String, String, Vec<store::StoredMsg>)> = convs
        .iter()
        .map(|(j, n, ms)| (canon_jid(j), n.clone(), ms.iter().map(to_stored).collect()))
        .collect();
    match store::add_batch(&batch) {
        Ok(n) => log_line(&format!("history sync: {n} new messages stored")),
        Err(e) => log_line(&format!("db: add_batch failed: {e}")),
    }
    for (j, _, ms) in &convs {
        let jid = canon_jid(j);
        for m in ms {
            if let (Some(rec), Some(id)) = (&m.media, &m.id) {
                let _ = store::put_media(&jid, id, &rec.kind, &rec.meta, rec.thumb.as_deref());
            }
        }
    }
    reload_all();
}

/// Open the database, import the legacy flat file once, and load the chat list.
fn load_history() {
    if let Err(e) = store::open(&db_path()) {
        log_line(&format!("db: open failed: {e}"));
        return;
    }
    // Known phone<->LID pairs: fold duplicate chats before the list is first built.
    match store::load_aliases() {
        Ok(map) => ALIASES.with(|a| *a.borrow_mut() = map),
        Err(e) => log_line(&format!("db: load_aliases failed: {e}")),
    }
    // Seed from the protocol library's phone<->LID table, then fold duplicates.
    match store::import_session_aliases(&data_dir().join("session.db")) {
        Ok(n) if n > 0 => {
            log_line(&format!("seeded {n} phone/LID aliases from the session database"));
            if let Ok(map) = store::load_aliases() {
                ALIASES.with(|a| *a.borrow_mut() = map);
            }
        }
        Ok(_) => {}
        Err(e) => log_line(&format!("db: session alias import failed: {e}")),
    }
    match store::merge_alias_chats() {
        Ok(n) if n > 0 => log_line(&format!("merged {n} duplicate phone/LID chats at startup")),
        Ok(_) => {}
        Err(e) => log_line(&format!("db: merge_alias_chats failed: {e}")),
    }
    // Sends that failed in an earlier run are still "Not sent"; they must not vanish on restart.
    match store::load_failed() {
        Ok(list) => {
            for fl in list {
                if let Some((id, sender_jid, text)) = fl.reply {
                    REPLIES.with(|r| r.borrow_mut().insert((fl.jid.clone(), fl.ts), ReplyTo { id, sender_jid, text }));
                }
                if fl.forwarded {
                    FORWARDS.with(|f| f.borrow_mut().insert((fl.jid.clone(), fl.ts)));
                }
                FAILED.with(|f| f.borrow_mut().insert((fl.jid, fl.ts), fl.text));
            }
        }
        Err(e) => log_line(&format!("db: load_failed failed: {e}")),
    }
    let legacy = data_dir().join("history.tsv");
    if legacy.exists() {
        match store::import_legacy_tsv(&legacy) {
            Ok(n) => log_line(&format!("imported {n} messages from legacy history.tsv")),
            Err(e) => log_line(&format!("db: legacy import failed: {e}")),
        }
    }
    reload_all();
}

/// Mark a chat as the open one: load its message page and clear unread.
fn select_chat(jid: &str) {
    // A search result or list entry may still carry a phone-number id that was merged into a LID chat.
    let jid = canon_jid(jid);
    let jid = jid.as_str();
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        s.selected = Some(jid.to_string());
        if let Some(c) = s.chats.iter_mut().find(|c| c.jid == jid) {
            if !c.loaded {
                c.msgs = store::recent_messages(jid, PAGE_SIZE).unwrap_or_default().into_iter().map(from_stored).collect();
                attach_media(jid, &mut c.msgs);
                c.loaded = true;
            }
            auto_download_stickers(jid, &c.msgs);
            if c.unread != 0 {
                let ids = unread_receipt_targets(&c.msgs, c.unread as usize);
                send_read_receipts(jid, ids);
                c.unread = 0;
                let _ = store::set_unread(jid, 0);
            }
        }
    });
}

fn lock_code_path() -> std::path::PathBuf {
    data_dir().join("lockcode")
}

/// Slow, salted hash of the locked-chats code (a few thousand rounds of SHA-256).
fn hash_lock_code(salt: &[u8], code: &str) -> Vec<u8> {
    use sha2::{Digest, Sha256};
    let mut d = Sha256::new().chain_update(salt).chain_update(code.as_bytes()).finalize();
    for _ in 0..20_000 {
        d = Sha256::new().chain_update(d).chain_update(salt).finalize();
    }
    d.to_vec()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    (s.len() % 2 == 0).then(|| ())?;
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect()
}

fn lock_code_is_set() -> bool {
    lock_code_path().exists()
}

/// Save the code (only its salted hash is written). The salt comes from the OS-seeded hasher.
fn set_lock_code(code: &str) -> std::io::Result<()> {
    use std::hash::{BuildHasher, Hasher};
    let mut salt = Vec::new();
    for _ in 0..2 {
        salt.extend_from_slice(&std::collections::hash_map::RandomState::new().build_hasher().finish().to_le_bytes());
    }
    std::fs::write(lock_code_path(), format!("{}:{}", hex(&salt), hex(&hash_lock_code(&salt, code))))
}

fn verify_lock_code(code: &str) -> bool {
    let Ok(text) = std::fs::read_to_string(lock_code_path()) else { return false };
    let Some((salt, want)) = text.trim().split_once(':') else { return false };
    let (Some(salt), Some(want)) = (unhex(salt), unhex(want)) else { return false };
    let got = hash_lock_code(&salt, code);
    got.len() == want.len() && got.iter().zip(&want).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0 // constant time
}

/// Windows toast for a new message. Not shown for muted, archived or locked chats, nor for the chat the
/// user is looking at. Text goes to PowerShell through environment variables, never through the command line.
fn notify_incoming(ui: &MainWindow, chat: &str, sender: &str, text: &str) {
    use std::sync::atomic::{AtomicI64, Ordering};
    use std::os::windows::process::CommandExt;
    static LAST: AtomicI64 = AtomicI64::new(0);
    if std::env::var("WHATNODE_NOTIFY").as_deref() == Ok("0") || NOTIFY_OFF.load(Ordering::Relaxed) {
        return;
    }
    let now_ms = chrono::Local::now().timestamp_millis();
    let Some((name, hidden, selected)) = STATE.with(|s| {
        let s = s.borrow();
        s.chats.iter().find(|c| c.jid == chat).map(|c| (c.name.clone(), c.locked || c.archived || c.mute_until == -1 || c.mute_until > now_ms, s.selected.as_deref() == Some(chat)))
    }) else {
        return;
    };
    if hidden || (selected && !ui.window().is_minimized()) {
        return;
    }
    let now = chrono::Local::now().timestamp();
    if now - LAST.swap(now, Ordering::Relaxed) < 3 {
        return;
    }
    let title = if name.is_empty() { "WhatNode".to_string() } else { name };
    let body: String = if sender.is_empty() { text.to_string() } else { format!("{sender}: {text}") }.chars().take(140).collect();
    const SCRIPT: &str = "[void][Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType=WindowsRuntime];\
$x=[Windows.UI.Notifications.ToastNotificationManager]::GetTemplateContent([Windows.UI.Notifications.ToastTemplateType]::ToastText02);\
$n=$x.GetElementsByTagName('text');[void]$n.Item(0).AppendChild($x.CreateTextNode($env:WN_TITLE));[void]$n.Item(1).AppendChild($x.CreateTextNode($env:WN_BODY));\
[Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\\WindowsPowerShell\\v1.0\\powershell.exe').Show([Windows.UI.Notifications.ToastNotification]::new($x))";
    let _ = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", SCRIPT])
        .env("WN_TITLE", title)
        .env("WN_BODY", body)
        .creation_flags(0x0800_0000)
        .spawn();
}

static NOTIFY_OFF: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn app_lock_path() -> std::path::PathBuf {
    data_dir().join("applock")
}

/// The start-up lock is on only if the marker exists AND a code is set (so a missing code can never lock you out).
fn app_lock_enabled() -> bool {
    app_lock_path().exists() && lock_code_is_set()
}

thread_local! {
    static UNLOCK_FAILS: RefCell<(u32, Option<std::time::Instant>)> = const { RefCell::new((0, None)) };
}

/// Check the code for the start-up lock; after 5 wrong tries further tries are refused for 30 s.
fn try_unlock(code: &str) -> Result<bool, u64> {
    let wait = UNLOCK_FAILS.with(|f| {
        let f = f.borrow();
        match f.1 {
            Some(t) if f.0 >= 5 && t.elapsed().as_secs() < 30 => Some(30 - t.elapsed().as_secs()),
            _ => None,
        }
    });
    if let Some(w) = wait {
        return Err(w);
    }
    let ok = verify_lock_code(code);
    UNLOCK_FAILS.with(|f| {
        let mut f = f.borrow_mut();
        if ok {
            *f = (0, None);
        } else {
            if f.0 >= 5 {
                f.0 = 0;
            }
            f.0 += 1;
            f.1 = Some(std::time::Instant::now());
        }
    });
    Ok(ok)
}

/// Leaving the locked chats: close the open chat if it is a locked one.
fn relock(w: &slint::Weak<MainWindow>) {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        let locked_open = s.selected.as_deref().is_some_and(|j| s.chats.iter().any(|c| c.jid == j && c.locked));
        if locked_open {
            s.selected = None;
        }
    });
    if let Some(ui) = w.upgrade() {
        ui.set_selected_jid("".into());
        refresh(&ui);
    }
}

/// Scrolled to the top of the open chat: show the next page of older messages (if there is one).
fn load_older(w: &slint::Weak<MainWindow>) {
    let found = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let sel = s.selected.clone()?;
        let c = s.chats.iter_mut().find(|c| c.jid == sel && c.loaded)?;
        if c.exhausted {
            return None;
        }
        let (ts, id) = c.msgs.iter().find(|m| m.ts > 0).map(|m| (m.ts, m.id.clone()))?;
        let older = store::older_messages(&sel, ts, id.as_deref(), PAGE_SIZE).unwrap_or_default();
        if older.len() < PAGE_SIZE {
            c.exhausted = true;
        }
        let mut older: Vec<Msg> = older.into_iter().map(from_stored).collect();
        attach_media(&sel, &mut older);
        let n = older.len();
        c.msgs.splice(0..0, older);
        Some(n)
    });
    if let (Some(n), Some(ui)) = (found, w.upgrade()) {
        log_line(&format!("Loaded {n} older messages"));
        refresh(&ui);
    }
}

/// The newest `unread` incoming messages that have a WhatsApp id, as (author, id) pairs.
fn unread_receipt_targets(msgs: &[Msg], unread: usize) -> Vec<(Option<String>, String)> {
    msgs.iter()
        .rev()
        .filter(|m| !m.mine && !m.deleted)
        .take(unread)
        .filter_map(|m| m.id.clone().map(|id| (m.sender_jid.clone(), id)))
        .collect()
}

/// Tell the senders their messages were read (blue ticks). Background, best effort: a failure is only
/// logged, local state never depends on it. The library itself skips this if the account disabled
/// read receipts.
fn send_read_receipts(chat_jid: &str, targets: Vec<(Option<String>, String)>) {
    if targets.is_empty() {
        return;
    }
    let (Some(client), Some(rt)) = (current_client(), RT.get()) else { return };
    let chat_jid = chat_jid.to_string();
    rt.spawn(async move {
        let Ok(chat) = chat_jid.parse::<Jid>() else { return };
        let is_group = chat_jid.ends_with("@g.us");
        let mut by_sender: Vec<(Option<Jid>, Vec<String>)> = Vec::new();
        for (author, id) in targets {
            let sender = if is_group { author.and_then(|a| a.parse::<Jid>().ok()) } else { None };
            match by_sender.iter_mut().find(|(s, _)| *s == sender) {
                Some((_, ids)) => ids.push(id),
                None => by_sender.push((sender, vec![id])),
            }
        }
        for (sender, ids) in by_sender {
            let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
            match client.mark_as_read(&chat, sender.as_ref(), &refs).await {
                Ok(()) => log_line(&format!("Read receipt: ok ({} msg)", refs.len())),
                Err(e) => log_line(&format!("Read receipt failed: {e}")),
            }
        }
    });
}

#[derive(Default)]
struct Chat {
    /// Every stored message has been loaded (scrolling up finds nothing older).
    exhausted: bool,
    pinned: bool,
    archived: bool,
    locked: bool,
    mute_until: i64,
    favorite: bool,
    marked_unread: bool,
    jid: String,
    name: String,
    unread: i32,
    /// False while `msgs` holds only a preview line (page not yet loaded from the database).
    loaded: bool,
    msgs: Vec<Msg>,
}

#[derive(Default)]
struct State {
    chats: Vec<Chat>,
    selected: Option<String>,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
    static GROUP_NAMES: RefCell<std::collections::HashMap<String, String>> = RefCell::new(Default::default());
}

thread_local! {
    /// Phone-number user -> LID user, for folding both addresses of a person into one chat.
    static ALIASES: RefCell<std::collections::HashMap<String, String>> = RefCell::new(Default::default());
    /// Outgoing messages (chat, timestamp) still waiting for the server's answer.
    /// Value is the message text, so an unsent message survives a chat-list reload.
    static PENDING: RefCell<std::collections::HashMap<(String, i64), String>> = RefCell::new(Default::default());
    /// Outgoing messages the server rejected; shown as "NOT SENT" and never stored as delivered.
    static FAILED: RefCell<std::collections::HashMap<(String, i64), String>> = RefCell::new(Default::default());
    /// Pending or failed messages that are forwards, so a retry is still a forward.
    static FORWARDS: RefCell<std::collections::HashSet<(String, i64)>> = RefCell::new(Default::default());
    /// Reply target of a pending or failed message, so a retry is still a reply.
    static REPLIES: RefCell<std::collections::HashMap<(String, i64), ReplyTo>> = RefCell::new(Default::default());
}

/// Map a phone-number chat id to its LID chat id once the alias is known.
fn canon_jid(jid: &str) -> String {
    if let Some(rest) = jid.strip_suffix("@s.whatsapp.net") {
        let user = rest.split(':').next().unwrap_or(rest);
        if let Some(lid) = ALIASES.with(|a| a.borrow().get(user).cloned()) {
            return format!("{lid}@lid");
        }
    }
    jid.to_string()
}

fn user_of(jid: &str) -> String {
    let u = jid.split('@').next().unwrap_or(jid);
    u.split(':').next().unwrap_or(u).to_string()
}

/// Record (phone user, LID user) pairs and fold any duplicate chats together.
/// UI thread only. Returns true when the chat list changed.
fn learn_aliases(pairs: Vec<(String, String)>) -> bool {
    let pairs: Vec<(String, String)> = pairs.into_iter().filter(|(p, l)| !p.is_empty() && !l.is_empty()).collect();
    if pairs.is_empty() {
        return false;
    }
    let changed = store::add_aliases(&pairs).unwrap_or_else(|e| {
        log_line(&format!("db: add_aliases failed: {e}"));
        0
    });
    ALIASES.with(|a| {
        let mut a = a.borrow_mut();
        for (p, l) in pairs {
            a.insert(p, l);
        }
    });
    if changed == 0 {
        return false;
    }
    apply_alias_merge()
}

/// Fold duplicate phone/LID chats in the database, then rebuild the in-memory list.
fn apply_alias_merge() -> bool {
    let merged = store::merge_alias_chats().unwrap_or_else(|e| {
        log_line(&format!("db: merge_alias_chats failed: {e}"));
        0
    });
    if merged > 0 {
        log_line(&format!("merged {merged} duplicate phone/LID chats"));
        STATE.with(|s| {
            let mut s = s.borrow_mut();
            if let Some(sel) = s.selected.clone() {
                s.selected = Some(canon_jid(&sel));
            }
        });
        reload_all();
    }
    merged > 0
}

/// Import the protocol library's phone<->LID pairs (see `store::import_session_aliases`)
/// and merge any duplicate chats they reveal. UI thread only.
fn sync_aliases_from_session() -> bool {
    let changed = store::import_session_aliases(&data_dir().join("session.db")).unwrap_or_else(|e| {
        log_line(&format!("db: session alias import failed: {e}"));
        0
    });
    if changed == 0 {
        return false;
    }
    match store::load_aliases() {
        Ok(map) => ALIASES.with(|a| *a.borrow_mut() = map),
        Err(e) => log_line(&format!("db: load_aliases failed: {e}")),
    }
    apply_alias_merge()
}

/// Report the outcome of a send back to the UI thread: store it on success (with the id the
/// server acknowledged), keep it as "Not sent" - durably - on failure.
fn report_send(w: &slint::Weak<MainWindow>, jid: String, text: String, ts: i64, result: Result<String, ()>) {
    let w = w.clone();
    let _ = slint::invoke_from_event_loop(move || {
        PENDING.with(|p| p.borrow_mut().remove(&(jid.clone(), ts)));
        let reply = REPLIES.with(|r| r.borrow().get(&(jid.clone(), ts)).cloned());
        let forwarded = FORWARDS.with(|f| f.borrow().contains(&(jid.clone(), ts)));
        match result {
            Ok(id) => {
                REPLIES.with(|r| r.borrow_mut().remove(&(jid.clone(), ts)));
                FORWARDS.with(|f| f.borrow_mut().remove(&(jid.clone(), ts)));
                persist(
                    &jid,
                    "",
                    &Msg {
                        text: text.clone(),
                        mine: true,
                        ts,
                        id: Some(id.clone()),
                        reply_id: reply.as_ref().map(|r| r.id.clone()),
                        reply_text: reply.as_ref().map(|r| r.text.clone()),
                        forwarded,
                        ..Default::default()
                    },
                );
                // The bubble on screen gets its id now, so it can be replied to straight away.
                STATE.with(|s| {
                    if let Some(c) = s.borrow_mut().chats.iter_mut().find(|c| c.jid == jid) {
                        if let Some(m) = c.msgs.iter_mut().find(|m| m.mine && m.ts == ts && m.id.is_none() && m.text == text) {
                            m.id = Some(id);
                        }
                    }
                });
            }
            Err(()) => {
                let f = store::Failed {
                    jid: jid.clone(),
                    ts,
                    text: text.clone(),
                    reply: reply.map(|r| (r.id, r.sender_jid, r.text)),
                    forwarded,
                };
                if let Err(e) = store::add_failed(&f) {
                    log_line(&format!("db: add_failed failed: {e}"));
                }
                FAILED.with(|f| f.borrow_mut().insert((jid, ts), text));
            }
        }
        if let Some(ui) = w.upgrade() {
            refresh(&ui);
        }
    });
}

static LAST_GROUP_FETCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static PIC_TX: std::sync::OnceLock<tokio::sync::mpsc::UnboundedSender<String>> = std::sync::OnceLock::new();

thread_local! {
    static AVATARS: RefCell<std::collections::HashMap<String, Option<Image>>> = RefCell::new(Default::default());
    static PIC_REQUESTED: RefCell<std::collections::HashSet<String>> = RefCell::new(Default::default());
}

fn data_dir() -> std::path::PathBuf {
    let d = std::env::var("APPDATA").map(|p| format!("{p}\\WhatsRust")).unwrap_or(".".into());
    std::path::PathBuf::from(d)
}

/// Restrict the data folder (session keys, messages, media) to the current Windows user only.
/// Runs once; the marker file records that it was applied.
fn lock_down_data_dir() {
    let dir = data_dir();
    let marker = dir.join(".acl_done");
    if std::fs::create_dir_all(&dir).is_err() || marker.exists() {
        return;
    }
    let Ok(user) = std::env::var("USERNAME") else { return };
    let ok = std::process::Command::new("icacls")
        .arg(&dir)
        .args(["/inheritance:r", "/grant:r"])
        .arg(format!("{user}:(OI)(CI)F"))
        .args(["/T", "/C", "/Q"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    // Windows EFS: transparent per-user encryption at rest (needs NTFS, not available on Home editions).
    // Best effort; files created later in the folder inherit it.
    let _ = std::process::Command::new("cipher")
        .arg("/e")
        .arg("/s:".to_string() + &dir.to_string_lossy())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    if ok {
        let _ = std::fs::write(&marker, b"1");
    }
}

fn pic_path(jid: &str) -> std::path::PathBuf {
    let safe: String = jid.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
    let dir = data_dir().join("pics");
    let _ = std::fs::create_dir_all(&dir);
    dir.join(format!("{safe}.jpg"))
}

/// Hide phone numbers and other long ids in log text: every run of 7 or more digits keeps only its last 2,
/// so a log pasted into a bug report does not reveal who the user talks to.
fn redact_digits(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i].is_ascii_digit() {
            let start = i;
            while i < chars.len() && chars[i].is_ascii_digit() {
                i += 1;
            }
            let run = &chars[start..i];
            if run.len() >= 7 {
                out.push_str(&"*".repeat(run.len() - 2));
                out.extend(&run[run.len() - 2..]);
            } else {
                out.extend(run);
            }
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

fn log_line(msg: &str) {
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(data_dir().join("app.log")) {
        let _ = writeln!(f, "[{}] {}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"), redact_digits(msg));
    }
}

static TOAST_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Show a red banner in the chat header for a few seconds. Safe from any thread.
/// Uses the UI event loop's timer (no thread per toast); an older toast's timer
/// can no longer clear a newer one because only the latest generation may clear it.
fn show_toast(w: &slint::Weak<MainWindow>, text: String) {
    use std::sync::atomic::Ordering;
    let generation = TOAST_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    let w = w.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = w.upgrade() {
            ui.set_toast(text.into());
        }
        slint::Timer::single_shot(std::time::Duration::from_secs(8), move || {
            if TOAST_GEN.load(Ordering::SeqCst) == generation {
                if let Some(ui) = w.upgrade() {
                    ui.set_toast("".into());
                }
            }
        });
    });
}

/// Cached avatar image for a chat, loaded from the on-disk picture cache.
/// Also queues a one-time download when no picture is cached yet.
fn avatar_for(jid: &str) -> Option<Image> {
    if let Some(hit) = AVATARS.with(|a| a.borrow().get(jid).cloned()) {
        return hit;
    }
    let path = pic_path(jid);
    let img = if path.exists() { Image::load_from_path(&path).ok() } else { None };
    if img.is_none() {
        let first = PIC_REQUESTED.with(|r| r.borrow_mut().insert(jid.to_string()));
        if first {
            if let Some(tx) = PIC_TX.get() { let _ = tx.send(jid.to_string()); }
        }
    }
    AVATARS.with(|a| a.borrow_mut().insert(jid.to_string(), img.clone()));
    img
}

/// `user@server` of an author address, without the device suffix (`user:5@lid` -> `user@lid`).
fn person_address(jid: &str) -> Option<String> {
    let (user, server) = jid.split_once('@')?;
    let user = user.split(':').next()?;
    (!user.is_empty() && !server.is_empty()).then(|| format!("{user}@{server}"))
}

fn initial_of(name: &str) -> String {
    name.chars().find(|c| c.is_alphanumeric()).map(|c| c.to_uppercase().to_string()).unwrap_or_else(|| "#".into())
}

async fn pic_worker(mut rx: tokio::sync::mpsc::UnboundedReceiver<String>, w: slint::Weak<MainWindow>) {
    use std::time::Duration;
    while let Some(jid_s) = rx.recv().await {
        let path = pic_path(&jid_s);
        let none_marker = path.with_extension("none");
        if path.exists() || none_marker.exists() { continue; }
        let client = loop {
            let c = CLIENT.lock().unwrap().clone();
            if let Some(c) = c { break c; }
            tokio::time::sleep(Duration::from_millis(500)).await;
        };
        let Ok(jid) = jid_s.parse::<Jid>() else { continue };
        let target = if jid_s.ends_with("@g.us") { ProfilePictureTarget::Group(&jid) } else { ProfilePictureTarget::Contact(&jid) };
        let res = client.pictures().lookup(ProfilePictureRequest::new(target, ProfilePictureType::Preview)).await;
        match res {
            Ok(lookup) => {
                if let Some(pic) = lookup.found() {
                    let url = pic.url.clone();
                    if !url.starts_with("https://") { continue; }
                    let bytes = tokio::task::spawn_blocking(move || -> Option<Vec<u8>> {
                        let mut r = ureq::get(&url).call().ok()?;
                        r.body_mut().read_to_vec().ok()
                    })
                    .await
                    .ok()
                    .flatten();
                    if let Some(b) = bytes {
                        if std::fs::write(&path, b).is_ok() {
                            let (w2, j2) = (w.clone(), jid_s.clone());
                            let _ = slint::invoke_from_event_loop(move || {
                                AVATARS.with(|a| { a.borrow_mut().remove(&j2); });
                                if let Some(ui) = w2.upgrade() { refresh(&ui); }
                            });
                        }
                    }
                } else {
                    let _ = std::fs::write(&none_marker, b"");
                }
            }
            Err(e) => {
                log_line(&format!("picture lookup failed for {jid_s}: {e}"));
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

fn short_id(jid: &str) -> String {
    let n = jid.split('@').next().unwrap_or(jid);
    if jid.ends_with("@s.whatsapp.net") { format!("+{n}") } else { n.to_string() }
}

/// Fetch the names of all groups we are in and apply them (rate limited).
async fn fetch_group_names(client: Arc<Client>, w: slint::Weak<MainWindow>, force: bool) {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let last = LAST_GROUP_FETCH.load(std::sync::atomic::Ordering::Relaxed);
    if !force && now.saturating_sub(last) < 30 { return; }
    LAST_GROUP_FETCH.store(now, std::sync::atomic::Ordering::Relaxed);
    match client.groups().list_participating().await {
        Ok(list) => {
            let pairs: Vec<(String, String)> = list
                .into_iter()
                .filter_map(|g| g.subject.map(|s| (g.id.to_string(), s)))
                .collect();
            let _ = slint::invoke_from_event_loop(move || {
                GROUP_NAMES.with(|n| {
                    let mut n = n.borrow_mut();
                    for (j, s) in &pairs { n.insert(j.clone(), s.clone()); }
                });
                STATE.with(|s| {
                    for c in s.borrow_mut().chats.iter_mut() {
                        if let Some((_, name)) = pairs.iter().find(|(j, _)| *j == c.jid) {
                            if c.name != *name {
                                c.name = name.clone();
                                let _ = store::rename_chat(&c.jid, name);
                            }
                        }
                    }
                });
                if let Some(ui) = w.upgrade() { refresh(&ui); }
            });
        }
        Err(e) => eprintln!("group list failed: {e}"),
    }
}

/// Root cause of the "group send 400 bad-request": on a cold start the library fetches pre-keys
/// for group members it has no session with using phone-number addressing, which the server
/// rejects for LID-migrated accounts (verified live: LID-form fetches succeed, PN-form return 400).
/// Establishing the sessions ourselves through LID device addresses avoids the broken path.
async fn warm_group_sessions(client: &Client, group: &Jid) -> Result<usize, String> {
    let meta = client.groups().fetch_metadata(group).await.map_err(|e| e.to_string())?;
    let mut n = 0;
    for p in &meta.participants {
        let devs = client.signal().get_user_devices(std::slice::from_ref(&p.jid)).await.map_err(|e| e.to_string())?;
        client.signal().assert_sessions(&devs).await.map_err(|e| e.to_string())?;
        n += devs.len();
    }
    Ok(n)
}

/// Quote context for a reply: id, author and a text copy of the quoted message.
fn quote_context(client: &Client, chat: &Jid, r: &ReplyTo) -> Result<wa::ContextInfo, String> {
    let author: Jid = match &r.sender_jid {
        Some(j) => j.parse().map_err(|e| format!("bad sender address {j}: {e}"))?,
        // Our own message: the address form must match the chat's addressing mode.
        None => {
            let lid_mode = chat.to_string().ends_with("@lid") || chat.to_string().ends_with("@g.us");
            let own = if lid_mode { client.lid().or_else(|| client.pn()) } else { client.pn().or_else(|| client.lid()) };
            own.ok_or("not logged in")?.to_non_ad()
        }
    };
    Ok(whatsapp_rust::wacore::proto_helpers::build_quote_context_with_info(r.id.clone(), &author, chat, chat, &wa::Message::text(r.text.clone())))
}

/// Send one text message. A real failure is returned as-is (never reported as delivered).
/// A group "bad-request" gets exactly one retry after the sessions have been established.
async fn send_text(client: &Client, to: &Jid, text: &str, reply: Option<&ReplyTo>, forwarded: bool) -> Result<String, String> {
    use std::time::Duration;
    async fn once(client: &Client, to: &Jid, text: &str, reply: Option<&ReplyTo>, forwarded: bool) -> Result<String, String> {
        let message = match reply {
            Some(r) => wa::Message::text_with_context(text.to_string(), quote_context(client, to, r)?),
            None if forwarded => {
                let mut ctx = wa::ContextInfo::default();
                ctx.is_forwarded = Some(true);
                ctx.forwarding_score = Some(1);
                wa::Message::text_with_context(text.to_string(), ctx)
            }
            None => wa::Message::text(text.to_string()),
        };
        match tokio::time::timeout(Duration::from_secs(60), client.send_message(to.clone(), message)).await {
            Ok(Ok(r)) => Ok(r.message_id.to_string()),
            Ok(Err(e)) => Err(e.to_string()),
            Err(_) => Err("timed out after 60 s - delivery unconfirmed".into()),
        }
    }
    match once(client, to, text, reply, forwarded).await {
        Err(e) if to.to_string().ends_with("@g.us") && e.contains("bad-request") => {
            log_line(&format!("send to {to} got {e}; establishing member sessions and retrying once"));
            match warm_group_sessions(client, to).await {
                Ok(n) => log_line(&format!("group sessions ready for {n} devices")),
                Err(e2) => log_line(&format!("group session warm-up failed: {e2}")),
            }
            once(client, to, text, reply, forwarded).await
        }
        r => r,
    }
}

/// Show a message as "Sending…" in the open chat and hand it to the network task.
/// Local timestamps are made unique per chat so two sends in one second never share a key.
fn begin_send(ui: &MainWindow, tx: &tokio::sync::mpsc::UnboundedSender<Outgoing>, text: String, reply: Option<ReplyTo>, forwarded: bool) {
    let jid = ui.get_selected_jid().to_string();
    begin_send_to(ui, tx, jid, text, reply, forwarded);
}

fn begin_send_to(ui: &MainWindow, tx: &tokio::sync::mpsc::UnboundedSender<Outgoing>, jid: String, text: String, reply: Option<ReplyTo>, forwarded: bool) {
    if jid.is_empty() {
        return;
    }
    let mut ts = chrono::Local::now().timestamp();
    let taken = |ts: i64| {
        PENDING.with(|p| p.borrow().contains_key(&(jid.clone(), ts))) || FAILED.with(|f| f.borrow().contains_key(&(jid.clone(), ts)))
    };
    while taken(ts) {
        ts += 1;
    }
    let msg = Msg {
        text: text.clone(),
        mine: true,
        ts,
        reply_id: reply.as_ref().map(|r| r.id.clone()),
        reply_text: reply.as_ref().map(|r| r.text.clone()),
        forwarded,
        ..Default::default()
    };
    STATE.with(|s| apply(&mut s.borrow_mut(), jid.clone(), String::new(), msg, false));
    if forwarded {
        FORWARDS.with(|f| f.borrow_mut().insert((jid.clone(), ts)));
    }
    PENDING.with(|p| p.borrow_mut().insert((jid.clone(), ts), text.clone()));
    if let Some(r) = &reply {
        REPLIES.with(|m| m.borrow_mut().insert((jid.clone(), ts), r.clone()));
    }
    refresh(ui);
    let _ = tx.send(Outgoing { jid, text, ts, reply, forwarded });
}

/// Send an edit of one of our own messages. The stored text only changes after the server accepts it.
fn start_edit(ui: &MainWindow, w: &slint::Weak<MainWindow>, jid: &str, id: &str, new_text: String) {
    let new_text = new_text.trim_end().to_string();
    let Some(client) = current_client() else { return show_toast(w, "Edit failed: not connected".into()) };
    let msg = match store::get_message(jid, id) {
        Ok(Some(m)) if m.mine && !m.deleted => m,
        Ok(_) => return show_toast(w, "Edit failed: only your own, not-deleted messages can be edited".into()),
        Err(e) => return show_toast(w, format!("Edit failed: {e}")),
    };
    if new_text.is_empty() {
        return show_toast(w, "Edit failed: the message cannot be empty".into());
    }
    ui.set_edit_id("".into());
    if new_text == msg.text {
        return; // nothing changed, nothing to send
    }
    if chrono::Local::now().timestamp() - msg.ts >= EDIT_WINDOW_SECS {
        return show_toast(w, "Edit failed: messages can only be edited for 15 minutes after sending".into());
    }
    let (jid2, id2, t2) = (jid.to_string(), id.to_string(), new_text.clone());
    let (jid3, id3) = (jid.to_string(), id.to_string());
    run_op(
        w,
        "Edit",
        async move {
            let chat: Jid = jid2.parse().map_err(|e| format!("bad chat id: {e}"))?;
            let target = whatsapp_rust::MessageRef::new(&chat, whatsapp_rust::MessageId::new(id2.as_str()).map_err(|e| e.to_string())?, None, true)
                .map_err(|e| e.to_string())?;
            let req = whatsapp_rust::EditRequest::new(target, wa::Message::text(t2));
            tokio::time::timeout(std::time::Duration::from_secs(30), client.edit_message(req))
                .await
                .map_err(|_| "timed out - delivery unconfirmed".to_string())?
                .map(|_| ())
                .map_err(|e| e.to_string())
        },
        move || {
            if let Err(e) = store::set_edited(&jid3, &id3, &new_text) {
                log_line(&format!("db: set_edited failed: {e}"));
            }
            reload_all();
        },
    );
}

/// Fill the Starred messages screen from the database.
static FAV_KNOWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
const MAX_PINS: usize = 3; // WhatsApp's own limit
const HOUR_MS: i64 = 3_600_000;

/// Chat-level actions (pin, archive, mute, favorite, unread). Each one goes to the server first through
/// app-state sync, and the local database/UI change only after the server call succeeded.
fn start_chat_action(w: &slint::Weak<MainWindow>, jid: &str, action: &str) {
    let jid = canon_jid(jid);
    if jid.is_empty() {
        return;
    }
    let Some(client) = current_client() else { return show_toast(w, "Not connected - chat setting not changed".into()) };
    let (label, flag, mute): (&'static str, Option<(store::ChatFlag, bool)>, Option<i64>) = match action {
        "pin" => ("Pin", Some((store::ChatFlag::Pinned, true)), None),
        "unpin" => ("Unpin", Some((store::ChatFlag::Pinned, false)), None),
        "archive" => ("Archive", Some((store::ChatFlag::Archived, true)), None),
        "unarchive" => ("Unarchive", Some((store::ChatFlag::Archived, false)), None),
        "lock" => ("Lock chat", Some((store::ChatFlag::Locked, true)), None),
        "unlock" => ("Unlock chat", Some((store::ChatFlag::Locked, false)), None),
        "fav" => ("Add favorite", Some((store::ChatFlag::Favorite, true)), None),
        "unfav" => ("Remove favorite", Some((store::ChatFlag::Favorite, false)), None),
        "unread" => ("Mark unread", Some((store::ChatFlag::MarkedUnread, true)), None),
        "read" => ("Mark read", Some((store::ChatFlag::MarkedUnread, false)), None),
        "mute-8h" => ("Mute", None, Some(chrono::Local::now().timestamp_millis() + 8 * HOUR_MS)),
        "mute-1w" => ("Mute", None, Some(chrono::Local::now().timestamp_millis() + 24 * 7 * HOUR_MS)),
        "mute-always" => ("Mute", None, Some(-1)),
        "unmute" => ("Unmute", None, Some(0)),
        other => return show_toast(w, format!("Unknown chat action: {other}")),
    };
    if action == "pin" {
        let pinned = store::load_chats().map(|c| c.iter().filter(|c| c.pinned && c.jid != jid).count()).unwrap_or(0);
        if pinned >= MAX_PINS {
            return show_toast(w, format!("Pin failed: WhatsApp allows at most {MAX_PINS} pinned chats - unpin one first"));
        }
    }
    // Favorites are one account-wide list; every change re-sends the whole list. Without knowing the
    // phone's current list that would silently wipe it, so refuse until the list has been seen.
    if matches!(flag, Some((store::ChatFlag::Favorite, _)))
        && !FAV_KNOWN.load(std::sync::atomic::Ordering::SeqCst)
        && !store::load_chats().map(|c| c.iter().any(|c| c.favorite)).unwrap_or(false)
    {
        return show_toast(w, "Favorites not changed: this app has not yet received your phone's favorites list, and sending one would overwrite it. Change a favorite on the phone once to sync, then retry.".into());
    }
    let favorites: Option<Vec<String>> = match flag {
        Some((store::ChatFlag::Favorite, on)) => {
            let mut list: Vec<String> = store::load_chats().map(|c| c.into_iter().filter(|c| c.favorite && c.jid != jid).map(|c| c.jid).collect()).unwrap_or_default();
            if on {
                list.push(jid.clone());
            }
            Some(list)
        }
        _ => None,
    };
    let (jid2, jid3) = (jid.clone(), jid.clone());
    let fav2 = favorites.clone();
    run_op(
        w,
        label,
        async move {
            let chat: Jid = jid2.parse().map_err(|e| format!("bad chat id: {e}"))?;
            let ca = client.chat_actions();
            let work = async {
                let r = match (flag, mute, &fav2) {
                    (Some((store::ChatFlag::Pinned, true)), ..) => ca.pin_chat(&chat).await,
                    (Some((store::ChatFlag::Pinned, false)), ..) => ca.unpin_chat(&chat).await,
                    (Some((store::ChatFlag::Archived, true)), ..) => ca.archive_chat(&chat, None).await,
                    (Some((store::ChatFlag::Archived, false)), ..) => ca.unarchive_chat(&chat, None).await,
                    (Some((store::ChatFlag::Locked, true)), ..) => ca.lock_chat(&chat).await,
                    (Some((store::ChatFlag::Locked, false)), ..) => ca.unlock_chat(&chat).await,
                    (Some((store::ChatFlag::MarkedUnread, on)), ..) => ca.mark_chat_as_read(&chat, !on, None).await,
                    (Some((store::ChatFlag::Favorite, _)), _, Some(list)) => {
                        let mut action = wa::sync_action_value::FavoritesAction::default();
                        for j in list {
                            let mut f = wa::sync_action_value::favorites_action::Favorite::default();
                            f.id = Some(j.clone());
                            action.favorites.push(f);
                        }
                        let mut value = wa::SyncActionValue::default();
                        value.favorites_action = Some(action).into();
                        value.timestamp = Some(chrono::Local::now().timestamp_millis());
                        client.send_app_state_action(&whatsapp_rust::schemas::FAVORITES, &[], &value).await
                    }
                    (None, Some(-1), _) => ca.mute_chat(&chat).await,
                    (None, Some(0), _) => ca.unmute_chat(&chat).await,
                    (None, Some(until), _) => ca.mute_chat_until(&chat, until).await,
                    _ => return Err("unsupported action".to_string()),
                };
                r.map_err(|e| e.to_string())
            };
            tokio::time::timeout(std::time::Duration::from_secs(30), work).await.map_err(|_| "timed out - change not confirmed".to_string())?
        },
        move || {
            let r = match (flag, mute) {
                (Some((f, on)), _) => store::set_chat_flag(&jid3, f, on).and_then(|_| match &favorites {
                    Some(list) => store::set_favorites(list),
                    None => Ok(()),
                }),
                (None, Some(m)) => store::set_mute(&jid3, m),
                _ => Ok(()),
            };
            if let Err(e) = r {
                log_line(&format!("db: chat action failed: {e}"));
            }
            reload_all();
        },
    );
}

fn refresh_starred(ui: &MainWindow) {
    let items: Vec<SearchItem> = store::starred_messages(300)
        .unwrap_or_default()
        .into_iter()
        .map(|(jid, name, m)| {
            let name = if name.is_empty() { short_id(&jid) } else { name };
            let who = if m.mine { "You".to_string() } else if m.sender.is_empty() { String::new() } else { m.sender.clone() };
            let head = if who.is_empty() { name } else { format!("{name} · {who}") };
            SearchItem { jid: jid.into(), name: head.into(), snippet: preview_of(&m.text, false).into() }
        })
        .collect();
    ui.set_starred_items(ModelRc::new(VecModel::from(items)));
}

/// MIME type for a file we are about to send, from its extension.
fn mime_for(ext: &str) -> &'static str {
    match ext.to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "pdf" => "application/pdf",
        "txt" => "text/plain",
        "mp4" => "video/mp4",
        "mp3" => "audio/mpeg",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "zip" => "application/zip",
        _ => "application/octet-stream",
    }
}

/// The parts of an upload result a message needs.
struct Uploaded {
    url: String,
    direct_path: String,
    media_key: [u8; 32],
    file_enc_sha256: [u8; 32],
    file_sha256: [u8; 32],
    file_length: u64,
    media_key_timestamp: i64,
}

impl From<&whatsapp_rust::upload::UploadResponse> for Uploaded {
    fn from(u: &whatsapp_rust::upload::UploadResponse) -> Self {
        Uploaded {
            url: u.url.clone(),
            direct_path: u.direct_path.clone(),
            media_key: u.media_key,
            file_enc_sha256: u.file_enc_sha256,
            file_sha256: u.file_sha256,
            file_length: u.file_length,
            media_key_timestamp: u.media_key_timestamp,
        }
    }
}

/// The protocol message for an uploaded photo or document.
fn build_attachment(photo: bool, up: &Uploaded, mime: &str, file_name: &str) -> wa::Message {
    let mut m = wa::Message::default();
    if photo {
        let mut i = wa::message::ImageMessage::default();
        i.url = Some(up.url.clone());
        i.direct_path = Some(up.direct_path.clone());
        i.media_key = Some(up.media_key.to_vec().into());
        i.file_enc_sha256 = Some(up.file_enc_sha256.to_vec().into());
        i.file_sha256 = Some(up.file_sha256.to_vec().into());
        i.file_length = Some(up.file_length);
        i.media_key_timestamp = Some(up.media_key_timestamp);
        i.mimetype = Some(mime.to_string());
        m.image_message = Some(i).into();
    } else {
        let mut d = wa::message::DocumentMessage::default();
        d.url = Some(up.url.clone());
        d.direct_path = Some(up.direct_path.clone());
        d.media_key = Some(up.media_key.to_vec().into());
        d.file_enc_sha256 = Some(up.file_enc_sha256.to_vec().into());
        d.file_sha256 = Some(up.file_sha256.to_vec().into());
        d.file_length = Some(up.file_length);
        d.media_key_timestamp = Some(up.media_key_timestamp);
        d.mimetype = Some(mime.to_string());
        d.file_name = Some(file_name.to_string());
        d.title = Some(file_name.to_string());
        m.document_message = Some(d).into();
    }
    m
}

/// Let the user pick a photo or document and send it to the open chat. The file dialog runs on its
/// own thread; the message only appears in the chat once the server accepted it.
fn start_attach(w: &slint::Weak<MainWindow>, jid: &str, kind: &str) {
    if jid.is_empty() {
        return;
    }
    let Some(client) = current_client() else { return show_toast(w, "Send failed: not connected".into()) };
    let (Some(rt), jid, photo) = (RT.get().cloned(), canon_jid(jid), kind == "photo") else { return };
    let w = w.clone();
    std::thread::spawn(move || {
        let mut dlg = rfd::FileDialog::new().set_title(if photo { "Choose a photo" } else { "Choose a document" });
        if photo {
            dlg = dlg.add_filter("Images", &["jpg", "jpeg", "png", "webp"]);
        }
        let Some(path) = dlg.pick_file() else { return };
        rt.spawn(async move {
            let result = send_attachment(&client, &jid, &path, photo).await;
            let w2 = w.clone();
            let _ = slint::invoke_from_event_loop(move || match result {
                Ok((id, text, kind, meta)) => {
                    log_line(&format!("Send attachment: ok ({kind})"));
                    let msg = Msg {
                        text,
                        mine: true,
                        ts: chrono::Local::now().timestamp(),
                        id: Some(id),
                        media: Some(Arc::new(MediaRec { kind, meta, thumb: None, path: Some(path.to_string_lossy().into_owned()) })),
                        ..Default::default()
                    };
                    let (id, local) = (msg.id.clone().unwrap_or_default(), path.to_string_lossy().into_owned());
                    push_message(jid.clone(), String::new(), msg);
                    // Our own file is already on disk: remember where, so the bubble offers "Open" instead of "Download".
                    let _ = store::set_media_path(&jid, &id, &local);
                    reload_all();
                    if let Some(ui) = w2.upgrade() {
                        refresh(&ui);
                    }
                }
                Err(e) => {
                    log_line(&format!("Send attachment: FAILED: {e}"));
                    show_toast(&w2, format!("Send failed: {e}"));
                }
            });
        });
    });
}

/// Upload and send one file. Returns (message id, chat text, media kind, encoded sub-message).
async fn send_attachment(client: &Client, jid: &str, path: &std::path::Path, photo: bool) -> Result<(String, String, String, Vec<u8>), String> {
    use whatsapp_rust::download::MediaType;
    use whatsapp_rust::upload::UploadOptions;
    let to: Jid = jid.parse().map_err(|e| format!("bad chat id: {e}"))?;
    let len = std::fs::metadata(path).map_err(|e| format!("cannot read the file: {e}"))?.len();
    if len == 0 {
        return Err("the file is empty".into());
    }
    if len > MAX_MEDIA_BYTES {
        return Err(format!("file is larger than {} MB", MAX_MEDIA_BYTES / 1024 / 1024));
    }
    let data = std::fs::read(path).map_err(|e| format!("cannot read the file: {e}"))?;
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file").to_string();
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    let mime = mime_for(ext);
    let media_type = if photo { MediaType::Image } else { MediaType::Document };
    let up = tokio::time::timeout(std::time::Duration::from_secs(120), client.upload(data, media_type, UploadOptions::new()))
        .await
        .map_err(|_| "upload timed out".to_string())?
        .map_err(|e| e.to_string())?;
    let message = build_attachment(photo, &Uploaded::from(&up), mime, &name);
    let (kind, meta, text) = if photo {
        ("photo", message.image_message.as_option().map(|i| i.encode_to_vec()).unwrap_or_default(), "[Photo]".to_string())
    } else {
        ("document", message.document_message.as_option().map(|d| d.encode_to_vec()).unwrap_or_default(), format!("[Document] {name}"))
    };
    let sent = tokio::time::timeout(std::time::Duration::from_secs(60), client.send_message(to, message))
        .await
        .map_err(|_| "timed out after 60 s - delivery unconfirmed".to_string())?
        .map_err(|e| e.to_string())?;
    Ok((sent.message_id.to_string(), text, kind.to_string(), meta))
}

thread_local! {
    /// Tab ("media", "links", "docs") currently shown in the info panel's media browser.
    static MEDIA_TAB: RefCell<String> = RefCell::new(String::new());
}

/// First http(s) URL inside a text, trimmed of trailing punctuation.
fn first_url(text: &str) -> Option<String> {
    let start = text.find("https://").or_else(|| text.find("http://"))?;
    let url: String = text[start..].chars().take_while(|c| !c.is_whitespace() && !matches!(c, '<' | '>' | '"' | '\'')).collect();
    let url = url.trim_end_matches(|c: char| matches!(c, '.' | ',' | ')' | ';' | '!' | '?')).to_string();
    (url.len() > "https://".len()).then_some(url)
}

/// Fill the info panel's browser for one tab of the selected chat.
fn refresh_media_list(ui: &MainWindow, tab: &str) {
    MEDIA_TAB.with(|t| *t.borrow_mut() = tab.to_string());
    let jid = ui.get_selected_jid().to_string();
    let items: Vec<MediaItem> = if tab == "links" {
        store::link_messages(&jid, 200)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(ts, text)| {
                let url = first_url(&text)?;
                Some(MediaItem { id: url.clone().into(), kind: "link".into(), label: url.into(), time: format!("{} {}", day_label(ts), hhmm(ts)).into(), thumb: Default::default(), has_thumb: false, state: 0 })
            })
            .collect()
    } else {
        let want_media = tab == "media";
        store::media_listing(&jid, 500)
            .unwrap_or_default()
            .into_iter()
            .filter(|l| matches!(l.media.kind.as_str(), "photo" | "video" | "sticker") == want_media)
            .map(|l| {
                let downloaded = l.media.path.as_deref().is_some_and(|p| std::path::Path::new(p).exists());
                let downloading = DOWNLOADING.with(|d| d.borrow().contains(&(jid.clone(), l.media.wa_id.clone())));
                let thumb = l.media.thumb.as_deref().and_then(load_image_cached);
                MediaItem {
                    id: l.media.wa_id.into(),
                    kind: l.media.kind.into(),
                    label: l.text.trim().into(),
                    time: format!("{} {}", day_label(l.ts), hhmm(l.ts)).into(),
                    has_thumb: thumb.is_some(),
                    thumb: thumb.unwrap_or_default(),
                    state: if downloaded { 2 } else if downloading { 3 } else { 1 },
                }
            })
            .collect()
    };
    ui.set_media_items(ModelRc::new(VecModel::from(items)));
}

/// Open a link from a message in the default browser (http/https only).
fn open_link(url: &str) {
    if first_url(url).as_deref() == Some(url) {
        let _ = std::process::Command::new("explorer").arg(url).spawn();
    }
}

/// Block a contact or leave a group (confirmed by the user in the UI). Nothing changes locally; the
/// conversation and its history stay.
fn start_block_or_leave(w: &slint::Weak<MainWindow>, jid: &str, action: &str) {
    let Some(client) = current_client() else { return show_toast(w, "Not connected - nothing changed".into()) };
    let jid = canon_jid(jid);
    let (label, leave): (&'static str, bool) = match action {
        "block" => ("Block", false),
        "leave" => ("Exit group", true),
        _ => return,
    };
    let jid2 = jid.clone();
    let wk = w.clone();
    run_op(
        w,
        label,
        async move {
            let target: Jid = jid2.parse().map_err(|e| format!("bad chat id: {e}"))?;
            let work = async {
                if leave { client.groups().leave(target).await.map_err(|e| e.to_string()) } else { client.blocking().block(&target).await.map_err(|e| e.to_string()) }
            };
            tokio::time::timeout(std::time::Duration::from_secs(30), work).await.map_err(|_| "timed out".to_string())?
        },
        move || show_toast(&wk, if leave { "You left the group".into() } else { "Contact blocked".into() }),
    );
}

thread_local! {
    /// Saved contact names by phone/LID user part, for names shown above group messages.
    static CONTACTS: RefCell<std::collections::HashMap<String, String>> = RefCell::new(Default::default());
    static CONTACT_REFRESH_PENDING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn load_contact_cache() {
    let rows = store::all_contacts().unwrap_or_default();
    CONTACTS.with(|c| *c.borrow_mut() = rows.into_iter().map(|(j, n)| (user_of(&j), n)).collect());
}

fn contact_name(jid: Option<&str>) -> Option<String> {
    let j = jid?;
    CONTACTS.with(|c| c.borrow().get(&user_of(j)).cloned())
}

/// A phone sync delivers hundreds of contacts at once: rebuild the views once, shortly after the last one.
fn schedule_contact_refresh(w: slint::Weak<MainWindow>) {
    if CONTACT_REFRESH_PENDING.with(|p| p.replace(true)) {
        return;
    }
    slint::Timer::single_shot(std::time::Duration::from_millis(600), move || {
        CONTACT_REFRESH_PENDING.with(|p| p.set(false));
        load_contact_cache();
        reload_all();
        if let Some(ui) = w.upgrade() {
            refresh(&ui);
        }
    });
}

/// Star or unstar a message; syncs to the account's other devices through app state.
fn start_star(w: &slint::Weak<MainWindow>, jid: &str, id: &str, on: bool) {
    let Some(client) = current_client() else { return show_toast(w, "Star failed: not connected".into()) };
    let msg = match store::get_message(jid, id) {
        Ok(Some(m)) if !m.deleted => m,
        Ok(_) => return show_toast(w, "Star failed: message is deleted or no longer stored".into()),
        Err(e) => return show_toast(w, format!("Star failed: {e}")),
    };
    let (jid2, id2, from_me, sender) = (jid.to_string(), id.to_string(), msg.mine, msg.sender_jid.clone());
    let (jid3, id3) = (jid.to_string(), id.to_string());
    let wk = w.clone();
    run_op(
        w,
        if on { "Star" } else { "Unstar" },
        async move {
            let chat: Jid = jid2.parse().map_err(|e| format!("bad chat id: {e}"))?;
            let sender: Option<Jid> = match sender {
                Some(s) if !from_me => Some(s.parse().map_err(|e| format!("bad sender address: {e}"))?),
                _ => None,
            };
            let target = whatsapp_rust::MessageRef::new(&chat, whatsapp_rust::MessageId::new(id2.as_str()).map_err(|e| e.to_string())?, sender.as_ref(), from_me)
                .map_err(|e| e.to_string())?;
            let work = async {
                if on {
                    client.chat_actions().star_message(&target).await.map_err(|e| e.to_string())
                } else {
                    client.chat_actions().unstar_message(&target).await.map_err(|e| e.to_string())
                }
            };
            tokio::time::timeout(std::time::Duration::from_secs(30), work).await.map_err(|_| "timed out - delivery unconfirmed".to_string())?
        },
        move || {
            if let Err(e) = store::set_starred(&jid3, &id3, on) {
                log_line(&format!("db: set_starred failed: {e}"));
            }
            reload_all();
            if let Some(ui) = wk.upgrade() {
                refresh_starred(&ui);
            }
        },
    );
}

/// "Delete for everyone" (revoke) or "Delete for me" (local, synced to other devices).
fn start_delete(w: &slint::Weak<MainWindow>, jid: &str, id: &str, everyone: bool) {
    let Some(client) = current_client() else { return show_toast(w, "Delete failed: not connected".into()) };
    let msg = match store::get_message(jid, id) {
        Ok(Some(m)) => m,
        Ok(None) => return show_toast(w, "Delete failed: message no longer stored".into()),
        Err(e) => return show_toast(w, format!("Delete failed: {e}")),
    };
    if everyone && !msg.mine {
        return show_toast(w, "Delete failed: only your own messages can be deleted for everyone".into());
    }
    let (jid2, id2, from_me, sender, ts) = (jid.to_string(), id.to_string(), msg.mine, msg.sender_jid.clone(), msg.ts);
    let (jid3, id3) = (jid.to_string(), id.to_string());
    run_op(
        w,
        if everyone { "Delete for everyone" } else { "Delete for me" },
        async move {
            let chat: Jid = jid2.parse().map_err(|e| format!("bad chat id: {e}"))?;
            let sender: Option<Jid> = match sender {
                Some(s) if !from_me => Some(s.parse().map_err(|e| format!("bad sender address: {e}"))?),
                _ => None,
            };
            let target = whatsapp_rust::MessageRef::new(&chat, whatsapp_rust::MessageId::new(id2.as_str()).map_err(|e| e.to_string())?, sender.as_ref(), from_me)
                .map_err(|e| e.to_string())?;
            let work = async {
                if everyone {
                    client.revoke_message(&target).await.map(|_| ()).map_err(|e| e.to_string())
                } else {
                    client.chat_actions().delete_message_for_me(&target, false, Some(ts)).await.map_err(|e| e.to_string())
                }
            };
            tokio::time::timeout(std::time::Duration::from_secs(30), work).await.map_err(|_| "timed out - delivery unconfirmed".to_string())?
        },
        move || {
            let r = if everyone { store::set_deleted(&jid3, &id3) } else { store::delete_message(&jid3, &id3) };
            if let Err(e) = r {
                log_line(&format!("db: delete failed: {e}"));
            }
            reload_all();
        },
    );
}

/// The message the composer is replying to, looked up in the database. Clears the reply bar.
/// Returns Err(reason) when the target cannot be quoted (the message is then not sent as a reply).
fn take_reply(ui: &MainWindow, jid: &str) -> Result<Option<ReplyTo>, String> {
    let id = ui.get_reply_id().to_string();
    if id.is_empty() {
        return Ok(None);
    }
    let found = store::get_message(jid, &id).map_err(|e| format!("database error: {e}"))?;
    let Some(m) = found else { return Err("The message you are replying to is no longer stored".into()) };
    ui.set_reply_id("".into());
    ui.set_reply_preview("".into());
    let text = if m.deleted { String::new() } else { m.text };
    let sender_jid = if m.mine { None } else { m.sender_jid.clone() };
    if !m.mine && sender_jid.is_none() {
        return Err("This message has no sender address stored, so it cannot be quoted".into());
    }
    Ok(Some(ReplyTo { id, sender_jid, text }))
}

/// True once the app has been connected (paired) in this run; a QR refresh loop stops after that.
static EVER_CONNECTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static RESYNC_STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static LOGGED_OUT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static CLIENT: Mutex<Option<Arc<Client>>> = Mutex::new(None);

fn hhmm(ts_secs: i64) -> String {
    use chrono::TimeZone;
    if ts_secs <= 0 {
        return String::new();
    }
    chrono::Local
        .timestamp_opt(ts_secs, 0)
        .single()
        .map(|t| t.format("%H:%M").to_string())
        .unwrap_or_default()
}

fn local_time(ts: i64) -> Option<chrono::DateTime<chrono::Local>> {
    use chrono::TimeZone;
    if ts <= 0 {
        return None;
    }
    chrono::Local.timestamp_opt(ts, 0).single()
}

/// Day separator text for a message ("Today", "Yesterday" or a date).
fn day_label(ts: i64) -> String {
    let Some(t) = local_time(ts) else { return String::new() };
    let days = (chrono::Local::now().date_naive() - t.date_naive()).num_days();
    match days {
        0 => "Today".into(),
        1 => "Yesterday".into(),
        _ => t.format("%d %B %Y").to_string(),
    }
}

/// Timestamp text for the chat list: time today, otherwise day or date.
fn list_time(ts: i64) -> String {
    let Some(t) = local_time(ts) else { return String::new() };
    let days = (chrono::Local::now().date_naive() - t.date_naive()).num_days();
    match days {
        0 => t.format("%H:%M").to_string(),
        1 => "Yesterday".into(),
        2..=6 => t.format("%A").to_string(),
        _ => t.format("%d/%m/%Y").to_string(),
    }
}

/// One-line chat-list preview: whitespace collapsed, capped, "You: " for own messages.
fn preview_of(text: &str, mine: bool) -> String {
    let head: String = text.chars().take(160).collect();
    let flat = head.split_whitespace().collect::<Vec<_>>().join(" ");
    if mine { format!("You: {flat}") } else { flat }
}

fn is_group(jid: &str) -> bool {
    jid.ends_with("@g.us")
}

/// Header subtitle: "+number" for phone chats, "Group" for groups, empty otherwise.
fn subtitle_of(jid: &str) -> String {
    if is_group(jid) {
        "Group".into()
    } else if let Some(n) = jid.strip_suffix("@s.whatsapp.net") {
        let digits = n.split(':').next().unwrap_or(n);
        format!("+{digits}")
    } else {
        String::new()
    }
}

fn dir_size(dir: &std::path::Path) -> (u64, usize) {
    let mut total = 0;
    let mut n = 0;
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            if let Ok(m) = e.metadata() {
                if m.is_file() {
                    total += m.len();
                    n += 1;
                }
            }
        }
    }
    (total, n)
}

fn human(bytes: u64) -> String {
    if bytes >= 1 << 20 {
        format!("{:.1} MB", bytes as f64 / (1u64 << 20) as f64)
    } else {
        format!("{} KB", bytes.div_ceil(1024))
    }
}

fn storage_summary(chats: usize) -> String {
    let d = data_dir();
    let db = std::fs::metadata(d.join("whatsrust.db")).map(|m| m.len()).unwrap_or(0);
    let wal = std::fs::metadata(d.join("whatsrust.db-wal")).map(|m| m.len()).unwrap_or(0);
    let sess = std::fs::metadata(d.join("session.db")).map(|m| m.len()).unwrap_or(0);
    let (pics, n) = dir_size(&d.join("pics"));
    format!(
        "Chat database: {}\nSession keys: {}\nProfile pictures: {} ({} files)\nChats: {}\nLocation: {}",
        human(db + wal),
        human(sess),
        human(pics),
        n,
        chats,
        d.display()
    )
}

fn theme_path() -> std::path::PathBuf {
    data_dir().join("theme")
}

fn load_dark() -> bool {
    std::fs::read_to_string(theme_path()).map(|t| t.trim() != "light").unwrap_or(true)
}

fn qr_pixels(code: &str) -> Option<SharedPixelBuffer<Rgb8Pixel>> {
    let qr = qrcode::QrCode::new(code.as_bytes()).ok()?;
    let w = qr.width();
    let (scale, quiet) = (8usize, 2usize);
    let side = (w + quiet * 2) * scale;
    let mut buf = SharedPixelBuffer::<Rgb8Pixel>::new(side as u32, side as u32);
    let px = buf.make_mut_slice();
    px.fill(Rgb8Pixel { r: 255, g: 255, b: 255 });
    for y in 0..w {
        for x in 0..w {
            if qr[(x, y)] == qrcode::Color::Dark {
                for dy in 0..scale {
                    for dx in 0..scale {
                        px[((y + quiet) * scale + dy) * side + (x + quiet) * scale + dx] =
                            Rgb8Pixel { r: 0, g: 0, b: 0 };
                    }
                }
            }
        }
    }
    Some(buf)
}

/// Rebuild the chat-list and message models from `STATE`.
/// The list models live for the whole run and are updated row by row. Handing the UI a brand-new
/// model on every refresh makes a list jump back to the top (losing the scroll position).
struct Models {
    chats: Rc<VecModel<ChatItem>>,
    archived: Rc<VecModel<ChatItem>>,
    locked: Rc<VecModel<ChatItem>>,
    messages: Rc<VecModel<MsgItem>>,
}

thread_local! {
    static MODELS: Models = Models {
        chats: Rc::new(VecModel::default()),
        archived: Rc::new(VecModel::default()),
        locked: Rc::new(VecModel::default()),
        messages: Rc::new(VecModel::default()),
    };
    static MODELS_ATTACHED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn attach_models(ui: &MainWindow) {
    if MODELS_ATTACHED.with(|a| a.replace(true)) {
        return;
    }
    MODELS.with(|m| {
        ui.set_chats(ModelRc::from(m.chats.clone()));
        ui.set_archived_chats(ModelRc::from(m.archived.clone()));
        ui.set_locked_chats(ModelRc::from(m.locked.clone()));
        ui.set_messages(ModelRc::from(m.messages.clone()));
    });
}

/// Make `model` hold exactly `new`, touching only the rows that differ.
fn put_rows<T: Clone + PartialEq + 'static>(model: &VecModel<T>, new: Vec<T>) {
    while model.row_count() > new.len() {
        model.remove(model.row_count() - 1);
    }
    for (i, item) in new.into_iter().enumerate() {
        if i < model.row_count() {
            if model.row_data(i).as_ref() != Some(&item) {
                model.set_row_data(i, item);
            }
        } else {
            model.push(item);
        }
    }
}

fn refresh(ui: &MainWindow) {
    attach_models(ui);
    STATE.with(|s| {
        let s = s.borrow();
        let now_ms = chrono::Local::now().timestamp_millis();
        let is_muted = |c: &Chat| c.mute_until == -1 || c.mute_until > now_ms;
        let mut order: Vec<&Chat> = s.chats.iter().collect();
        order.reverse(); // most recently created/updated last -> show first
        order.sort_by_key(|c| !c.pinned); // stable: pinned chats first, recency kept inside each group
        let make_item = |c: &&Chat| {
            {
                let av = avatar_for(&c.jid);
                let last = c.msgs.last();
                let preview = last
                    .map(|m| match if m.mine { send_state(&c.jid, m.ts, &m.text) } else { 0 } {
                        2 => format!("Not sent: {}", preview_of(&m.text, false)),
                        1 => format!("Sending: {}", preview_of(&m.text, false)),
                        _ if m.deleted => preview_of("This message was deleted", m.mine),
                        _ => preview_of(&m.text, m.mine),
                    })
                    .unwrap_or_default();
                ChatItem {
                    jid: c.jid.clone().into(),
                    name: c.name.clone().into(),
                    last: preview.into(),
                    time: last.map(|m| list_time(m.ts)).unwrap_or_default().into(),
                    unread: c.unread,
                    has_avatar: av.is_some(),
                    avatar: av.unwrap_or_default(),
                    initial: initial_of(&c.name).into(),
                    is_group: is_group(&c.jid),
                    pinned: c.pinned,
                    muted: is_muted(c),
                    favorite: c.favorite,
                    marked_unread: c.marked_unread,
                    archived: c.archived,
                    locked: c.locked,
                }
            }
        };
        let items: Vec<ChatItem> = order.iter().filter(|c| !c.archived && !c.locked).map(make_item).collect();
        let archived: Vec<ChatItem> = order.iter().filter(|c| c.archived && !c.locked).map(make_item).collect();
        let locked: Vec<ChatItem> = order.iter().filter(|c| c.locked).map(make_item).collect();
        attach_models(ui);
        MODELS.with(|m| {
            put_rows(&m.archived, archived);
            put_rows(&m.locked, locked);
        });
        ui.set_total_unread(s.chats.iter().filter(|c| !c.archived && !c.locked && !is_muted(c)).map(|c| c.unread.max(c.marked_unread as i32)).sum::<i32>());
        MODELS.with(|m| put_rows(&m.chats, items));
        if let Some(c) = s.selected.as_deref().and_then(|j| s.chats.iter().find(|c| c.jid == j)) {
            ui.set_selected_pinned(c.pinned);
            ui.set_selected_muted(is_muted(c));
            ui.set_selected_archived(c.archived);
            ui.set_selected_locked(c.locked);
            ui.set_older_exhausted(c.exhausted);
            ui.set_selected_favorite(c.favorite);
            ui.set_selected_unread(c.marked_unread);
        }
        let (msgs, name) = match &s.selected {
            Some(j) => s
                .chats
                .iter()
                .find(|c| &c.jid == j)
                .map(|c| (c.msgs.clone(), c.name.clone()))
                .unwrap_or_default(),
            None => Default::default(),
        };
        let sel_av = s.selected.as_deref().and_then(avatar_for);
        ui.set_selected_has_avatar(sel_av.is_some());
        ui.set_selected_avatar(sel_av.unwrap_or_default());
        ui.set_selected_initial(initial_of(&name).into());
        ui.set_selected_name(name.into());
        let sel = s.selected.clone().unwrap_or_default();
        ui.set_selected_is_group(is_group(&sel));
        ui.set_selected_subtitle(subtitle_of(&sel).into());
        if !sel.is_empty() {
            ui.set_selected_jid(sel.clone().into());
        }
        let reacts = store::reactions_for(&sel).unwrap_or_default();
        let receipts = store::receipts_for(&sel).unwrap_or_default();
        let now = chrono::Local::now().timestamp();
        let mut prev_day = String::new();
        let mut prev_author: Option<String> = None; // author of the previous incoming message (None after our own)
        let group_chat = is_group(&sel);
        let new_msgs: Vec<MsgItem> = msgs
            .into_iter()
                .map(|m| {
                    let mut status = if m.mine { 3 } else { 0 };
                    if m.mine {
                        match send_state(&sel, m.ts, &m.text) {
                            2 => status = 2,
                            1 => status = 1,
                            _ => {}
                        }
                    }
                    let label = day_label(m.ts);
                    let day = if label != prev_day { label.clone() } else { String::new() };
                    prev_day = label;
                    let can_edit = m.mine
                        && m.id.is_some()
                        && !m.deleted
                        && status == 3
                        && !is_media_placeholder(&m.text)
                        && now - m.ts < EDIT_WINDOW_SECS;
                    // Preview image: a downloaded sticker is shown as is; other attachments show their small thumbnail.
                    let shown: Option<Image> = m.media.as_ref().and_then(|r| {
                        let own = r.path.as_deref().filter(|p| r.kind == "sticker" && std::path::Path::new(p).exists());
                        own.or(r.thumb.as_deref()).and_then(load_image_cached)
                    });
                    // Group chats show the sender's picture beside the first message of each run.
                    let author = (!m.mine).then(|| m.sender_jid.as_deref().map(user_of).unwrap_or_else(|| m.sender.clone()));
                    let show_avatar = group_chat && author.is_some() && (prev_author != author || !day.is_empty());
                    prev_author = author;
                    let sender_name = contact_name(m.sender_jid.as_deref()).unwrap_or_else(|| m.sender.clone());
                    let sender_av = if show_avatar { m.sender_jid.as_deref().and_then(person_address).and_then(|a| avatar_for(&a)) } else { None };
                    MsgItem {
                        show_avatar,
                        sender_initial: initial_of(&sender_name).into(),
                        has_sender_avatar: sender_av.is_some(),
                        sender_avatar: sender_av.unwrap_or_default(),
                        text: if m.deleted { "This message was deleted".into() } else { m.text.trim_end().into() },
                        mine: m.mine,
                        time: hhmm(m.ts).into(),
                        sender: contact_name(m.sender_jid.as_deref()).unwrap_or(m.sender).into(),
                        status,
                        ticks: if m.mine { m.id.as_ref().and_then(|i| receipts.get(i)).copied().unwrap_or(1) as i32 } else { 0 },
                        day: day.into(),
                        reply: m.reply_text.clone().unwrap_or_default().into(),
                        reaction: reaction_summary(&reacts, m.id.as_deref()).into(),
                        attachment: "".into(),
                        media_kind: m.media.as_ref().map(|r| r.kind.clone()).unwrap_or_default().into(),
                        media_state: match &m.media {
                            None => 0,
                            Some(r) if r.path.as_deref().is_some_and(|p| std::path::Path::new(p).exists()) => 2,
                            Some(_) if m.id.as_ref().is_some_and(|id| DOWNLOADING.with(|d| d.borrow().contains(&(sel.clone(), id.clone())))) => 3,
                            Some(_) => 1,
                        },
                        thumb: shown.clone().unwrap_or_default(),
                        has_thumb: shown.is_some(),
                        id: m.id.clone().unwrap_or_default().into(),
                        starred: m.starred,
                        edited: m.edited,
                        forwarded: m.forwarded,
                        deleted: m.deleted,
                        can_edit,
                        my_reaction: my_reaction(&reacts, m.id.as_deref()).into(),
                        can_forward: m.id.is_some() && !m.deleted && !is_media_placeholder(&m.text) && status != 1 && status != 2,
                    }
                })
                .collect();
        MODELS.with(|m| put_rows(&m.messages, new_msgs));
    });
}

/// Add a message to the in-memory state. An empty `name` keeps the existing
/// name (or falls back to the number for a new chat).
fn apply(s: &mut State, chat_jid: String, name: String, msg: Msg, count_unread: bool) {
    let selected = s.selected.clone();
    let mut chat = match s.chats.iter().position(|c| c.jid == chat_jid) {
        Some(i) => s.chats.remove(i),
        None => Chat { jid: chat_jid.clone(), name: short_id(&chat_jid), unread: 0, loaded: true, msgs: vec![], ..Default::default() },
    };
    if !name.is_empty() {
        chat.name = name;
    }
    if count_unread && !msg.mine && selected.as_deref() != Some(&chat_jid) {
        chat.unread += 1;
    }
    // Keep chronological order (the database orders by ts): a late-arriving older message goes
    // before newer ones instead of at the end; equal timestamps keep arrival order.
    let at = chat.msgs.iter().rposition(|m| m.ts <= msg.ts).map_or(0, |i| i + 1);
    chat.msgs.insert(at, msg);
    if chat.msgs.len() > KEEP_IN_MEMORY {
        let excess = chat.msgs.len() - KEEP_IN_MEMORY;
        chat.msgs.drain(..excess);
    }
    s.chats.push(chat);
}

fn push_message(chat_jid: String, name: String, msg: Msg) {
    let chat_jid = canon_jid(&chat_jid);
    // Store first: a message the database already has (history replay, redelivery) must not be
    // shown twice or counted as another unread message.
    if !persist(&chat_jid, &name, &msg) {
        return;
    }
    if msg.media.as_ref().is_some_and(|r| r.kind == "sticker") {
        auto_download_stickers(&chat_jid, std::slice::from_ref(&msg));
    }
    let unread = STATE.with(|s| {
        let mut s = s.borrow_mut();
        apply(&mut s, chat_jid.clone(), name, msg, true);
        s.chats.last().map(|c| c.unread).unwrap_or_default()
    });
    if unread > 0 {
        let _ = store::set_unread(&chat_jid, unread);
    }
}

/// Minimal file logger so the protocol library's own diagnostics are visible
/// in a windowless build. Level comes from WHATSRUST_LOG (debug|trace), else warn.
struct FileLogger;
impl log::Log for FileLogger {
    fn enabled(&self, m: &log::Metadata) -> bool { m.level() <= log::max_level() }
    fn log(&self, r: &log::Record) {
        if self.enabled(r.metadata()) {
            log_line(&format!("{:<5} {} - {}", r.level(), r.target(), r.args()));
        }
    }
    fn flush(&self) {}
}

#[cfg(test)]
mod tests {
    #[test]
    fn ui_helpers_format_jids_and_dates() {
        assert!(is_group("123-456@g.us"));
        assert!(!is_group("123@s.whatsapp.net"));
        assert_eq!(subtitle_of("919876543210@s.whatsapp.net"), "+919876543210");
        assert_eq!(subtitle_of("919876543210:5@s.whatsapp.net"), "+919876543210");
        assert_eq!(subtitle_of("1-2@g.us"), "Group");
        assert_eq!(subtitle_of("100000000000001@lid"), "");
        let now = chrono::Local::now().timestamp();
        assert_eq!(day_label(now), "Today");
        assert_eq!(day_label(now - 86_400), "Yesterday");
        assert_eq!(day_label(0), "");
        assert_eq!(list_time(0), "");
        assert_eq!(list_time(now).len(), 5, "today shows HH:MM");
        assert_eq!(list_time(now - 86_400), "Yesterday");
        assert_eq!(human(2 * 1024 * 1024), "2.0 MB");
        assert_eq!(human(1), "1 KB");
        assert_eq!(preview_of("line one\nline two\n", true), "You: line one line two");
        assert_eq!(preview_of("  hi  ", false), "hi");
        assert_eq!(preview_of(&"x".repeat(500), false).len(), 160);
    }

    use super::*;

    fn open_test_db() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            let p = std::env::temp_dir().join(format!("whatsrust_main_test_{}.db", std::process::id()));
            let _ = std::fs::remove_file(&p);
            store::open(&p).expect("open test db");
        });
    }

    fn texts_of(jid: &str) -> Vec<String> {
        STATE.with(|s| {
            s.borrow().chats.iter().find(|c| c.jid == jid).map(|c| c.msgs.iter().map(|m| m.text.clone()).collect()).unwrap_or_default()
        })
    }

    #[test]
    fn canon_jid_maps_phone_chat_to_lid_chat() {
        ALIASES.with(|a| a.borrow_mut().insert("919900000001".into(), "777000001".into()));
        assert_eq!(canon_jid("919900000001@s.whatsapp.net"), "777000001@lid");
        assert_eq!(canon_jid("919900000001:12@s.whatsapp.net"), "777000001@lid", "device suffix is ignored");
        assert_eq!(canon_jid("919900000002@s.whatsapp.net"), "919900000002@s.whatsapp.net", "unknown number unchanged");
        assert_eq!(canon_jid("120363000000000000@g.us"), "120363000000000000@g.us", "groups unchanged");
    }

    /// Regression: a message that is still sending (or failed) lived only in memory and
    /// disappeared whenever the chat list was reloaded from the database.
    #[test]
    fn reload_keeps_pending_and_failed_messages() {
        open_test_db();
        let jid = "reload_test_1@lid";
        store::add_message(jid, "Bob", &store::StoredMsg { ts: 5, mine: false, sender: String::new(), text: "old".into(), wa_id: None, ..Default::default() }).unwrap();
        reload_all();
        select_chat(jid);
        for (ts, text) in [(10, "still sending"), (11, "rejected")] {
            STATE.with(|s| {
                apply(&mut s.borrow_mut(), jid.into(), String::new(), Msg { text: text.into(), mine: true, ts, sender: String::new(), id: None, ..Default::default() }, false)
            });
        }
        PENDING.with(|p| p.borrow_mut().insert((jid.into(), 10), "still sending".into()));
        FAILED.with(|f| f.borrow_mut().insert((jid.into(), 11), "rejected".into()));

        reload_all(); // what a history sync or alias merge triggers

        let t = texts_of(jid);
        assert!(t.contains(&"old".to_string()));
        assert!(t.contains(&"still sending".to_string()), "pending message lost on reload: {t:?}");
        assert!(t.contains(&"rejected".to_string()), "failed message lost on reload: {t:?}");
        // ...and none of them were stored as delivered.
        let stored: Vec<String> = store::recent_messages(jid, 10).unwrap().into_iter().map(|m| m.text).collect();
        assert_eq!(stored, vec!["old".to_string()]);
    }

    /// Duplicate delivery (same id) must neither show twice nor count as unread twice.
    #[test]
    fn media_record_keeps_metadata_and_saves_thumbnail_separately() {
        let mut img = wa::Message::default();
        let mut im = wa::message::ImageMessage::default();
        im.mimetype = Some("image/jpeg".into());
        im.file_length = Some(1234);
        im.jpeg_thumbnail = Some(vec![0xff, 0xd8, 0xff, 0xd9].into());
        img.image_message = Some(im).into();
        let rec = media_record(&img, "TESTMEDIA1").expect("image has an attachment");
        assert_eq!(rec.kind, "photo");
        let thumb = rec.thumb.clone().expect("thumbnail saved");
        assert_eq!(std::fs::read(&thumb).unwrap(), vec![0xff, 0xd8, 0xff, 0xd9]);
        let back = wa::message::ImageMessage::decode_from_slice(&rec.meta).unwrap();
        assert_eq!(back.file_length, Some(1234));
        assert!(back.jpeg_thumbnail.as_ref().map_or(true, |t| t.is_empty()), "thumbnail must not be duplicated in the metadata");
        let _ = std::fs::remove_file(thumb);

        let mut voice = wa::Message::default();
        let mut a = wa::message::AudioMessage::default();
        a.ptt = Some(true);
        voice.audio_message = Some(a).into();
        assert_eq!(media_record(&voice, "V1").unwrap().kind, "voice");
        assert!(media_record(&wa::Message::text("hi"), "T1").is_none());
    }

    #[test]
    fn webp_stickers_can_be_decoded_and_are_cached() {
        // smallest valid lossless WebP (1x1)
        let webp: [u8; 34] = [
            0x52, 0x49, 0x46, 0x46, 0x1a, 0x00, 0x00, 0x00, 0x57, 0x45, 0x42, 0x50, 0x56, 0x50, 0x38, 0x4c, 0x0d, 0x00, 0x00, 0x00, 0x2f, 0x00, 0x00, 0x00,
            0x10, 0x07, 0x10, 0x11, 0x11, 0x88, 0x88, 0xfe, 0x07, 0x00,
        ];
        let p = std::env::temp_dir().join(format!("whatnode_sticker_test_{}.webp", std::process::id()));
        std::fs::write(&p, webp).unwrap();
        let path = p.to_string_lossy().into_owned();
        let img = load_image_cached(&path).expect("webp must decode");
        assert_eq!((img.size().width, img.size().height), (1, 1));
        assert!(IMG_CACHE.with(|c| c.borrow().contains_key(&path)), "second lookup is served from the cache");
        assert!(load_image_cached("Z:/does/not/exist.webp").is_none());
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn lock_code_is_hashed_salted_and_verified() {
        let h1 = hash_lock_code(b"saltA", "1234");
        assert_eq!(h1, hash_lock_code(b"saltA", "1234"));
        assert_ne!(h1, hash_lock_code(b"saltB", "1234"), "salt changes the hash");
        assert_ne!(h1, hash_lock_code(b"saltA", "1235"));
        assert_eq!(unhex(&hex(&h1)), Some(h1.clone()));
        assert_eq!(unhex("zz"), None);
        assert_eq!(unhex("abc"), None);
        assert!(!hex(&h1).contains("1234"));
    }

    #[test]
    fn author_addresses_lose_their_device_suffix() {
        assert_eq!(person_address("12345:7@lid").as_deref(), Some("12345@lid"));
        assert_eq!(person_address("999@s.whatsapp.net").as_deref(), Some("999@s.whatsapp.net"));
        assert_eq!(person_address("nodomain"), None);
        assert_eq!(person_address("@lid"), None);
    }

    #[test]
    fn logs_hide_phone_numbers_and_long_ids() {
        assert_eq!(redact_digits("send to 919876543210@s.whatsapp.net failed"), "send to **********10@s.whatsapp.net failed");
        assert_eq!(redact_digits("id 100000000000001@lid"), "id *************01@lid");
        assert_eq!(redact_digits("1234567 and 123456 and v135 and 2026-12-22"), "*****67 and 123456 and v135 and 2026-12-22");
        assert_eq!(redact_digits("no digits here ✓"), "no digits here ✓");
    }

    #[test]
    fn file_extensions_are_derived_safely() {
        assert_eq!(ext_for(Some("image/jpeg"), None), "jpg");
        assert_eq!(ext_for(Some("application/pdf; x=y"), None), "pdf");
        assert_eq!(ext_for(None, Some("report.final.DOCX".into())), "docx");
        assert_eq!(ext_for(None, Some("evil.e/../xe".into())), "xe", "path characters are stripped");
        assert_eq!(ext_for(Some("application/zip"), Some("noext".into())), "bin");
        assert_eq!(safe_name("a/b\\c@lid"), "a_b_c_lid");
    }

    #[test]
    fn read_receipt_targets_are_newest_incoming_with_ids() {
        let m = |mine: bool, id: Option<&str>| Msg { mine, id: id.map(String::from), ..Default::default() };
        let msgs = vec![m(false, Some("a")), m(true, Some("b")), m(false, None), m(false, Some("c")), m(false, Some("d"))];
        let t = unread_receipt_targets(&msgs, 3);
        // newest three incoming are d, c and the id-less one; the id-less one is skipped
        assert_eq!(t.iter().map(|x| x.1.as_str()).collect::<Vec<_>>(), vec!["d", "c"]);
    }

    #[test]
    fn duplicate_live_message_is_ignored() {
        open_test_db();
        let jid = "dup_live_1@lid";
        reload_all();
        let m = |id: &str| Msg { text: "hi".into(), mine: false, ts: 2000, sender: String::new(), id: Some(id.into()), ..Default::default() };
        push_message(jid.into(), "Dup".into(), m("D1"));
        push_message(jid.into(), "Dup".into(), m("D1"));
        push_message(jid.into(), "Dup".into(), m("D2")); // same text and second, different message
        assert_eq!(texts_of(jid).len(), 2);
        let unread = STATE.with(|s| s.borrow().chats.iter().find(|c| c.jid == jid).unwrap().unread);
        assert_eq!(unread, 2);
    }

    /// A message that arrives late is placed by timestamp, like the database would order it.
    #[test]
    fn late_message_is_inserted_in_timestamp_order() {
        open_test_db();
        let jid = "order_test_1@lid";
        let m = |ts, t: &str| Msg { text: t.into(), mine: false, ts, sender: String::new(), id: None, ..Default::default() };
        STATE.with(|s| {
            let mut s = s.borrow_mut();
            apply(&mut s, jid.into(), "O".into(), m(30, "c"), false);
            apply(&mut s, jid.into(), String::new(), m(10, "a"), false);
            apply(&mut s, jid.into(), String::new(), m(20, "b"), false);
            apply(&mut s, jid.into(), String::new(), m(20, "b2"), false);
        });
        assert_eq!(texts_of(jid), vec!["a", "b", "b2", "c"]);
    }

    #[test]
    fn unsent_messages_are_never_previewed_as_delivered() {
        PENDING.with(|p| p.borrow_mut().insert(("prev@lid".into(), 5), "x".into()));
        FAILED.with(|f| f.borrow_mut().insert(("prev@lid".into(), 6), "y".into()));
        assert_eq!(send_state("prev@lid", 5, "x"), 1);
        assert_eq!(send_state("prev@lid", 6, "y"), 2);
        assert_eq!(send_state("prev@lid", 6, "other text"), 0, "same second, different text is not that message");
        assert_eq!(send_state("prev@lid", 7, "y"), 0);
        assert_eq!(hhmm(0), "");
    }

    /// A reply carries the quoted message's id and text; a forward is flagged.
    #[test]
    fn reply_and_forward_markers_are_parsed() {
        let jid: Jid = "111@lid".parse().unwrap();
        let ctx = whatsapp_rust::wacore::proto_helpers::build_quote_context_with_info("Q1", &jid, &jid, &jid, &wa::Message::text("original"));
        let m = wa::Message::text_with_context("my reply", ctx);
        assert_eq!(quote_info(&m), (Some("Q1".to_string()), Some("original".to_string()), false));
        let mut ctx = wa::ContextInfo::default();
        ctx.is_forwarded = Some(true);
        let f = wa::Message::text_with_context("fwd", ctx);
        assert_eq!(quote_info(&f), (None, None, true));
        assert_eq!(quote_info(&wa::Message::text("plain")), (None, None, false));
    }

    #[test]
    fn reaction_summary_counts_and_finds_own() {
        let r = |m: &str, who: &str, e: &str| (m.to_string(), who.to_string(), e.to_string());
        let all = vec![r("A", "me", "\u{1F44D}"), r("A", "x@lid", "\u{1F44D}"), r("A", "y@lid", "\u{2764}"), r("B", "x@lid", "\u{1F602}")];
        assert_eq!(reaction_summary(&all, Some("A")), "\u{1F44D} 2  \u{2764}");
        assert_eq!(reaction_summary(&all, Some("B")), "\u{1F602}");
        assert_eq!(reaction_summary(&all, None), "");
        assert_eq!(my_reaction(&all, Some("A")), "\u{1F44D}");
        assert_eq!(my_reaction(&all, Some("B")), "");
    }

    /// Remote edits must come from the message's author; revokes of unknown ids change nothing.
    #[test]
    fn remote_edit_and_revoke_respect_authorship() {
        open_test_db();
        let chat = "remote_chg_1@lid";
        let theirs = store::StoredMsg { ts: 7000, text: "theirs".into(), wa_id: Some("T1".into()), sender_jid: Some("42@lid".into()), ..Default::default() };
        let mine = store::StoredMsg { ts: 7001, mine: true, text: "mine".into(), wa_id: Some("M1".into()), ..Default::default() };
        store::add_message(chat, "R", &theirs).unwrap();
        store::add_message(chat, "R", &mine).unwrap();

        apply_remote_change(chat, "T1", Some("forged".into()), false, "999@lid"); // wrong author
        assert_eq!(store::get_message(chat, "T1").unwrap().unwrap().text, "theirs");
        apply_remote_change(chat, "T1", Some("fixed".into()), false, "42@lid");
        let t = store::get_message(chat, "T1").unwrap().unwrap();
        assert!(t.edited && t.text == "fixed");
        apply_remote_change(chat, "M1", Some("from my phone".into()), true, "me");
        assert_eq!(store::get_message(chat, "M1").unwrap().unwrap().text, "from my phone");
        apply_remote_change(chat, "M1", None, false, "42@lid"); // someone else revoking my message in a DM
        assert!(!store::get_message(chat, "M1").unwrap().unwrap().deleted);
        apply_remote_change(chat, "M1", None, true, "me");
        assert!(store::get_message(chat, "M1").unwrap().unwrap().deleted);
        apply_remote_change(chat, "NOPE", None, true, "me"); // unknown id: no panic, no change
    }

    #[test]
    fn media_without_text_is_described_not_dropped() {
        let mut m = wa::Message::default();
        assert_eq!(describe_message(&m), None, "protocol-only message has nothing to show");
        m.conversation = Some("plain".into());
        assert_eq!(describe_message(&m).as_deref(), Some("plain"));
        let mut img = wa::Message::default();
        img.image_message = Some(Default::default()).into();
        assert_eq!(describe_message(&img).as_deref(), Some("[Photo]"));
    }

    /// Only the newest page of a chat is loaded; unopened chats hold just a preview line.
    #[test]
    fn chat_pages_load_on_select_only() {
        open_test_db();
        let jid = "paging_test_1@lid";
        for i in 0..(PAGE_SIZE as i64 + 50) {
            store::add_message(jid, "Pager", &store::StoredMsg { ts: 1000 + i, mine: false, sender: String::new(), text: format!("m{i}"), wa_id: None, ..Default::default() }).unwrap();
        }
        reload_all();
        assert_eq!(texts_of(jid).len(), 1, "unopened chat must hold only its preview");
        select_chat(jid);
        let t = texts_of(jid);
        assert_eq!(t.len(), PAGE_SIZE);
        assert_eq!(t.last().unwrap(), &format!("m{}", PAGE_SIZE as i64 + 49), "newest message is last");
    }
}

/// Mouse-wheel notches scroll 60 px in Slint, which is too fast for lists of 70 px rows. Each notch is
/// scaled down; touchpad (pixel) scrolling is left alone. `WHATNODE_SCROLL` (0.1 - 2.0) overrides the factor.
const WHEEL_FACTOR: f32 = 0.4;

fn wheel_factor() -> f32 {
    std::env::var("WHATNODE_SCROLL").ok().and_then(|v| v.parse::<f32>().ok()).map(|f| f.clamp(0.1, 2.0)).unwrap_or(WHEEL_FACTOR)
}

fn install_slow_wheel(ui: &MainWindow) {
    use slint::winit_030::{winit, EventResult, WinitWindowAccessor};
    let factor = wheel_factor();
    let cursor = std::cell::Cell::new(slint::LogicalPosition::new(0.0, 0.0));
    ui.window().on_winit_window_event(move |win, ev| match ev {
        winit::event::WindowEvent::CursorMoved { position, .. } => {
            let p = position.to_logical::<f32>(win.scale_factor() as f64);
            cursor.set(slint::LogicalPosition::new(p.x, p.y));
            EventResult::Propagate
        }
        winit::event::WindowEvent::MouseWheel { delta: winit::event::MouseScrollDelta::LineDelta(lx, ly), .. } => {
            win.dispatch_event(slint::platform::WindowEvent::PointerScrolled {
                position: cursor.get(),
                delta_x: lx * 60.0 * factor,
                delta_y: ly * 60.0 * factor,
            });
            EventResult::PreventDefault
        }
        _ => EventResult::Propagate,
    });
}

fn main() {
    let level = match std::env::var("WHATSRUST_LOG").as_deref() {
        Ok("trace") => log::LevelFilter::Trace,
        Ok("debug") => log::LevelFilter::Debug,
        _ => log::LevelFilter::Warn,
    };
    if log::set_logger(&FileLogger).is_ok() {
        log::set_max_level(level);
    }
    lock_down_data_dir();
    let ui = MainWindow::new().expect("create window");
    install_slow_wheel(&ui);
    let weak = ui.as_weak();
    UI_WEAK.with(|u| *u.borrow_mut() = Some(weak.clone()));
    let (ptx, prx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let _ = PIC_TX.set(ptx);
    let pic_rx = Some(prx);
    load_history();
    load_contact_cache();
    ui.set_version(env!("CARGO_PKG_VERSION").into());
    ui.invoke_set_dark(load_dark());
    ui.on_theme_changed(|dark| {
        let _ = std::fs::create_dir_all(data_dir());
        let _ = std::fs::write(theme_path(), if dark { "dark" } else { "light" });
    });
    refresh(&ui);
    ui.set_storage_info(storage_summary(STATE.with(|s| s.borrow().chats.len())).into());

    // --- UI callbacks -----------------------------------------------------
    // Debounced full-text search: restart a 200 ms timer on every keystroke and
    // query the FTS5 index only once typing pauses.
    {
        let timer = Rc::new(slint::Timer::default());
        let pending = Rc::new(RefCell::new(String::new()));
        let w = weak.clone();
        ui.on_search(move |q| {
            *pending.borrow_mut() = q.to_string();
            let (w2, p2) = (w.clone(), pending.clone());
            timer.start(slint::TimerMode::SingleShot, std::time::Duration::from_millis(200), move || {
                let query = p2.borrow().clone();
                let hits = store::search(&query, 40).unwrap_or_else(|e| {
                    log_line(&format!("db: search failed: {e}"));
                    vec![]
                });
                if let Some(ui) = w2.upgrade() {
                    let items: Vec<SearchItem> = hits
                        .into_iter()
                        .map(|h| SearchItem { jid: h.jid.into(), name: h.name.into(), snippet: h.snippet.replace('\n', " ").into() })
                        .collect();
                    ui.set_search_results(ModelRc::new(VecModel::from(items)));
                }
            });
        });
    }
    {
        let w = weak.clone();
        ui.on_select(move |jid| {
            let was_marked = STATE.with(|s| s.borrow().chats.iter().any(|c| c.jid == canon_jid(&jid) && c.marked_unread));
            select_chat(&jid);
            if was_marked {
                start_chat_action(&w, &jid, "read");
            }
            if let Some(ui) = w.upgrade() {
                ui.set_selected_jid(jid);
                refresh(&ui);
            }
        });
    }
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Outgoing>();
    {
        let tx = tx.clone();
        let w = weak.clone();
        ui.on_send(move |text| {
            let Some(ui) = w.upgrade() else { return };
            let jid = ui.get_selected_jid().to_string();
            let edit_id = ui.get_edit_id().to_string();
            if !edit_id.is_empty() {
                return start_edit(&ui, &w, &jid, &edit_id, text.to_string());
            }
            match take_reply(&ui, &jid) {
                Ok(reply) => begin_send(&ui, &tx, text.to_string(), reply, false),
                Err(e) => show_toast(&w, e),
            }
        });
    }
    {
        let w = weak.clone();
        ui.on_react(move |id, emoji| {
            let Some(ui) = w.upgrade() else { return };
            let jid = ui.get_selected_jid().to_string();
            let id = id.to_string();
            let Some(client) = current_client() else { return show_toast(&w, "Reaction failed: not connected".into()) };
            let msg = match store::get_message(&jid, &id) {
                Ok(Some(m)) => m,
                Ok(None) => return show_toast(&w, "Reaction failed: message no longer stored".into()),
                Err(e) => return show_toast(&w, format!("Reaction failed: {e}")),
            };
            // Picking the emoji you already used removes the reaction (an empty emoji revokes it).
            let had = store::reactions_for(&jid).unwrap_or_default();
            let new_emoji = if my_reaction(&had, Some(&id)) == emoji.as_str() { String::new() } else { emoji.to_string() };
            let from_me = msg.mine;
            let sender = msg.sender_jid.clone();
            let (jid2, id2, e2) = (jid.clone(), id.clone(), new_emoji.clone());
            run_op(
                &w,
                "Reaction",
                async move {
                    let chat: Jid = jid2.parse().map_err(|e| format!("bad chat id: {e}"))?;
                    let sender: Option<Jid> = match sender {
                        Some(s) if !from_me => Some(s.parse().map_err(|e| format!("bad sender address: {e}"))?),
                        _ => None,
                    };
                    let target = whatsapp_rust::MessageRef::new(&chat, whatsapp_rust::MessageId::new(id2.as_str()).map_err(|e| e.to_string())?, sender.as_ref(), from_me)
                        .map_err(|e| e.to_string())?;
                    tokio::time::timeout(std::time::Duration::from_secs(30), client.send_reaction(&target, &e2))
                        .await
                        .map_err(|_| "timed out - delivery unconfirmed".to_string())?
                        .map(|_| ())
                        .map_err(|e| e.to_string())
                },
                move || {
                    if let Err(e) = store::set_reaction(&jid, &id, "me", &new_emoji) {
                        log_line(&format!("db: set_reaction failed: {e}"));
                    }
                },
            );
        });
    }
    {
        let tx = tx.clone();
        let w = weak.clone();
        ui.on_forward(move |id, target| {
            let Some(ui) = w.upgrade() else { return };
            let from = ui.get_selected_jid().to_string();
            let msg = match store::get_message(&from, &id) {
                Ok(Some(m)) => m,
                Ok(None) => return show_toast(&w, "Forward failed: message no longer stored".into()),
                Err(e) => return show_toast(&w, format!("Forward failed: {e}")),
            };
            if msg.deleted || msg.text.is_empty() || is_media_placeholder(&msg.text) {
                return show_toast(&w, "Forward failed: only text messages can be forwarded".into());
            }
            let target = canon_jid(&target);
            // The forward shows up in the target chat as "Sending…" and turns into sent or "Not sent".
            begin_send_to(&ui, &tx, target, msg.text, None, true);
        });
    }
    {
        let w = weak.clone();
        ui.on_delete_msg(move |id, everyone| {
            let Some(ui) = w.upgrade() else { return };
            let jid = ui.get_selected_jid().to_string();
            start_delete(&w, &jid, &id, everyone);
        });
    }
    {
        let w = weak.clone();
        ui.on_star(move |id, on| {
            let Some(ui) = w.upgrade() else { return };
            let jid = ui.get_selected_jid().to_string();
            start_star(&w, &jid, &id, on);
        });
    }
    {
        let w = weak.clone();
        ui.on_load_media(move |tab| {
            let Some(ui) = w.upgrade() else { return };
            refresh_media_list(&ui, &tab);
        });
        ui.on_open_link(|u| open_link(&u));
        let w2 = weak.clone();
        ui.on_attach(move |jid, kind| start_attach(&w2, &jid, &kind));
        let w = weak.clone();
        ui.on_block_or_leave(move |jid, action| start_block_or_leave(&w, &jid, &action));
    }
    {
        let w = weak.clone();
        ui.on_load_older(move || load_older(&w));
        ui.set_lock_code_set(lock_code_is_set());
        ui.on_check_code(|c| verify_lock_code(&c));
        let w2 = weak.clone();
        ui.on_set_code(move |c| match set_lock_code(&c) {
            Ok(()) => {
                if let Some(ui) = w2.upgrade() {
                    ui.set_lock_code_set(true);
                }
            }
            Err(e) => show_toast(&w2, format!("Could not save the code: {e}")),
        });
        let w3 = weak.clone();
        ui.on_relock(move || relock(&w3));
        ui.set_app_lock_on(app_lock_enabled());
        ui.set_app_locked(app_lock_enabled());
        let w4 = weak.clone();
        ui.on_unlock_app(move |c| match try_unlock(&c) {
            Ok(true) => {
                if let Some(ui) = w4.upgrade() {
                    ui.set_app_locked(false);
                }
                true
            }
            Ok(false) => false,
            Err(secs) => {
                show_toast(&w4, format!("Too many wrong codes - try again in {secs} s"));
                false
            }
        });
        let w5 = weak.clone();
        ui.on_set_app_lock(move |on| {
            let r = if on { std::fs::write(app_lock_path(), b"1") } else { std::fs::remove_file(app_lock_path()) };
            match r {
                Ok(()) => {
                    if let Some(ui) = w5.upgrade() {
                        ui.set_app_lock_on(on);
                    }
                }
                Err(e) => show_toast(&w5, format!("Could not change the start-up lock: {e}")),
            }
        });
    }
    {
        let w = weak.clone();
        ui.on_media_click(move |id| {
            let Some(ui) = w.upgrade() else { return };
            let jid = ui.get_selected_jid().to_string();
            media_click(&w, &jid, &id);
        });
    }
    {
        let w = weak.clone();
        ui.on_chat_action(move |jid, action| start_chat_action(&w, &jid, &action));
    }
    {
        let w = weak.clone();
        ui.on_load_starred(move || {
            let Some(ui) = w.upgrade() else { return };
            refresh_starred(&ui);
        });
    }
    {
        // "Not sent · Retry": forget the failed copy (memory and outbox), then send it again.
        let tx = tx.clone();
        let w = weak.clone();
        ui.on_retry(move |text| {
            let Some(ui) = w.upgrade() else { return };
            let jid = ui.get_selected_jid().to_string();
            let gone: Vec<(String, i64)> = FAILED.with(|f| {
                f.borrow().iter().filter(|((j, _), t)| *j == jid && t.as_str() == text.as_str()).map(|(k, _)| k.clone()).collect()
            });
            let mut reply = None;
            let mut forwarded = false;
            for (j, ts) in gone {
                forwarded |= FORWARDS.with(|f| f.borrow_mut().remove(&(j.clone(), ts)));
                FAILED.with(|f| f.borrow_mut().remove(&(j.clone(), ts)));
                if let Some(r) = REPLIES.with(|m| m.borrow_mut().remove(&(j.clone(), ts))) {
                    reply = Some(r);
                }
                let _ = store::remove_failed(&j, ts, &text);
                STATE.with(|s| {
                    if let Some(c) = s.borrow_mut().chats.iter_mut().find(|c| c.jid == j) {
                        c.msgs.retain(|m| !(m.mine && m.ts == ts && m.id.is_none() && m.text == text.as_str()));
                    }
                });
            }
            begin_send(&ui, &tx, text.to_string(), reply, forwarded);
        });
    }
    {
        let w = weak.clone();
        ui.on_new_chat(move |input| {
            let digits: String = input.chars().filter(|c| c.is_ascii_digit()).collect();
            if digits.is_empty() {
                return;
            }
            let jid = canon_jid(&format!("{digits}@s.whatsapp.net"));
            STATE.with(|s| {
                let mut s = s.borrow_mut();
                if !s.chats.iter().any(|c| c.jid == jid) {
                    s.chats.push(Chat { jid: jid.clone(), name: format!("+{digits}"), unread: 0, loaded: true, msgs: vec![], ..Default::default() });
                    let _ = store::rename_chat(&jid, &format!("+{digits}"));
                }
            });
            select_chat(&jid);
            if let Some(ui) = w.upgrade() {
                ui.set_selected_jid(jid.into());
                refresh(&ui);
            }
        });
    }

    // --- WhatsApp session on its own small runtime -------------------------
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime");
        let _ = RT.set(rt.handle().clone());
        rt.block_on(async move {
            // Profile picture downloader.
            if let Some(prx) = pic_rx {
                tokio::spawn(pic_worker(prx, weak.clone()));
            }
            // Outgoing sends requested by the UI.
            let w_send = weak.clone();
            tokio::spawn(async move {
                while let Some(Outgoing { jid, text, ts, reply, forwarded }) = rx.recv().await {
                    let client = CLIENT.lock().unwrap().clone();
                    let Some(client) = client else {
                        log_line(&format!("send to {jid} dropped: not connected"));
                        show_toast(&w_send, "Not connected yet - message not sent".into());
                        report_send(&w_send, jid, text, ts, Err(()));
                        continue;
                    };
                    match jid.parse::<Jid>() {
                        Ok(to) => match send_text(&client, &to, &text, reply.as_ref(), forwarded).await {
                            Ok(id) => {
                                log_line(&format!("sent to {jid} (id {id})"));
                                report_send(&w_send, jid.clone(), text, ts, Ok(id));
                            }
                            Err(e) => {
                                report_send(&w_send, jid.clone(), text, ts, Err(()));
                                log_line(&format!("send to {jid} FAILED: {e}"));
                                show_toast(&w_send, format!("Send failed: {e}"));
                            }
                        },
                        Err(e) => {
                            report_send(&w_send, jid.clone(), text, ts, Err(()));
                            log_line(&format!("bad jid {jid}: {e}"));
                            show_toast(&w_send, format!("Bad chat id: {e}"));
                        }
                    }
                }
            });

            loop {
                let data_dir = std::env::var("APPDATA").map(|p| format!("{p}\\WhatsRust")).unwrap_or(".".into());
                let _ = std::fs::create_dir_all(&data_dir);
                let store = match SqliteStore::open(&format!("{data_dir}\\session.db")).await {
                    Ok(s) => s,
                    Err(e) => {
                        let w = weak.clone();
                        let msg = format!("Storage error: {e}");
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = w.upgrade() { ui.set_status(msg.into()); }
                        });
                        return;
                    }
                };

                let w_rcpt = weak.clone();
                let (w_qr, w_conn, w_msg, w_out, w_hist, w_disc, w_sync, w_chat, w_contact) =
                    (weak.clone(), weak.clone(), weak.clone(), weak.clone(), weak.clone(), weak.clone(), weak.clone(), weak.clone(), weak.clone());
                let bot = Bot::builder()
                    .with_backend(store)
                // A snapshot resync replays every contact/pin/archive/lock as an event: do not drop any.
                .with_event_delivery(whatsapp_rust::bot::EventDelivery::BoundedConcurrent { capacity: 16384, max_concurrency: 16 })
                    .on_qr_code(move |code, timeout| {
                        let w = w_qr.clone();
                        async move {
                            if let Some(buf) = qr_pixels(&code) {
                                let _ = slint::invoke_from_event_loop(move || {
                                    if let Some(ui) = w.upgrade() {
                                        ui.set_qr(Image::from_rgb8(buf));
                                        ui.set_has_qr(true);
                                        ui.set_qr_left(timeout.as_secs() as i32);
                                        ui.set_status(format!("QR valid for {}s", timeout.as_secs()).into());
                                    }
                                });
                            }
                        }
                    })
                    .on_connected(move |client| {
                        let w = w_conn.clone();
                        async move {
                            EVER_CONNECTED.store(true, std::sync::atomic::Ordering::SeqCst);
                            // First run with this build (no saved contacts yet): replay the account's app state so
                            // contact names, pins, archives, mutes and locked chats from before are applied too.
                            if store::all_contacts().map(|c| c.is_empty()).unwrap_or(false) && !RESYNC_STARTED.swap(true, std::sync::atomic::Ordering::SeqCst) {
                                let c2 = client.clone();
                                tokio::spawn(async move {
                                    use whatsapp_rust::{AppStateResyncMode, WAPatchName};
                                    tokio::time::sleep(std::time::Duration::from_secs(20)).await; // let the initial sync settle
                                    let cols = [WAPatchName::CriticalUnblockLow, WAPatchName::Regular, WAPatchName::RegularHigh, WAPatchName::RegularLow];
                                    match c2.resync_app_state(cols, AppStateResyncMode::Snapshot).await {
                                        Ok(r) => log_line(&format!("app-state resync: synced {:?}, unsynced {:?}", r.synced, r.unsynced().collect::<Vec<_>>())),
                                        Err(e) => log_line(&format!("app-state resync failed: {e}")),
                                    }
                                });
                            }
                            *CLIENT.lock().unwrap_or_else(|p| p.into_inner()) = Some(client.clone());
                            let w2 = w.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = w.upgrade() {
                                    ui.set_paired(true);
                                    ui.set_offline(false);
                                    ui.set_status("Connected".into());
                                    // The library may have learned new phone<->LID pairs since startup.
                                    sync_aliases_from_session();
                                    refresh(&ui);
                                }
                            });
                            tokio::spawn(fetch_group_names(client, w2, true));
                        }
                    })
                    .on_event_for(&[EventKind::Disconnected, EventKind::ConnectFailure], move |_ev, _client| {
                        let w = w_disc.clone();
                        async move {
                            // The library reconnects on its own; reflect the state and refuse sends meanwhile.
                            *CLIENT.lock().unwrap_or_else(|p| p.into_inner()) = None;
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = w.upgrade() { ui.set_offline(true); }
                            });
                        }
                    })
                    .on_event_for(&[EventKind::Receipt], move |ev, _client| {
                        // Delivered / read receipts from the people we wrote to (ticks under our messages).
                        let w = w_rcpt.clone();
                        async move {
                            let Event::Receipt(r) = &*ev else { return };
                            if r.source.is_from_me {
                                return;
                            }
                            let level = match r.r#type {
                                whatsapp_rust::types::presence::ReceiptType::Delivered => 2,
                                whatsapp_rust::types::presence::ReceiptType::Read | whatsapp_rust::types::presence::ReceiptType::Played => 3,
                                _ => return,
                            };
                            let chat = r.source.chat.to_string();
                            let ids: Vec<String> = r.message_ids.iter().map(|i| i.to_string()).collect();
                            let _ = slint::invoke_from_event_loop(move || {
                                let chat = canon_jid(&chat);
                                for id in &ids {
                                    if let Err(e) = store::set_receipt(&chat, id, level) {
                                        log_line(&format!("db: receipt failed: {e}"));
                                    }
                                }
                                if STATE.with(|s| s.borrow().selected.as_deref() == Some(chat.as_str())) {
                                    if let Some(ui) = w.upgrade() {
                                        refresh(&ui);
                                    }
                                }
                            });
                        }
                    })
                    .on_event_for(&[EventKind::StarUpdate, EventKind::DeleteMessageForMeUpdate], move |ev, _client| {
                        // Changes made on another device of this account arrive as app-state updates.
                        let w = w_sync.clone();
                        async move {
                            let change: Option<(String, String, Option<bool>)> = match &*ev {
                                Event::StarUpdate(u) => Some((u.chat_jid.to_string(), u.message_id.clone(), Some(u.action.starred.unwrap_or(false)))),
                                Event::DeleteMessageForMeUpdate(u) => Some((u.chat_jid.to_string(), u.message_id.clone(), None)),
                                _ => None,
                            };
                            let Some((chat, id, star)) = change else { return };
                            let _ = slint::invoke_from_event_loop(move || {
                                let chat = canon_jid(&chat);
                                let r = match star {
                                    Some(on) => store::set_starred(&chat, &id, on),
                                    None => store::delete_message(&chat, &id),
                                };
                                if let Err(e) = r {
                                    log_line(&format!("db: synced change failed: {e}"));
                                }
                                reload_all();
                                if let Some(ui) = w.upgrade() {
                                    refresh_starred(&ui);
                                    refresh(&ui);
                                }
                            });
                        }
                    })
                    .on_event_for(
                        &[EventKind::PinUpdate, EventKind::MuteUpdate, EventKind::ArchiveUpdate, EventKind::LockChatUpdate, EventKind::MarkChatAsReadUpdate, EventKind::FavoritesUpdate],
                        move |ev, _client| {
                            // Chat settings changed on the phone (or echoed from this device).
                            let w = w_chat.clone();
                            async move {
                                enum Ch {
                                    Flag(String, store::ChatFlag, bool),
                                    Mute(String, i64),
                                    Favs(Vec<String>),
                                }
                                let ch = match &*ev {
                                    Event::PinUpdate(u) => Ch::Flag(u.jid.to_string(), store::ChatFlag::Pinned, u.action.pinned.unwrap_or(false)),
                                    Event::ArchiveUpdate(u) => Ch::Flag(u.jid.to_string(), store::ChatFlag::Archived, u.action.archived.unwrap_or(false)),
                                    Event::LockChatUpdate(u) => Ch::Flag(u.jid.to_string(), store::ChatFlag::Locked, u.action.locked.unwrap_or(false)),
                                    Event::MarkChatAsReadUpdate(u) => Ch::Flag(u.jid.to_string(), store::ChatFlag::MarkedUnread, !u.action.read.unwrap_or(true)),
                                    Event::MuteUpdate(u) => {
                                        let m = if u.action.muted.unwrap_or(false) { u.action.mute_end_timestamp.unwrap_or(-1) } else { 0 };
                                        Ch::Mute(u.jid.to_string(), m)
                                    }
                                    Event::FavoritesUpdate(u) => {
                                        FAV_KNOWN.store(true, std::sync::atomic::Ordering::SeqCst);
                                        Ch::Favs(u.action.favorites.iter().filter_map(|f| f.id.clone()).collect())
                                    }
                                    _ => return,
                                };
                                let _ = slint::invoke_from_event_loop(move || {
                                    let r = match ch {
                                        Ch::Flag(j, f, on) => store::set_chat_flag(&canon_jid(&j), f, on),
                                        Ch::Mute(j, m) => store::set_mute(&canon_jid(&j), m),
                                        Ch::Favs(list) => store::set_favorites(&list.iter().map(|j| canon_jid(j)).collect::<Vec<_>>()),
                                    };
                                    if let Err(e) = r {
                                        log_line(&format!("db: synced chat setting failed: {e}"));
                                    }
                                    reload_all();
                                    if let Some(ui) = w.upgrade() {
                                        refresh(&ui);
                                    }
                                });
                            }
                        },
                    )
                    .on_event_for(&[EventKind::ContactUpdate], move |ev, _client| {
                        // Names saved in the phone's address book.
                        let w = w_contact.clone();
                        async move {
                            let Event::ContactUpdate(u) = &*ev else { return };
                            let name = u.action.full_name.clone().filter(|n| !n.trim().is_empty()).or_else(|| u.action.first_name.clone().filter(|n| !n.trim().is_empty()));
                            let Some(name) = name else { return };
                            let mut keys = vec![u.jid.to_string()];
                            keys.extend(u.action.lid_jid.clone());
                            keys.extend(u.action.pn_jid.clone());
                            let _ = slint::invoke_from_event_loop(move || {
                                for k in keys.iter().filter(|k| !k.ends_with("@g.us")) {
                                    if let Err(e) = store::set_contact(k, &name) {
                                        log_line(&format!("db: set_contact failed: {e}"));
                                    }
                                    // The chat is stored under the canonical (LID) address.
                                    let c = canon_jid(k);
                                    if &c != k {
                                        let _ = store::set_contact(&c, &name);
                                    }
                                }
                                schedule_contact_refresh(w);
                            });
                        }
                    })
                    .on_event_for(&[EventKind::HistorySync], move |ev, _client| {
                        let w = w_hist.clone();
                        async move {
                            let Event::HistorySync(h) = &*ev else { return };
                            let Some(hs) = h.get() else { return };
                            let push: std::collections::HashMap<String, String> = hs
                                .pushnames
                                .iter()
                                .filter_map(|p| Some((p.id.clone()?, p.pushname.clone()?)))
                                .collect();
                            let mut out: Vec<(String, String, Vec<Msg>)> = Vec::new();
                            for conv in &hs.conversations {
                                let jid = conv.id.clone();
                                if jid.ends_with("@broadcast") || jid.ends_with("@newsletter") { continue; }
                                let name = conv.name.clone().or_else(|| push.get(&jid).cloned()).unwrap_or_default();
                                let mut msgs: Vec<Msg> = Vec::new();
                                for hm in conv.messages.iter() {
                                    let Some(wm) = hm.message.as_option() else { continue };
                                    let Some(text) = wm.message.as_option().and_then(describe_message) else { continue };
                                    let mine = wm.key.as_option().map(|k| k.from_me.unwrap_or(false)).unwrap_or(false);
                                    let is_group = jid.ends_with("@g.us");
                                    let (reply_id, reply_text, forwarded) = wm.message.as_option().map(quote_info).unwrap_or_default();
                                    let key = wm.key.as_option();
                                    let msg_id = wm.key.as_option().and_then(|k| k.id.clone());
                                    let media = msg_id.as_deref().and_then(|id| wm.message.as_option().and_then(|m| media_record(m, id)));
                                    msgs.push(Msg {
                                        media,
                                        text,
                                        mine,
                                        ts: wm.message_timestamp.unwrap_or(0) as i64,
                                        sender: if is_group && !mine { wm.push_name.clone().unwrap_or_default() } else { String::new() },
                                        id: key.and_then(|k| k.id.clone()),
                                        sender_jid: if mine { None } else { key.and_then(|k| k.participant.clone().or_else(|| k.remote_jid.clone())) },
                                        reply_id,
                                        reply_text,
                                        forwarded,
                                        ..Default::default()
                                    });
                                }
                                // Oldest first (stable, so equal timestamps keep the sync's own order), newest HISTORY_PER_CHAT kept.
                                msgs.sort_by_key(|m| m.ts);
                                if msgs.len() > HISTORY_PER_CHAT {
                                    msgs.drain(..msgs.len() - HISTORY_PER_CHAT);
                                }
                                if !msgs.is_empty() { out.push((jid, name, msgs)); }
                            }
                            let aliases: Vec<(String, String)> = hs
                                .phone_number_to_lid_mappings
                                .iter()
                                .filter_map(|m| Some((user_of(m.pn_jid.as_deref()?), user_of(m.lid_jid.as_deref()?))))
                                .collect();
                            if out.is_empty() && aliases.is_empty() { return; }
                            let _ = slint::invoke_from_event_loop(move || {
                                learn_aliases(aliases);
                                sync_aliases_from_session();
                                merge_history(out);
                                if let Some(ui) = w.upgrade() { refresh(&ui); }
                            });
                        }
                    })
                    .on_logged_out(move |_| {
                        let w = w_out.clone();
                        async move {
                            LOGGED_OUT.store(true, std::sync::atomic::Ordering::SeqCst);
                            *CLIENT.lock().unwrap_or_else(|p| p.into_inner()) = None;
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = w.upgrade() {
                                    ui.set_paired(false);
                                    ui.set_has_qr(false);
                                    ui.set_status("Logged out. Restart to pair again.".into());
                                }
                            });
                        }
                    })
                    .on_message(move |ctx| {
                        let w = w_msg.clone();
                        async move {
                            let src = &ctx.info.source;
                            // Someone (or another of our devices) reacted to a message.
                            if let Some(r) = ctx.message.get_base_message().reaction_message.as_option() {
                                if let Some(target) = r.key.as_option().and_then(|k| k.id.clone()) {
                                    let chat = src.chat.to_string();
                                    let reactor = if src.is_from_me { "me".to_string() } else { src.sender.to_string() };
                                    let emoji = r.text.clone().unwrap_or_default();
                                    let w = w.clone();
                                    let _ = slint::invoke_from_event_loop(move || {
                                        let chat = canon_jid(&chat);
                                        if let Err(e) = store::set_reaction(&chat, &target, &reactor, &emoji) {
                                            log_line(&format!("db: set_reaction failed: {e}"));
                                        }
                                        if let Some(ui) = w.upgrade() { refresh(&ui); }
                                    });
                                }
                                return;
                            }
                            // Someone edited or deleted a message (or another of our devices did).
                            if let Some(p) = ctx.message.get_base_message().protocol_message.as_option() {
                                use wa::message::protocol_message::Type as PT;
                                let target = p.key.as_option().and_then(|k| k.id.clone());
                                let (chat, from_me, sender) = (src.chat.to_string(), src.is_from_me, src.sender.to_string());
                                let change = match (p.r#type, target) {
                                    (Some(PT::REVOKE), Some(id)) => Some((id, None)),
                                    (Some(PT::MessageEdit), Some(id)) => p.edited_message.as_option().and_then(describe_message).map(|t| (id, Some(t))),
                                    _ => None,
                                };
                                if let Some((id, new_text)) = change {
                                    let w = w.clone();
                                    let _ = slint::invoke_from_event_loop(move || {
                                        let chat = canon_jid(&chat);
                                        apply_remote_change(&chat, &id, new_text, from_me, &sender);
                                        if let Some(ui) = w.upgrade() { refresh(&ui); }
                                    });
                                }
                                return;
                            }
                            let Some(text) = describe_message(&ctx.message) else { return };
                            let chat = src.chat.to_string();
                            let push = ctx.info.push_name.to_string();
                            let is_group = src.is_group;
                            // Learn the phone-number <-> LID pair of this person from the message envelope.
                            let mut alias: Option<(String, String)> = None;
                            if !is_group {
                                let others = if src.is_from_me {
                                    [src.recipient.as_ref(), src.recipient_alt.as_ref()]
                                } else {
                                    [src.sender_alt.as_ref(), None]
                                };
                                let (mut pn, mut lid) = (None, None);
                                for j in std::iter::once(&src.chat).chain(others.into_iter().flatten()) {
                                    if j.is_lid() { lid.get_or_insert(j.user.to_string()); }
                                    else if j.is_pn() { pn.get_or_insert(j.user.to_string()); }
                                }
                                if let (Some(p), Some(l)) = (pn, lid) { alias = Some((p, l)); }
                            }
                            // A DM's display name comes from the other party's messages only;
                            // our own messages carry our own push name.
                            let dm_name = if !is_group && !src.is_from_me { push.clone() } else { String::new() };
                            let (reply_id, reply_text, forwarded) = quote_info(&ctx.message);
                            let msg = Msg {
                                text,
                                mine: src.is_from_me,
                                ts: ctx.info.timestamp.as_secs(),
                                sender: if is_group && !src.is_from_me { push } else { String::new() },
                                id: Some(ctx.info.id.to_string()),
                                sender_jid: if src.is_from_me { None } else { Some(src.sender.to_string()) },
                                reply_id,
                                reply_text,
                                forwarded,
                                media: media_record(&ctx.message, &ctx.info.id),
                                ..Default::default()
                            };
                            let (chat2, w2) = (chat.clone(), w.clone());
                            let unknown_group = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                            let flag = unknown_group.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(pair) = alias {
                                    learn_aliases(vec![pair]);
                                }
                                let name = if is_group {
                                    let known = GROUP_NAMES.with(|n| n.borrow().get(&chat2).cloned());
                                    flag.store(known.is_none(), std::sync::atomic::Ordering::Relaxed);
                                    known.unwrap_or_default()
                                } else {
                                    dm_name
                                };
                                let incoming = (!msg.mine && chrono::Local::now().timestamp() - msg.ts < 60).then(|| (msg.sender.clone(), msg.text.clone()));
                                push_message(chat2.clone(), name, msg);
                                if let Some(ui) = w2.upgrade() {
                                    refresh(&ui);
                                    if let Some((sender, text)) = incoming {
                                        notify_incoming(&ui, &chat2, &sender, &text);
                                    }
                                }
                            });
                            if is_group {
                                // Give the UI thread a moment, then fetch names if this group was unknown.
                                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                                if unknown_group.load(std::sync::atomic::Ordering::Relaxed) {
                                    fetch_group_names(ctx.client.clone(), w, false).await;
                                }
                            }
                        }
                    })
                    .build()
                    .await;
                match bot {
                    Ok(bot) => {
                        let reason = bot.run().await;
                        eprintln!("session ended: {reason:?}");
                    }
                    Err(e) => eprintln!("bot build failed: {e}"),
                }

                // The session ended. If we never got paired, every QR code of that round expired
                // and the library shut the connection down: start a new round so the QR refreshes
                // by itself. A paired session that ended (logout, shutdown) is left alone.
                if EVER_CONNECTED.load(std::sync::atomic::Ordering::SeqCst) || LOGGED_OUT.load(std::sync::atomic::Ordering::SeqCst) {
                    break;
                }
                let w = weak.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = w.upgrade() {
                        ui.set_has_qr(false);
                        ui.set_status("QR expired - getting a new one…".into());
                    }
                });
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
        });
    });

    ui.run().expect("run ui");
}

// silence unused warnings for trait imports on some feature sets
#[allow(dead_code)]
fn _unused(_: SharedString, _: Rc<()>, m: &dyn Model<Data = ()>) { let _ = m; }

#[cfg(test)]
mod url_tests {
    use super::*;

    #[test]
    fn attachments_are_built_from_the_upload_result() {
        let up = Uploaded {
            url: "https://cdn/x".into(),
            direct_path: "/v/x".into(),
            media_key: [7; 32],
            file_enc_sha256: [8; 32],
            file_sha256: [9; 32],
            file_length: 42,
            media_key_timestamp: 1700000000,
        };
        let doc = build_attachment(false, &up, "application/pdf", "a.pdf");
        let d = doc.document_message.as_option().unwrap();
        assert_eq!(d.file_name.as_deref(), Some("a.pdf"));
        assert_eq!(d.file_length, Some(42));
        assert_eq!(d.mimetype.as_deref(), Some("application/pdf"));
        assert_eq!(describe_message(&doc).as_deref(), Some("[Document] a.pdf"));
        let img = build_attachment(true, &up, "image/png", "p.png");
        assert!(img.image_message.as_option().is_some() && img.document_message.as_option().is_none());
        assert_eq!(describe_message(&img).as_deref(), Some("[Photo]"));
        assert_eq!(mime_for("PNG"), "image/png");
        assert_eq!(mime_for("exe"), "application/octet-stream");
    }

    #[test]
    fn first_url_is_extracted_and_trimmed() {
        assert_eq!(first_url("see https://example.com/a?b=1, ok").as_deref(), Some("https://example.com/a?b=1"));
        assert_eq!(first_url("(http://x.org/p).").as_deref(), Some("http://x.org/p"));
        assert_eq!(first_url("no link"), None);
        assert_eq!(first_url("https://"), None);
    }

    #[test]
    fn only_plain_urls_are_opened() {
        // open_link must ignore anything that is not exactly one http(s) URL
        assert_eq!(first_url("file:///C:/Windows/notepad.exe"), None);
        assert_ne!(first_url("https://a.com extra").as_deref(), Some("https://a.com extra"));
    }
}
