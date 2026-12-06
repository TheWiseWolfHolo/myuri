//! Capture worker: works out what the user has selected when the panel is
//! asked for.
//!
//! The order is chosen to disturb the system as little as possible:
//!
//! 1. UI Automation reads the selection outright, where the program supports
//!    it and asking is free. Nothing is typed and the clipboard is untouched.
//! 2. File Explorer and the desktop are asked for their selected files.
//! 3. Otherwise a copy shortcut is sent and the clipboard read, then put back.
//!    Ctrl+C is never sent to a terminal, where it would interrupt a running
//!    command. A picture copied moments ago is taken instead and nothing is
//!    sent: it is what the user is about to ask about, and waiting out the
//!    shortcut would only hold the panel back.
//! 4. With nothing selected, something copied in the last few seconds stands in.
//!
//! A program that answers the shortcut after the wait has run out still has
//! its copy undone, so the clipboard ends up as it was either way.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
use windows::Win32::System::DataExchange::{AddClipboardFormatListener, CountClipboardFormats};
use windows::Win32::System::Threading::{GetCurrentThreadId, INFINITE};
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, DispatchMessageW, GA_PARENT, GUITHREADINFO, GetAncestor, GetGUIThreadInfo,
    GetWindowThreadProcessId, MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_NOREMOVE,
    PM_REMOVE, PeekMessageW, PostThreadMessageW, QS_ALLINPUT, WM_APP, WM_CLIPBOARDUPDATE,
    WindowFromPoint,
};
use windows::core::w;

use myuri_core::config::{self, ContentKind};
use myuri_core::gesture::Pos;

use crate::applog::{debug, info};
use crate::clipboard;
use crate::events::{UiMsg, UiSender};
use crate::keys::{self, Chord};
use crate::shell;
use crate::uia::{Selection, Uia};
use crate::win::{self, WindowInfo};

const WM_WAKE: u32 = WM_APP + 1;
/// A press must last this long before its selection is read ahead of the
/// panel. Ordinary clicks are shorter, so they cost nothing.
const READ_AHEAD_MS: u64 = 120;
/// A picture copied this recently is offered without first trying a copy
/// shortcut.
const FRESH_IMAGE_MS: u64 = 5_000;
/// How long a copy shortcut that went unanswered is still watched.
const LATE_COPY_MS: u64 = 1_500;

pub enum Content {
    Text(String),
    Image(Image),
    Files(Vec<PathBuf>),
}

impl Content {
    pub fn kind(&self) -> ContentKind {
        match self {
            Content::Text(_) => ContentKind::Text,
            Content::Image(_) => ContentKind::Image,
            Content::Files(_) => ContentKind::Files,
        }
    }
}

pub struct Image {
    pub format: ImageFormat,
    pub bytes: Vec<u8>,
}

impl Image {
    /// Models take PNG, not the bare bitmap the clipboard holds. A bitmap that
    /// cannot be converted is kept as it is.
    pub fn into_png(self) -> Self {
        match self.format {
            ImageFormat::Png => self,
            ImageFormat::Dib => match dib_to_png(&self.bytes) {
                Some(bytes) => Self { format: ImageFormat::Png, bytes },
                None => self,
            },
        }
    }

    /// Width and height in pixels, read from the header.
    pub fn dimensions(&self) -> Option<(u32, u32)> {
        let bytes = &self.bytes;
        let field = |at: usize| -> Option<[u8; 4]> { bytes.get(at..at + 4)?.try_into().ok() };
        match self.format {
            // Signature, chunk length, "IHDR", then big-endian width and height.
            ImageFormat::Png if bytes.get(12..16) == Some(b"IHDR") => {
                Some((u32::from_be_bytes(field(16)?), u32::from_be_bytes(field(20)?)))
            }
            ImageFormat::Png => None,
            // Header size, then width and height; a negative height means the
            // rows run top to bottom.
            ImageFormat::Dib => {
                let header = u32::from_le_bytes(field(0)?);
                if header == 12 {
                    let w = u16::from_le_bytes(bytes.get(4..6)?.try_into().ok()?);
                    let h = u16::from_le_bytes(bytes.get(6..8)?.try_into().ok()?);
                    Some((u32::from(w), u32::from(h)))
                } else if header >= 40 {
                    Some((
                        i32::from_le_bytes(field(4)?).unsigned_abs(),
                        i32::from_le_bytes(field(8)?).unsigned_abs(),
                    ))
                } else {
                    None
                }
            }
        }
    }
}

/// Longest side sent to a model; larger pictures are scaled down.
const LONGEST_IMAGE_SIDE: u32 = 2400;

/// Prepend a 14-byte `BITMAPFILEHEADER` to a raw clipboard DIB/DIBV5.
///
/// `image 0.25`'s `BmpDecoder::new_without_file_header` adds an extra 12-byte
/// bitmask offset for `BITMAPV4HEADER`/`BITMAPV5HEADER` with `BI_BITFIELDS` even
/// though those headers already store the masks inline. Supplying an explicit
/// `bfOffBits` avoids that 12-byte pixel shift / EOF failure.
fn dib_to_bmp(dib: &[u8]) -> Option<Vec<u8>> {
    let field = |at: usize| -> Option<[u8; 4]> { dib.get(at..at + 4)?.try_into().ok() };
    let header_size = u32::from_le_bytes(field(0)?) as usize;
    if header_size < 12 || header_size > dib.len() {
        return None;
    }
    let (extra_masks, palette_bytes) = if header_size == 12 {
        let bits = u16::from_le_bytes(dib.get(10..12)?.try_into().ok()?);
        let palette = if bits <= 8 { (1usize << bits) * 3 } else { 0 };
        (0usize, palette)
    } else if header_size >= 40 {
        let bits = u16::from_le_bytes(dib.get(14..16)?.try_into().ok()?);
        let compression = u32::from_le_bytes(field(16)?);
        let clr_used = u32::from_le_bytes(field(32)?) as usize;
        // Only 40-byte BITMAPINFOHEADER places bitfield masks after the header.
        let masks = if header_size == 40 {
            match compression {
                3 => 12, // BI_BITFIELDS
                6 => 16, // BI_ALPHABITFIELDS
                _ => 0,
            }
        } else {
            0
        };
        let entries = if clr_used > 0 {
            clr_used
        } else if bits <= 8 {
            1usize << bits
        } else {
            0
        };
        (masks, entries.checked_mul(4)?)
    } else {
        return None;
    };
    let pixel_offset = 14usize
        .checked_add(header_size)?
        .checked_add(extra_masks)?
        .checked_add(palette_bytes)?;
    let total_size = 14usize.checked_add(dib.len())?;
    if pixel_offset > total_size {
        return None;
    }
    let total_size_u32 = u32::try_from(total_size).ok()?;
    let pixel_offset_u32 = u32::try_from(pixel_offset).ok()?;
    let mut bmp = Vec::with_capacity(total_size);
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&total_size_u32.to_le_bytes());
    bmp.extend_from_slice(&0u32.to_le_bytes());
    bmp.extend_from_slice(&pixel_offset_u32.to_le_bytes());
    bmp.extend_from_slice(dib);
    Some(bmp)
}

fn encode_picture_png(mut picture: image::DynamicImage) -> Option<Vec<u8>> {
    use image::imageops::FilterType;
    if picture.width().max(picture.height()) > LONGEST_IMAGE_SIDE {
        picture = picture.resize(LONGEST_IMAGE_SIDE, LONGEST_IMAGE_SIDE, FilterType::Triangle);
    }
    let mut png = Vec::new();
    picture
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .ok()?;
    Some(png)
}

/// Normalize encoded image bytes (PNG/JPEG/WebP/BMP) into a PNG `Image`.
pub fn image_bytes_to_png(bytes: Vec<u8>) -> Option<Image> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        let candidate = Image { format: ImageFormat::Png, bytes };
        if candidate
            .dimensions()
            .is_some_and(|(w, h)| w > 0 && h > 0 && w.max(h) <= LONGEST_IMAGE_SIDE)
        {
            return Some(candidate);
        }
        let decoded = image::load_from_memory(&candidate.bytes).ok()?;
        let png = encode_picture_png(decoded)?;
        return Some(Image { format: ImageFormat::Png, bytes: png });
    }
    let decoded = image::load_from_memory(&bytes).ok()?;
    let png = encode_picture_png(decoded)?;
    Some(Image { format: ImageFormat::Png, bytes: png })
}

fn dib_to_png(dib: &[u8]) -> Option<Vec<u8>> {
    use image::DynamicImage;
    use image::codecs::bmp::BmpDecoder;

    let decoded = dib_to_bmp(dib)
        .and_then(|bmp| {
            let decoder = BmpDecoder::new(std::io::Cursor::new(bmp)).ok()?;
            DynamicImage::from_decoder(decoder).ok()
        })
        .or_else(|| {
            let decoder = BmpDecoder::new_without_file_header(std::io::Cursor::new(dib)).ok()?;
            DynamicImage::from_decoder(decoder).ok()
        })?;
    let mut pixels = decoded.into_rgba8();
    // Screenshots often carry an alpha channel that is zero everywhere.
    if pixels.pixels().all(|pixel| pixel[3] == 0) {
        pixels.pixels_mut().for_each(|pixel| pixel[3] = 255);
    }
    encode_picture_png(DynamicImage::ImageRgba8(pixels))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageFormat {
    Png,
    /// A device-independent bitmap as stored on the clipboard: header and
    /// pixels, without the file header a `.bmp` starts with.
    Dib,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    Selection,
    /// Nothing was selected; this was copied a moment ago.
    Clipboard,
}

#[derive(Default)]
pub struct Captured {
    pub content: Option<(Content, Origin)>,
}

impl Captured {
    /// For the log: kind and size, never the content itself.
    pub fn describe(&self) -> String {
        let Some((content, origin)) = &self.content else { return "nothing".into() };
        let what = match content {
            Content::Text(text) => format!("text, {} chars", text.chars().count()),
            Content::Image(image) => format!("image, {} KB", image.bytes.len() / 1024),
            Content::Files(files) => format!("{} files", files.len()),
        };
        match origin {
            Origin::Selection => what,
            Origin::Clipboard => format!("{what}, from the clipboard"),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct CaptureSettings {
    pub wait: Duration,
    /// Zero turns the stand-in off.
    pub recent: Duration,
    pub ctrl_c_fallback: bool,
    pub never_ctrl_c: Vec<String>,
}

impl From<&config::CaptureSettings> for CaptureSettings {
    fn from(settings: &config::CaptureSettings) -> Self {
        Self {
            wait: Duration::from_millis(settings.clipboard_wait_ms),
            recent: Duration::from_secs(settings.clipboard_recent_secs),
            ctrl_c_fallback: settings.ctrl_c_fallback,
            never_ctrl_c: settings.never_ctrl_c.clone(),
        }
    }
}

enum Msg {
    Press { press: u64, target: WindowInfo, pos: Pos },
    Cancel { press: u64 },
    Resolve { press: u64, target: Option<WindowInfo>, pos: Option<Pos> },
    Settings(CaptureSettings),
    Quit,
}

#[derive(Clone)]
pub struct CaptureHandle {
    tx: Sender<Msg>,
    thread_id: u32,
}

impl CaptureHandle {
    /// The right button went down over `target` at `pos`. If the press lasts,
    /// its selection is read before the panel is asked for.
    pub fn press(&self, press: u64, target: WindowInfo, pos: Pos) {
        self.send(Msg::Press { press, target, pos });
    }

    /// The press turned out to be a click or a drag.
    pub fn cancel(&self, press: u64) {
        self.send(Msg::Cancel { press });
    }

    /// The panel was asked for. Answers with `UiMsg::Captured`.
    pub fn resolve(&self, press: u64, target: Option<WindowInfo>, pos: Option<Pos>) {
        self.send(Msg::Resolve { press, target, pos });
    }

    pub fn apply(&self, settings: CaptureSettings) {
        self.send(Msg::Settings(settings));
    }

    pub fn quit(&self) {
        self.send(Msg::Quit);
    }

    fn send(&self, message: Msg) {
        if self.tx.send(message).is_ok() {
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_WAKE, WPARAM(0), LPARAM(0));
            }
        }
    }
}

pub fn spawn(settings: CaptureSettings, ui: UiSender) -> CaptureHandle {
    let (tx, rx) = mpsc::channel();
    let (ready_tx, ready_rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("myuri-capture".into())
        .spawn(move || unsafe {
            let mut msg = MSG::default();
            let _ = PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_NOREMOVE);
            let _ = ready_tx.send(GetCurrentThreadId());
            // UI Automation and the shell objects want a single-threaded
            // apartment, which this thread serves by pumping messages.
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let window = win::message_window(w!("MyuriCapture"), window_proc);
            OWN_SEQUENCE.store(clipboard::sequence(), Ordering::Relaxed);
            if AddClipboardFormatListener(window).is_err() {
                info!("capture: cannot watch the clipboard; recent copies will not be offered");
            }
            Worker { settings, ui, window, uia: None, waiting: None, ahead: None, late: None }.run(rx);
        })
        .expect("spawn capture thread");
    CaptureHandle { tx, thread_id: ready_rx.recv().expect("capture thread start") }
}

/// When another program last changed the clipboard, on the `now_ms` clock.
static CHANGED_AT: AtomicU64 = AtomicU64::new(u64::MAX);
/// The clipboard sequence number right after this program last wrote to it.
static OWN_SEQUENCE: AtomicU32 = AtomicU32::new(0);
/// Set while this program is copying and restoring.
static BUSY: AtomicBool = AtomicBool::new(false);

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_CLIPBOARDUPDATE {
        if !BUSY.load(Ordering::Relaxed) && clipboard::sequence() != OWN_SEQUENCE.load(Ordering::Relaxed) {
            CHANGED_AT.store(win::now_ms(), Ordering::Relaxed);
        }
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

fn pump() {
    unsafe {
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE).as_bool() {
            if msg.message != WM_WAKE {
                DispatchMessageW(&msg);
            }
        }
    }
}

/// The clipboard is as this program left it. Note where it stands, and heed
/// the changes other programs make from here on.
fn release_clipboard() {
    OWN_SEQUENCE.store(clipboard::sequence(), Ordering::Relaxed);
    // Drain any WM_CLIPBOARDUPDATE posted by our own restore while BUSY is still set.
    pump();
    OWN_SEQUENCE.store(clipboard::sequence(), Ordering::Relaxed);
    BUSY.store(false, Ordering::Relaxed);
}

fn wait(timeout_ms: u32) {
    unsafe {
        MsgWaitForMultipleObjectsEx(None, timeout_ms, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
    }
    pump();
}

struct Worker {
    settings: CaptureSettings,
    ui: UiSender,
    /// Owns the clipboard while restoring and hears about its changes.
    window: HWND,
    uia: Option<Uia>,
    /// A press under way: its id, target window, pointer position, and read-ahead due time.
    waiting: Option<(u64, WindowInfo, Pos, u64)>,
    /// The selection read ahead for a press.
    ahead: Option<(u64, Selection)>,
    /// A copy shortcut whose answer may still arrive.
    late: Option<Late>,
}

/// A copy shortcut that had not been answered when its wait ran out.
struct Late {
    snapshot: clipboard::Snapshot,
    /// The clipboard sequence number when the shortcut was sent.
    before: u32,
    /// Until when an answer is still watched for, on the `now_ms` clock.
    until: u64,
}

impl Worker {
    fn run(mut self, rx: Receiver<Msg>) {
        loop {
            let due = [
                self.waiting.as_ref().map(|(_, _, _, due)| *due),
                self.late.as_ref().map(|late| late.until),
            ];
            let timeout = match due.into_iter().flatten().min() {
                Some(due) => due.saturating_sub(win::now_ms()) as u32,
                None => INFINITE,
            };
            wait(timeout);
            self.settle_late(false);
            while let Ok(message) = rx.try_recv() {
                match message {
                    Msg::Press { press, target, pos } => {
                        self.ahead = None;
                        self.waiting = Some((press, target, pos, win::now_ms() + READ_AHEAD_MS));
                    }
                    Msg::Cancel { press } => {
                        self.waiting.take_if(|(waiting, ..)| *waiting == press);
                        self.ahead.take_if(|(ahead, _)| *ahead == press);
                    }
                    Msg::Resolve { press, target, pos } => self.resolve(press, target, pos),
                    Msg::Settings(settings) => self.settings = settings,
                    Msg::Quit => {
                        self.settle_late(true);
                        return;
                    }
                }
            }
            if let Some((press, target, pos, _)) =
                self.waiting.take_if(|(_, _, _, due)| win::now_ms() >= *due)
            {
                let chain = focus_chain(&target);
                if !is_web_context(&target, Some(pos), &chain) {
                    self.ahead = Some((press, self.selection(Some(pos))));
                }
            }
        }
    }

    fn resolve(&mut self, press: u64, target: Option<WindowInfo>, pos: Option<Pos>) {
        let started = Instant::now();
        self.waiting = None;
        // What a late answer left on the clipboard is not a copy the user made.
        self.settle_late(false);
        let ahead = self.ahead.take().filter(|(read, _)| *read == press).map(|(_, s)| s);
        let (found, how) = match &target {
            Some(target) => self.read_selection(target, pos, ahead),
            None => (None, "no window"),
        };
        let content = match found {
            Some(found) => Some(found),
            None => self.fallback_clipboard().map(|content| (content, Origin::Clipboard)),
        };
        let capture = Captured { content };
        debug!(
            "capture: press {press} via {how}: {} in {} ms",
            capture.describe(),
            started.elapsed().as_millis()
        );
        self.ui.send(UiMsg::Captured { press, capture });
    }

    fn read_selection(
        &mut self,
        target: &WindowInfo,
        pos: Option<Pos>,
        ahead: Option<Selection>,
    ) -> (Option<(Content, Origin)>, &'static str) {
        let chain = focus_chain(target);
        let web = is_web_context(target, pos, &chain);
        let selection = match ahead {
            Some(selection) => selection,
            None if web => Selection::Unsupported,
            None => self.selection(pos),
        };
        let selected = |content: Content| Some((content, Origin::Selection));
        match selection {
            Selection::Text(text) => return (selected(Content::Text(text)), "ui automation"),
            // The program says nothing is selected. Believe it: sending a copy
            // shortcut now could only do harm.
            Selection::Empty => return (None, "ui automation"),
            Selection::Unsupported => {}
        }
        if shell::is_file_view(target) {
            let files = shell::selected_files(target);
            if files.len() == 1
                && let Some(image) = clipboard::load_image_file(&files[0])
            {
                return (selected(Content::Image(image)), "shell image");
            }
            return ((!files.is_empty()).then(|| Content::Files(files)).and_then(selected), "shell");
        }
        if let Some(picture) = self.fresh_clipboard_image() {
            return (Some((picture, Origin::Clipboard)), "fresh clipboard image");
        }
        match chord_for(&target.exe, &chain, &self.settings) {
            Some(chord) => (self.copy(chord).and_then(selected), "copy shortcut"),
            None => (None, "nothing safe to send"),
        }
    }

    /// A picture another program put on the clipboard moments ago, when a
    /// picture is what the clipboard mainly holds.
    fn fresh_clipboard_image(&self) -> Option<Content> {
        if self.settings.recent.is_zero() {
            return None;
        }
        let changed = CHANGED_AT.load(Ordering::Relaxed);
        if !changed_within(changed, win::now_ms(), FRESH_IMAGE_MS) {
            return None;
        }
        clipboard::read_clipboard_image_if_primary(self.window)
    }

    fn selection(&mut self, pos: Option<Pos>) -> Selection {
        if self.uia.is_none() {
            self.uia = Uia::new();
        }
        self.uia.as_ref().map_or(Selection::Unsupported, |uia| uia.selection(pos))
    }

    fn wait_sequence_change(&self, before: u32, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while clipboard::sequence() == before {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            wait(left.as_millis().max(1) as u32);
        }
        true
    }

    /// Send a copy shortcut, read what it produced and restore the clipboard.
    fn copy(&mut self, chord: Chord) -> Option<Content> {
        // An earlier shortcut may have been answered in the meantime.
        self.settle_late(true);
        if !keys::modifiers_released(Duration::from_millis(300)) {
            debug!("capture: a modifier key is still held; not sending a copy shortcut");
            return None;
        }
        let snapshot = match clipboard::snapshot(self.window) {
            Ok(snapshot) => snapshot,
            Err(reason) => {
                info!("capture: the clipboard cannot be set aside ({reason}); no copy shortcut sent");
                return None;
            }
        };
        BUSY.store(true, Ordering::Relaxed);
        let before = clipboard::sequence();
        let changed = match chord {
            Chord::CtrlInsertThenC => {
                // Stage 1: try Ctrl+Insert first; only send Ctrl+C if the
                // clipboard sequence did not move.
                let stage1 = (self.settings.wait / 2)
                    .min(Duration::from_millis(90))
                    .max(Duration::from_millis(25));
                keys::send(Chord::CtrlInsert);
                if self.wait_sequence_change(before, stage1) {
                    true
                } else {
                    let stage2 = self
                        .settings
                        .wait
                        .saturating_sub(stage1)
                        .max(Duration::from_millis(60));
                    keys::send(Chord::CtrlC);
                    self.wait_sequence_change(before, stage2)
                }
            }
            other => {
                keys::send(other);
                self.wait_sequence_change(before, self.settings.wait)
            }
        };
        if !changed {
            // The program may still answer once the wait is over. Watch a
            // little longer, so that a late copy is undone as well.
            self.late = Some(Late { snapshot, before, until: win::now_ms() + LATE_COPY_MS });
            return None;
        }
        // A program may empty the clipboard first and fill it a moment
        // later.
        let settle = Instant::now() + Duration::from_millis(60);
        while unsafe { CountClipboardFormats() } == 0 && Instant::now() < settle {
            wait(5);
        }
        let raw = clipboard::read_raw(self.window, true);
        if !clipboard::restore(self.window, &snapshot) {
            info!("capture: could not put the clipboard back");
        }
        release_clipboard();
        raw.map(clipboard::RawCapture::into_content)
    }

    /// Deal with a copy shortcut that was not answered in time. If the
    /// program has answered since, what it copied makes way for what was on
    /// the clipboard before. `end` stops the watch even if nothing arrived.
    fn settle_late(&mut self, end: bool) {
        let Some(late) = self.late.take_if(|late| {
            end || clipboard::sequence() != late.before || win::now_ms() >= late.until
        }) else {
            return;
        };
        if clipboard::sequence() != late.before {
            if clipboard::restore(self.window, &late.snapshot) {
                debug!("capture: a copy that arrived after the wait was undone");
            } else {
                info!("capture: could not put the clipboard back");
            }
        }
        release_clipboard();
    }

    /// Fallback to the clipboard when nothing is selected: recent copies of any
    /// kind within `clipboard_recent_secs`, plus an active clipboard image even
    /// past that short window or copied before Myuri started.
    fn fallback_clipboard(&self) -> Option<Content> {
        if self.settings.recent.is_zero() {
            return None;
        }
        let changed = CHANGED_AT.load(Ordering::Relaxed);
        let now = win::now_ms();
        if accept_clipboard_fallback(ContentKind::Text, changed, now, self.settings.recent) {
            return clipboard::read(self.window, false);
        }
        clipboard::read_clipboard_image_if_primary(self.window)
    }
}

/// Whether clipboard content of `kind` is eligible as a fallback when nothing
/// is selected. Text/files stay within `recent`; an active clipboard image is
/// always eligible unless clipboard fallback is disabled (`recent == 0`).
fn accept_clipboard_fallback(
    kind: ContentKind,
    changed_at: u64,
    now_ms: u64,
    recent: Duration,
) -> bool {
    if recent.is_zero() {
        return false;
    }
    if kind == ContentKind::Image {
        return true;
    }
    now_ms
        .checked_sub(changed_at)
        .is_some_and(|elapsed| Duration::from_millis(elapsed) <= recent)
}

/// Whether the clipboard changed at most `window_ms` before `now_ms`. A
/// clipboard that has not changed since startup counts as old.
fn changed_within(changed_at: u64, now_ms: u64, window_ms: u64) -> bool {
    now_ms.checked_sub(changed_at).is_some_and(|elapsed| elapsed <= window_ms)
}

/// Window classes from the focused control up to its top-level window.
fn focus_chain(target: &WindowInfo) -> Vec<String> {
    unsafe {
        let thread = GetWindowThreadProcessId(target.handle(), None);
        let mut gui =
            GUITHREADINFO { cbSize: size_of::<GUITHREADINFO>() as u32, ..Default::default() };
        let focus = match GetGUIThreadInfo(thread, &mut gui) {
            Ok(()) if !gui.hwndFocus.0.is_null() => gui.hwndFocus,
            _ => target.handle(),
        };
        let mut chain = Vec::new();
        let mut hwnd = focus;
        while !hwnd.0.is_null() && chain.len() < 16 {
            chain.push(win::class_name(hwnd));
            if hwnd == target.handle() {
                return chain;
            }
            hwnd = GetAncestor(hwnd, GA_PARENT);
        }
        chain.push(target.class.clone());
        chain
    }
}

/// Window classes (and executable name, when out-of-process like WebView2) from
/// the control directly under `pos` up to its top-level window.
fn point_chain(target: &WindowInfo, pos: Pos) -> (Vec<String>, String) {
    unsafe {
        let under = WindowFromPoint(POINT { x: pos.x, y: pos.y });
        if under.0.is_null() {
            return (Vec::new(), String::new());
        }
        let target_pid = win::window_pid(target.handle());
        let under_pid = win::window_pid(under);
        let exe = if under_pid != 0 && under_pid != target_pid {
            win::inspect_process(under_pid).exe
        } else {
            target.exe.clone()
        };
        let mut chain = Vec::new();
        let mut hwnd = under;
        while !hwnd.0.is_null() && chain.len() < 16 {
            chain.push(win::class_name(hwnd));
            if hwnd == target.handle() {
                break;
            }
            hwnd = GetAncestor(hwnd, GA_PARENT);
        }
        (chain, exe)
    }
}

/// Chromium (Chrome, Edge, Electron, WebView2, CEF) and Firefox. They turn on
/// their accessibility engine for good once a UI Automation client asks them
/// anything, so UIA is never called on them.
fn is_web(exe: &str, chain: &[String]) -> bool {
    exe == "msedgewebview2.exe"
        || chain.iter().any(|class| class.starts_with("Chrome_") || class.starts_with("Mozilla"))
}

fn is_web_context(target: &WindowInfo, pos: Option<Pos>, focus: &[String]) -> bool {
    if is_web(&target.exe, focus) {
        return true;
    }
    pos.is_some_and(|p| {
        let (chain, exe) = point_chain(target, p);
        is_web(&exe, &chain)
    })
}

const TERMINAL_CLASSES: &[&str] = &[
    "ConsoleWindowClass",
    "CASCADIA_HOSTING_WINDOW_CLASS",
    "mintty",
    "PuTTY",
    "KiTTY",
    "VirtualConsoleClass",
    // Java windows: JetBrains IDEs and their built-in terminals.
    "SunAwtFrame",
];

const TERMINAL_EXES: &[&str] = &[
    "windowsterminal.exe",
    "openconsole.exe",
    "conhost.exe",
    "cmd.exe",
    "powershell.exe",
    "pwsh.exe",
    "mintty.exe",
    "conemu.exe",
    "conemu64.exe",
    "xshell.exe",
    "securecrt.exe",
    "mobaxterm.exe",
    "windterm.exe",
    "finalshell.exe",
    "electerm.exe",
    "termius.exe",
    "terminus.exe",
    "devenv.exe",
    "zed.exe",
];

/// Editors and IDEs (including Electron-based ones) with an integrated terminal
/// pane where Ctrl+C could interrupt a running command.
const IDE_EXES: &[&str] = &[
    "code.exe",
    "code - insiders.exe",
    "cursor.exe",
    "windsurf.exe",
    "antigravity.exe",
    "vscodium.exe",
    "trae.exe",
    "kiro.exe",
    "fleet.exe",
    "positron.exe",
    "idea64.exe",
    "pycharm64.exe",
    "clion64.exe",
    "rustrover64.exe",
    "webstorm64.exe",
    "goland64.exe",
    "rider64.exe",
    "datagrip64.exe",
    "phpstorm64.exe",
    "rubymine64.exe",
    "studio64.exe",
];

/// Terminals that copy with Ctrl+Shift+C and pass Ctrl+Insert to the shell.
const CTRL_SHIFT_C_EXES: &[&str] = &[
    "alacritty.exe",
    "wezterm-gui.exe",
    "rio.exe",
    "ghostty.exe",
    "warp.exe",
    "tabby.exe",
    "hyper.exe",
    "waveterm.exe",
];

/// Terminals that copy as soon as text is selected. Any keystroke would go to
/// the remote shell, and the copy is already on the clipboard.
const NO_KEY_EXES: &[&str] = &["putty.exe", "kitty.exe"];

/// Which copy shortcut is safe to send to this program, if any.
fn chord_for(exe: &str, chain: &[String], settings: &CaptureSettings) -> Option<Chord> {
    if NO_KEY_EXES.contains(&exe) {
        return None;
    }
    if CTRL_SHIFT_C_EXES.contains(&exe) {
        return Some(Chord::CtrlShiftC);
    }
    let ctrl_c_is_safe = settings.ctrl_c_fallback
        && !TERMINAL_EXES.contains(&exe)
        && !IDE_EXES.contains(&exe)
        && !chain.iter().any(|class| TERMINAL_CLASSES.contains(&class.as_str()))
        && !settings.never_ctrl_c.iter().any(|name| name == exe);
    Some(if ctrl_c_is_safe { Chord::CtrlInsertThenC } else { Chord::CtrlInsert })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> CaptureSettings {
        CaptureSettings::from(&config::CaptureSettings::default())
    }

    fn chord(exe: &str, classes: &[&str]) -> Option<Chord> {
        let chain: Vec<String> = classes.iter().map(|c| c.to_string()).collect();
        chord_for(exe, &chain, &settings())
    }

    #[test]
    fn ctrl_c_never_reaches_a_terminal() {
        assert_eq!(chord("windowsterminal.exe", &["CASCADIA_HOSTING_WINDOW_CLASS"]), Some(Chord::CtrlInsert));
        assert_eq!(chord("unknown.exe", &["ConsoleWindowClass"]), Some(Chord::CtrlInsert));
        assert_eq!(chord("mintty.exe", &["mintty"]), Some(Chord::CtrlInsert));
        assert_eq!(chord("idea64.exe", &["SunAwtFrame"]), Some(Chord::CtrlInsert));
        assert_eq!(chord("alacritty.exe", &["Window Class"]), Some(Chord::CtrlShiftC));
        assert_eq!(chord("putty.exe", &["PuTTY"]), None);
    }

    #[test]
    fn electron_ides_get_ctrl_insert_only_while_browsers_and_web_apps_get_two_stage() {
        // Editors built on Electron have a terminal pane and must never get Ctrl+C.
        assert_eq!(chord("code.exe", &["Chrome_WidgetWin_1"]), Some(Chord::CtrlInsert));
        assert_eq!(chord("cursor.exe", &["Chrome_WidgetWin_1"]), Some(Chord::CtrlInsert));
        assert_eq!(chord("antigravity.exe", &["Chrome_WidgetWin_1"]), Some(Chord::CtrlInsert));
        assert_eq!(chord("windsurf.exe", &["Chrome_WidgetWin_1"]), Some(Chord::CtrlInsert));
        // Browsers and non-IDE web/Electron apps try Ctrl+Insert first, then Ctrl+C.
        assert_eq!(chord("chrome.exe", &["Chrome_WidgetWin_1"]), Some(Chord::CtrlInsertThenC));
        assert_eq!(chord("msedge.exe", &["Chrome_WidgetWin_1"]), Some(Chord::CtrlInsertThenC));
        assert_eq!(chord("firefox.exe", &["MozillaWindowClass"]), Some(Chord::CtrlInsertThenC));
        assert_eq!(
            chord("app.exe", &["Chrome_RenderWidgetHostHWND", "Chrome_WidgetWin_0", "AppFrame"]),
            Some(Chord::CtrlInsertThenC)
        );
    }

    #[test]
    fn web_detection_covers_chromium_firefox_and_out_of_process_webview2() {
        assert!(is_web("chrome.exe", &["Chrome_WidgetWin_1".into()]));
        assert!(is_web("firefox.exe", &["MozillaWindowClass".into()]));
        assert!(is_web("msedgewebview2.exe", &["HostClass".into()]));
        assert!(!is_web("notepad.exe", &["Notepad".into()]));
    }

    #[test]
    fn clipboard_fallback_keeps_images_active_while_expiring_stale_text() {
        let recent = Duration::from_secs(30);
        // Active clipboard image works even past 30s or copied before startup (u64::MAX).
        assert!(accept_clipboard_fallback(ContentKind::Image, u64::MAX, 5_000, recent));
        assert!(accept_clipboard_fallback(ContentKind::Image, 1_000, 120_000, recent));
        // Text/files stay gated by the recency window.
        assert!(!accept_clipboard_fallback(ContentKind::Text, u64::MAX, 5_000, recent));
        assert!(accept_clipboard_fallback(ContentKind::Text, 10_000, 35_000, recent));
        assert!(!accept_clipboard_fallback(ContentKind::Text, 10_000, 45_000, recent));
        assert!(!accept_clipboard_fallback(ContentKind::Files, 10_000, 45_000, recent));
        // Setting clipboard_recent_secs = 0 disables clipboard fallback completely.
        assert!(!accept_clipboard_fallback(ContentKind::Image, 10_000, 12_000, Duration::ZERO));
        assert!(!accept_clipboard_fallback(ContentKind::Text, 10_000, 12_000, Duration::ZERO));
    }

    #[test]
    fn only_a_picture_copied_moments_ago_skips_the_copy_shortcut() {
        assert!(changed_within(10_000, 10_000, FRESH_IMAGE_MS));
        assert!(changed_within(10_000, 15_000, FRESH_IMAGE_MS));
        assert!(!changed_within(10_000, 15_001, FRESH_IMAGE_MS));
        // Never changed since startup, or stamped after the reading.
        assert!(!changed_within(u64::MAX, 15_000, FRESH_IMAGE_MS));
        assert!(!changed_within(20_000, 15_000, FRESH_IMAGE_MS));
    }

    #[test]
    fn dibv5_with_bitfields_becomes_png_without_pixel_shift() {
        // 2 x 1 pixels, 32-bit BITMAPV5HEADER (124 bytes) with BI_BITFIELDS (3),
        // bitmasks inline inside the 124-byte header and pixels right at offset 124.
        let mut dibv5 = vec![0u8; 124];
        dibv5[0..4].copy_from_slice(&124u32.to_le_bytes());
        dibv5[4..8].copy_from_slice(&2i32.to_le_bytes());
        dibv5[8..12].copy_from_slice(&1i32.to_le_bytes());
        dibv5[12..14].copy_from_slice(&1u16.to_le_bytes());
        dibv5[14..16].copy_from_slice(&32u16.to_le_bytes());
        dibv5[16..20].copy_from_slice(&3u32.to_le_bytes()); // BI_BITFIELDS
        dibv5[40..44].copy_from_slice(&0x00FF_0000u32.to_le_bytes()); // R
        dibv5[44..48].copy_from_slice(&0x0000_FF00u32.to_le_bytes()); // G
        dibv5[48..52].copy_from_slice(&0x0000_00FFu32.to_le_bytes()); // B
        dibv5[52..56].copy_from_slice(&0xFF00_0000u32.to_le_bytes()); // A
        // BGRA pixels: red (opaque) and green (opaque)
        dibv5.extend([0, 0, 255, 255, 0, 255, 0, 255]);
        let png = Image { format: ImageFormat::Dib, bytes: dibv5 }.into_png();
        assert_eq!(png.format, ImageFormat::Png);
        assert_eq!(png.dimensions(), Some((2, 1)));
        let decoded = image::load_from_memory(&png.bytes).unwrap().into_rgba8();
        assert_eq!(decoded.get_pixel(0, 0).0, [255, 0, 0, 255]);
        assert_eq!(decoded.get_pixel(1, 0).0, [0, 255, 0, 255]);
    }

    #[test]
    fn ordinary_programs_get_both_shortcuts() {
        assert_eq!(chord("wechat.exe", &["WeChatMainWndForPC"]), Some(Chord::CtrlInsertThenC));

        let mut cautious = settings();
        cautious.never_ctrl_c = vec!["wechat.exe".into()];
        let chain = vec!["WeChatMainWndForPC".to_string()];
        assert_eq!(chord_for("wechat.exe", &chain, &cautious), Some(Chord::CtrlInsert));

        let mut off = settings();
        off.ctrl_c_fallback = false;
        assert_eq!(chord_for("wechat.exe", &chain, &off), Some(Chord::CtrlInsert));
    }

    #[test]
    fn clipboard_bitmaps_become_png() {
        // 2 x 1 pixels, 32 bits, alpha left at zero as screenshots do.
        let mut dib = 40u32.to_le_bytes().to_vec();
        dib.extend(2i32.to_le_bytes());
        dib.extend(1i32.to_le_bytes());
        dib.extend(1u16.to_le_bytes());
        dib.extend(32u16.to_le_bytes());
        dib.extend([0u8; 24]);
        dib.extend([255, 0, 0, 0, 0, 255, 0, 0]);
        let png = Image { format: ImageFormat::Dib, bytes: dib }.into_png();
        assert_eq!(png.format, ImageFormat::Png);
        assert_eq!(png.dimensions(), Some((2, 1)));
        let decoded = image::load_from_memory(&png.bytes).unwrap().into_rgba8();
        assert_eq!(decoded.get_pixel(0, 0).0, [0, 0, 255, 255]);

        let broken = Image { format: ImageFormat::Dib, bytes: vec![1, 2, 3] }.into_png();
        assert_eq!(broken.format, ImageFormat::Dib);
    }

    #[test]
    fn image_sizes_are_read_from_the_header() {
        let mut png = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13];
        png.extend(b"IHDR");
        png.extend(1920u32.to_be_bytes());
        png.extend(1080u32.to_be_bytes());
        assert_eq!(Image { format: ImageFormat::Png, bytes: png }.dimensions(), Some((1920, 1080)));

        let mut dib = 40u32.to_le_bytes().to_vec();
        dib.extend(640i32.to_le_bytes());
        dib.extend((-480i32).to_le_bytes());
        assert_eq!(Image { format: ImageFormat::Dib, bytes: dib }.dimensions(), Some((640, 480)));

        assert_eq!(Image { format: ImageFormat::Png, bytes: vec![0; 8] }.dimensions(), None);
        assert_eq!(Image { format: ImageFormat::Dib, bytes: vec![] }.dimensions(), None);
    }

    #[test]
    fn the_log_line_has_sizes_but_no_content() {
        let capture = Captured {
            content: Some((Content::Text("secret words".into()), Origin::Clipboard)),
        };
        assert_eq!(capture.describe(), "text, 12 chars, from the clipboard");
        assert_eq!(Captured::default().describe(), "nothing");
    }
}
