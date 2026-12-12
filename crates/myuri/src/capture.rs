//! Selection capture starts after an explicit invocation. Clipboard and
//! blank actions never pass through the selection path.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
use windows::Win32::System::Threading::{GetCurrentThreadId, INFINITE};
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, DispatchMessageW, GA_PARENT, GUITHREADINFO, GetAncestor, GetGUIThreadInfo,
    GetWindowThreadProcessId, MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_NOREMOVE,
    GetForegroundWindow, PM_REMOVE, PeekMessageW, PostThreadMessageW, QS_ALLINPUT, WM_APP,
    WindowFromPoint,
};
use windows::core::w;

use myuri_core::config::{self, ContentKind};
use myuri_core::gesture::Pos;
use myuri_core::hotkey::AppRules;

use crate::applog::{debug, info};
use crate::clipboard;
use crate::events::{Temporary, UiMsg, UiSender};
use crate::keys::{self, Chord, last_input};
use crate::shell;
use crate::uia::{Selection, Uia};
use crate::win::{self, WindowInfo};

const WM_WAKE: u32 = WM_APP + 1;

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
const MAX_PIXELS: u64 = 40_000_000;
impl Image {
    pub fn usable(&self) -> bool {
        self.dimensions().is_some_and(usable_dimensions)
    }
}

fn usable_dimensions((w, h): (u32, u32)) -> bool {
    w > 0 && h > 0 && u64::from(w) * u64::from(h) <= MAX_PIXELS
}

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
    let dimensions = image::ImageReader::new(std::io::Cursor::new(&bytes))
        .with_guessed_format().ok()?.into_dimensions().ok()?;
    if !usable_dimensions(dimensions) { return None; }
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
    /// The caller explicitly requested a clipboard snapshot.
    Clipboard,
}

#[derive(Default)]
pub struct Captured {
    pub content: Option<(Content, Origin)>,
    pub issue: Option<&'static str>,
    /// Never serialized. Used to reject a late result before presenting or invoking an action.
    pub source: Option<WindowInfo>,
    /// UTF-8 byte ranges within the captured text. Separators are not source data.
    pub ranges: Vec<std::ops::Range<usize>>,
}

impl Captured {
    pub fn new(content: Content, origin: Origin) -> Self {
        let mut ranges = Vec::new();
        if let Content::Text(text) = &content {
            ranges.push(0..text.len());
        }
        Self { content: Some((content, origin)), issue: None, ranges, source: None }
    }

    pub fn failed(reason: &'static str) -> Self {
        Self { issue: Some(reason), ..Default::default() }
    }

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
    pub ctrl_c_fallback: bool,
    pub never_ctrl_c: Vec<String>,
    pub exclude: Vec<String>,
}

impl From<&config::Settings> for CaptureSettings {
    fn from(profile: &config::Settings) -> Self {
        let settings = &profile.capture;
        Self {
            exclude: profile.gesture.exclude.clone(),
            wait: Duration::from_millis(settings.clipboard_wait_ms),
            ctrl_c_fallback: settings.ctrl_c_fallback,
            never_ctrl_c: settings.never_ctrl_c.clone(),
        }
    }
}

/// Foreground process metadata is prepared independently of physical presses.
/// No selection, clipboard data or UI Automation is touched on that path.
enum Msg {
    Prepare { hwnd: isize, pid: u32, observed: Temporary },
    RefreshRules,
    Resolve { id: u64, target: WindowInfo, pos: Option<Pos> },
    Clipboard { id: u64, version: u32 },
    Settings(CaptureSettings),
    Quit,
}

#[derive(Default)]
struct Shared {
    active: AtomicU64,
    allowed: AtomicBool,
    rules_ready: AtomicBool,
    session: AtomicU64,
    foreground: std::sync::RwLock<Option<WindowInfo>>,
    // Only a real pointer move after presentation arms slide-to-release.
    aiming: AtomicU64,
    moved: AtomicU64,
}

#[derive(Clone)]
pub struct CaptureHandle {
    tx: Sender<Msg>,
    thread_id: u32,
    shared: Arc<Shared>,
}

impl CaptureHandle {
    pub fn prepare(&self, hwnd: HWND) {
        let pid = win::window_pid(hwnd);
        if pid != 0 && pid != std::process::id() {
            self.send(Msg::Prepare { hwnd: hwnd.0 as isize, pid, observed: Temporary::new() });
        }
    }

    pub fn permits_recall(&self, hwnd: HWND, exclude: &[String]) -> bool {
        if !self.allowed() { return false; }
        let pid = win::window_pid(hwnd);
        pid == std::process::id() || self.shared.foreground.try_read().is_ok_and(|info| {
            info.as_ref().is_some_and(|info| info.handle() == hwnd && info.pid == pid
                && !info.rule.deny_read && !exclude.contains(&info.exe))
        })
    }

    pub fn target(&self, hwnd: HWND) -> Option<WindowInfo> {
        let mut target = self.shared.foreground.try_read().ok()?.clone()?;
        if target.handle() != hwnd || target.pid != win::window_pid(hwnd) {
            return None;
        }
        target.focus = win::focused(hwnd)?;
        Some(target)
    }

    pub fn refresh_rules(&self) {
        self.send(Msg::RefreshRules);
    }

    pub fn allow(&self, allowed: bool) {
        self.shared.allowed.store(allowed, Ordering::Release);
    }

    pub fn allowed(&self) -> bool {
        self.shared.allowed.load(Ordering::Acquire) && self.shared.rules_ready.load(Ordering::Acquire)
    }

    pub fn session(&self) -> u64 {
        self.shared.session.load(Ordering::Acquire)
    }

    pub fn finish_session(&self) {
        self.shared.session.fetch_add(1, Ordering::AcqRel);
    }

    pub fn begin(&self) -> u64 {
        let id = Temporary::new().0;
        self.disarm();
        self.shared.active.store(id, Ordering::Release);
        id
    }

    pub fn active(&self) -> u64 {
        self.shared.active.load(Ordering::Acquire)
    }

    pub fn end(&self, id: u64) -> bool {
        self.shared.active.compare_exchange(id, 0, Ordering::AcqRel, Ordering::Acquire).is_ok()
    }

    pub fn disarm(&self) {
        self.shared.aiming.store(0, Ordering::Release);
        self.shared.moved.store(0, Ordering::Release);
    }

    pub fn arm(&self, id: u64) {
        self.shared.aiming.store(id, Ordering::Release);
    }

    pub fn moved(&self) {
        let id = self.shared.aiming.load(Ordering::Acquire);
        if id != 0 {
            self.shared.moved.store(id, Ordering::Release);
        }
    }

    pub fn ready(&self, id: u64) -> bool {
        self.shared.aiming.load(Ordering::Acquire) == id
            && self.shared.moved.load(Ordering::Acquire) == id
    }

    pub fn resolve(&self, id: u64, target: WindowInfo, pos: Option<Pos>) {
        self.send(Msg::Resolve { id, target, pos });
    }

    pub fn clipboard(&self, id: u64) {
        if self.active() == id {
            self.send(Msg::Clipboard { id, version: clipboard::sequence() });
        }
    }

    pub fn apply(&self, settings: CaptureSettings) {
        self.send(Msg::Settings(settings));
    }

    pub fn quit(&self) {
        self.shared.active.store(0, Ordering::Release);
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
    let shared = Arc::new(Shared::default());
    let worker_state = shared.clone();
    std::thread::Builder::new()
        .name("myuri-capture".into())
        .spawn(move || unsafe {
            let mut msg = MSG::default();
            let _ = PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_NOREMOVE);
            let _ = ready_tx.send(GetCurrentThreadId());
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let window = win::message_window(w!("MyuriCapture"), window_proc);
            Worker { settings, ui, window, uia: None, shared: worker_state, rules: None }.run(rx);
        })
        .expect("spawn capture thread");
    CaptureHandle { tx, thread_id: ready_rx.recv().expect("capture thread start"), shared }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM,
) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

fn wait(timeout_ms: u32) {
    unsafe {
        MsgWaitForMultipleObjectsEx(None, timeout_ms, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE).as_bool() {
            if msg.message != WM_WAKE {
                DispatchMessageW(&msg);
            }
        }
    }
}

struct Worker {
    settings: CaptureSettings,
    ui: UiSender,
    window: HWND,
    uia: Option<Uia>,
    rules: Option<AppRules>,
    shared: Arc<Shared>,
}

pub(crate) fn host_rules() -> Result<AppRules, String> {
    let path = crate::config_dir().join("app-rules.toml");
    match std::fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(AppRules::default()),
        Err(_) => return Err("无法读取 app-rules.toml".into()),
        Ok(meta) if !meta.is_file() || meta.len() > 1024 * 1024 || !win::local_file(&path) =>
            return Err("app-rules.toml 需要是本地普通文件且不超过 1 MiB".into()),
        Ok(_) => {}
    }
    AppRules::parse(&std::fs::read_to_string(path).map_err(|_| "无法读取 app-rules.toml")?)
}

impl Worker {
    fn prepare_current(&self) {
        let hwnd = unsafe { GetForegroundWindow() };
        self.prepare(hwnd, win::window_pid(hwnd), Temporary::new());
    }

    fn prepare(&self, hwnd: HWND, pid: u32, observed: Temporary) {
        if pid == 0 || pid == std::process::id() { return; }
        // Only process metadata. Even a brief visit to an excluded app ends
        // the preceding sequence. Never cache a stale target for selection.
        let current = || hwnd == unsafe { GetForegroundWindow() } && pid == win::window_pid(hwnd);
        let info = self.rules.as_ref().and_then(|rules| {
            if !current() { return None; }
            let mut info = win::describe_window(hwnd)?;
            if info.pid != pid { return None; }
            info.rule = rules.for_app(&info.exe);
            Some(info)
        });
        let restricted = if let Some(target) = &info {
            target.rule.deny_read || self.settings.exclude.contains(&target.exe)
        } else {
            let exe = win::inspect_process(pid).exe;
            self.settings.exclude.contains(&exe)
                || self.rules.as_ref().is_none_or(|rules| rules.for_app(&exe).deny_read)
        };
        if restricted {
            observed.revoke_through();
            self.ui.send(UiMsg::Restricted);
        }
        if !current() { return; }
        if restricted || info.is_none() {
            self.shared.session.fetch_add(1, Ordering::AcqRel);
        }
        if let Ok(mut store) = self.shared.foreground.write() {
            *store = info;
        }
    }

    fn reload_rules(&mut self) {
        let loaded = host_rules();
        let changed = loaded.as_ref().ok() != self.rules.as_ref();
        if let Err(error) = &loaded {
            self.ui.send(UiMsg::InputNotice(format!("{error}，已暂停捕获")));
        }
        self.rules = loaded.ok();
        self.shared.rules_ready.store(self.rules.is_some(), Ordering::Release);
        if changed {
            self.shared.session.fetch_add(1, Ordering::AcqRel);
            if self.shared.active.swap(0, Ordering::AcqRel) != 0 {
                self.ui.send(UiMsg::Dismiss);
            }
            self.prepare_current();
        }
    }

    fn run(mut self, rx: Receiver<Msg>) {
        self.reload_rules();
        loop {
            wait(INFINITE);
            while let Ok(message) = rx.try_recv() {
                let begin = Instant::now();
                let (id, result) = match message {
                    Msg::Prepare { hwnd, pid, observed } => {
                        self.prepare(HWND(hwnd as _), pid, observed);
                        continue;
                    }
                    Msg::RefreshRules => {
                        self.reload_rules();
                        continue;
                    }
                    Msg::Clipboard { id, .. } if self.live(id) && self.rules.is_none() => {
                        (id, Err("应用规则无效，已暂停捕获"))
                    }
                    Msg::Resolve { id, target, pos } if self.live(id) => {
                        (id, self.read_selection(id, &target, pos))
                    }
                    Msg::Clipboard { id, version } if self.live(id) => {
                        (id, clipboard::read_explicit(self.window, version)
                            .map(|content| Captured::new(content, Origin::Clipboard)))
                    }
                    Msg::Resolve { .. } | Msg::Clipboard { .. } => continue,
                    Msg::Settings(settings) => {
                        let changed = self.settings.exclude != settings.exclude;
                        self.settings = settings;
                        if changed { self.prepare_current(); }
                        continue;
                    }
                    Msg::Quit => return,
                };
                if self.live(id) {
                    let capture = result.unwrap_or_else(Captured::failed);
                    debug!("capture: request {id}: {} in {} ms", capture.describe(), begin.elapsed().as_millis());
                    self.ui.send(UiMsg::Captured { press: id, capture });
                }
            }
        }
    }

    fn live(&self, id: u64) -> bool {
        self.shared.allowed.load(Ordering::Acquire) && self.shared.active.load(Ordering::Acquire) == id
            && !Temporary(id).revoked()
    }

    fn read_selection(
        &mut self, id: u64, target: &WindowInfo, pos: Option<Pos>,
    ) -> Result<Captured, &'static str> {
        let changed = "原选区已变化，请重新选择";
        if target.rule.deny_read || !self.rules.as_ref().is_some_and(|r| r.for_app(&target.exe) == target.rule) {
            return Err("此应用禁止读取或规则已变化");
        }
        if !self.live(id) || !target.still_focused() {
            return Err(changed);
        }
        let chain = focus_chain(target);
        let web = is_web_context(target, pos, &chain);
        let selected = |content| Captured::new(content, Origin::Selection);
        // Explorer exposes the selected files without needing UIA or a copy.
        let mut captured = if shell::is_file_view(target) && !is_edit(&chain) {
            let (files, incomplete) = shell::selected_files(target).ok_or("无法读取所选文件")?;
            if files.is_empty() {
                return Err(if incomplete { "无法读取所选文件" } else { "没有选中文件" });
            }
            if !self.live(id) || !target.still_focused() {
                return Err(changed);
            }
            if !incomplete && files.len() == 1 && let Some(image) = clipboard::load_image_file(&files[0]) {
                selected(Content::Image(image))
            } else {
                let mut capture = selected(Content::Files(files));
                if incomplete {
                    capture.issue = Some("只读到部分文件，请核对范围");
                }
                capture
            }
        } else {
            let selection = if web {
                Selection::Unsupported
            } else if target.rule.no_uia {
                return Err("此应用已停用自动取词，请手动复制");
            } else {
                if self.uia.is_none() {
                    self.uia = Uia::new();
                }
                if !self.live(id) || !target.still_focused() {
                    return Err(changed);
                }
                self.uia.as_ref().map_or(Selection::Unsupported, |uia| uia.selection(target, pos))
            };
            match selection {
                Selection::Text { text, ranges, incomplete } => Captured {
                    content: Some((Content::Text(text), Origin::Selection)),
                    issue: incomplete.then_some("选区不完整，请核对后再发送"),
                    ranges,
                    source: None,
                },
                Selection::Protected => return Err("此控件不允许读取"),
                Selection::Failed => return Err("未能核对选区，请手动复制"),
                Selection::Empty => return Err("没有选中文字"),
                Selection::Unsupported => {
                    if target.rule.no_copy { return Err("此应用已禁用模拟复制"); }
                    let mut chord = chord_for(&target.exe, &chain, &self.settings)
                        .ok_or("请主动选择剪贴板内容")?;
                    if target.rule.no_ctrl_c && chord == Chord::CtrlInsertThenC {
                        chord = Chord::CtrlInsert;
                    }
                    selected(self.copy(id, target, chord)?)
                }
            }
        };
        if !self.live(id) || !target.still_focused() {
            return Err(changed);
        }
        captured.source = Some(target.clone());
        Ok(captured)
    }

    fn copy(&self, id: u64, target: &WindowInfo, chord: Chord) -> Result<Content, &'static str> {
        const CHANGED: &str = "输入目标已变化，请重新选择";
        if !keys::modifiers_released(Duration::from_millis(300), || self.live(id)) {
            return Err("请松开修饰键后重试");
        }
        if !self.live(id) || !target.still_focused() {
            return Err(CHANGED);
        }
        let mut input = last_input().ok_or(CHANGED)?;
        let snapshot = clipboard::snapshot(self.window).map_err(|reason| {
            info!("capture: cannot borrow clipboard ({reason})");
            "无法安全借用剪贴板，请手动复制"
        })?;
        let stages: &[(Chord, Duration)] = if chord == Chord::CtrlInsertThenC {
            let first = (self.settings.wait / 2).min(Duration::from_millis(90));
            &[(Chord::CtrlInsert, first), (Chord::CtrlC, self.settings.wait - first)]
        } else {
            &[(chord, self.settings.wait)]
        };
        for &(stroke, timeout) in stages {
            // A delayed first reply must never trigger another injection.
            if !self.live(id) || !target.still_focused() || last_input() != Some(input)
                || clipboard::sequence() != snapshot.before
                || !keys::modifiers_released(Duration::ZERO, || self.live(id))
            {
                return Err(CHANGED);
            }
            input = keys::send(stroke, input, || {
                self.live(id) && unsafe { GetForegroundWindow() } == target.handle()
                    && win::focused(target.handle()) == Some(target.focus)
            })?;
            let deadline = Instant::now() + timeout;
            loop {
                if !self.live(id) || last_input() != Some(input) {
                    return Err(CHANGED);
                }
                let observed = clipboard::sequence();
                if observed != snapshot.before {
                    let raw = clipboard::take_copy(self.window, snapshot, observed, target, || {
                        self.live(id) && target.still_focused() && last_input() == Some(input)
                    })?;
                    return raw.and_then(clipboard::RawCapture::into_content).ok_or("选区为空、过大或格式不支持");
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                wait(remaining.as_millis().clamp(1, 8) as u32);
            }
        }
        // A later write cannot be attributed to this request, even from the
        // same application. Never monitor or undo it.
        Err("未读到选区，可手动复制后使用剪贴板")
    }
}

fn is_edit(chain: &[String]) -> bool {
    chain.first().is_some_and(|class| {
        class.eq_ignore_ascii_case("edit") || class.to_ascii_lowercase().starts_with("richedit")
    })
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
    // Unknown hosts can contain a terminal even if their executable name
    // has never appeared in the deny list. Only use Ctrl+C on known editors
    // without a terminal, recognised browser controls and ordinary chat apps.
    let ordinary = is_edit(chain) || is_web(exe, chain)
        || matches!(exe, "wechat.exe" | "weixin.exe" | "qq.exe" | "winword.exe"
            | "excel.exe" | "powerpnt.exe" | "acrord32.exe" | "sumatrapdf.exe"
            | "notepad.exe" | "notepad++.exe");
    let ctrl_c_is_safe = ordinary && settings.ctrl_c_fallback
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
        CaptureSettings::from(&config::Settings::default())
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
        assert_eq!(chord("unclassified.exe", &["CustomFrame"]), Some(Chord::CtrlInsert));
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
    fn empty_and_failed_selection_cannot_contribute_unrequested_contents() {
        assert!(Captured::default().content.is_none());
        let failed = Captured::failed("选区不可用");
        assert!(failed.content.is_none());
        assert!(failed.issue.is_some());
        let text = Captured::new(Content::Text("  原文  ".into()), Origin::Selection);
        assert_eq!(text.ranges.first(), Some(&(0..10)));
        assert!(matches!(text.content, Some((_, Origin::Selection))));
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
    fn pixel_budget_precedes_bitmap_allocation() {
        assert!(!usable_dimensions((0, 4)));
        assert!(!usable_dimensions((u32::MAX, u32::MAX)));
        assert!(usable_dimensions((7680, 4320)));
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
            ..Default::default()
        };
        assert_eq!(capture.describe(), "text, 12 chars, from the clipboard");
        assert_eq!(Captured::default().describe(), "nothing");
    }
}
