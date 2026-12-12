//! Clipboard access for the capture worker: read what a copy produced, and
//! put back exactly what was there before.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, EnumClipboardFormats, GetClipboardData,
    GetClipboardFormatNameW, GetClipboardOwner, GetClipboardSequenceNumber, OpenClipboard, RegisterClipboardFormatW,
    SetClipboardData,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc, GlobalFlags, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::core::PCWSTR;

use crate::capture::{Content, Image, ImageFormat};
use crate::win::{self, wide};

const CF_TEXT: u32 = 1;
const CF_BITMAP: u32 = 2;
const CF_OEMTEXT: u32 = 7;
const CF_DIB: u32 = 8;
const CF_UNICODETEXT: u32 = 13;
const CF_HDROP: u32 = 15;
const CF_DIBV5: u32 = 17;
/// Returned by `GlobalFlags` when a handle is not a valid global memory block.
const GMEM_INVALID_HANDLE: u32 = 0x8000;

/// Snapshots larger or slower than this are not attempted; the capture is
/// skipped instead so the user's clipboard is never left half restored.
const SNAPSHOT_BYTES: usize = 128 * 1024 * 1024;
const SNAPSHOT_TIME: Duration = Duration::from_millis(800);
/// Above this size, skip copying the sibling `CF_DIB` once lossless `CF_DIBV5`
/// has already been saved (Windows synthesizes `CF_DIB` and `CF_BITMAP` from it).
const LARGE_DIB_BYTES: usize = 4 * 1024 * 1024;
/// Single image files larger than this stay as file paths instead of being read into RAM.
pub const MAX_IMAGE_FILE_BYTES: u64 = 20 * 1024 * 1024;

pub fn sequence() -> u32 {
    unsafe { GetClipboardSequenceNumber() }
}

fn format_id(name: &str) -> u32 {
    unsafe { RegisterClipboardFormatW(PCWSTR(wide(name).as_ptr())) }
}

fn format_name(format: u32) -> String {
    let mut buffer = [0u16; 128];
    let len = unsafe { GetClipboardFormatNameW(format, &mut buffer) };
    String::from_utf16_lossy(&buffer[..len.max(0) as usize])
}

/// The clipboard, held open until dropped.
struct Open;

impl Open {
    /// Another program may hold the clipboard for a moment, so retry briefly.
    fn new(owner: HWND) -> Option<Self> {
        for attempt in 0..12 {
            if unsafe { OpenClipboard(owner) }.is_ok() {
                return Some(Self);
            }
            std::thread::sleep(Duration::from_millis(if attempt < 4 { 2 } else { 8 }));
        }
        None
    }

    fn formats(&self) -> Vec<u32> {
        let mut formats = Vec::new();
        let mut format = 0;
        loop {
            format = unsafe { EnumClipboardFormats(format) };
            if format == 0 {
                return formats;
            }
            formats.push(format);
        }
    }

    /// Bytes of a memory-backed format. Asking for a format makes its owner
    /// render it if it was promised lazily.
    fn bytes(&self, format: u32) -> Option<Vec<u8>> {
        self.bytes_within(format, SNAPSHOT_BYTES)
    }

    fn bytes_within(&self, format: u32, limit: usize) -> Option<Vec<u8>> {
        unsafe {
            let handle = GetClipboardData(format).ok()?;
            let memory = HGLOBAL(handle.0);
            if GlobalFlags(memory) == GMEM_INVALID_HANDLE {
                return None;
            }
            let size = GlobalSize(memory);
            if size > limit {
                return None;
            }
            if size == 0 {
                return Some(Vec::new());
            }
            let pointer = GlobalLock(memory);
            if pointer.is_null() {
                return None;
            }
            let bytes = std::slice::from_raw_parts(pointer.cast::<u8>(), size).to_vec();
            let _ = GlobalUnlock(memory);
            Some(bytes)
        }
    }

    fn place(&self, format: u32, memory: GlobalBytes) -> bool {
        let placed = unsafe { SetClipboardData(format, HANDLE(memory.0.0)).is_ok() };
        if placed {
            // The system owns the memory after a successful transfer.
            std::mem::forget(memory);
        }
        placed
    }
}

struct GlobalBytes(HGLOBAL);

impl GlobalBytes {
    fn new(bytes: &[u8]) -> Option<Self> {
        unsafe {
            let memory = Self(GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, bytes.len().max(1)).ok()?);
            if !bytes.is_empty() {
                let pointer = GlobalLock(memory.0);
                if pointer.is_null() {
                    return None;
                }
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), pointer.cast::<u8>(), bytes.len());
                let _ = GlobalUnlock(memory.0);
            }
            Some(memory)
        }
    }
}

impl Drop for GlobalBytes {
    fn drop(&mut self) {
        unsafe {
            let _ = GlobalFree(self.0);
        }
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

/// Put a picture on the clipboard as a DIB and, when available, as PNG.
pub fn write_image(owner: HWND, bytes: &[u8]) -> bool {
    let Ok(bitmap) = ::image::load_from_memory(bytes) else {
        return false;
    };
    let mut bmp = std::io::Cursor::new(Vec::new());
    // A DIB is a BMP file without its 14-byte header.
    if bitmap
        .write_to(&mut bmp, ::image::ImageFormat::Bmp)
        .is_err()
    {
        return false;
    }
    write_prepared_image(owner, bmp.get_ref(), bytes.starts_with(b"\x89PNG").then_some(bytes), None)
}

/// Delayed crop copies must still own the click's clipboard version when
/// committing. Allocate both payloads before opening or emptying the clipboard.
pub(crate) fn write_prepared_image(owner: HWND, bmp: &[u8], png: Option<&[u8]>, expected: Option<u32>) -> bool {
    let Some(dib) = bmp.get(14..).filter(|dib| !dib.is_empty()).and_then(GlobalBytes::new) else {
        return false;
    };
    let png = if let Some(bytes) = png {
        let Some(png) = GlobalBytes::new(bytes) else {
            return false;
        };
        Some(png)
    } else {
        None
    };
    let Some(clipboard) = Open::new(owner) else {
        return false;
    };
    if expected.is_some_and(|version| version == 0 || version != sequence()
        || unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() } != owner)
    {
        return false;
    }
    if unsafe { EmptyClipboard() }.is_err() {
        return false;
    }
    let placed = png.is_some_and(|png| clipboard.place(format_id("PNG"), png));
    let placed = clipboard.place(CF_DIB, dib) || placed;
    placed
}

/// Everything on the clipboard that can be copied byte for byte.
pub struct Snapshot {
    formats: Vec<(u32, Vec<u8>)>,
}

/// Formats that cannot or should not be carried over as bytes.
fn skipped(format: u32, name: &str) -> bool {
    match format {
        // GDI handles, not memory. Windows rebuilds bitmaps from the DIB.
        CF_BITMAP | 3 | 9 | 14 => true,
        // Owner-drawn and display variants.
        0x80..=0x8E => true,
        // Private and GDI object ranges hold handles only their owner understands.
        0x200..=0x3FF => true,
        // OLE links, stream-backed shell formats and transient drag/monitor flags
        // cannot be copied as flat HGLOBAL bytes or are meaningless across owners.
        // Note: `Preferred DropEffect` is intentionally kept so Explorer Cut stays Cut.
        _ => matches!(
            name,
            "DataObject"
                | "Ole Private Data"
                | "Link Source"
                | "Link Source Descriptor"
                | "ObjectLink"
                | "OwnerLink"
                | "Native"
                | "Embed Source"
                | "Embedded Object"
                | "Object Descriptor"
                | "FileContents"
                | "DataObjectAttributes"
                | "DataObjectAttributesRequiringElevation"
                | "EnterpriseDataProtectionId"
                | "InShellDragLoop"
                | "DragContext"
                | "DragImageBits"
                | "UsingDefaultDragImage"
                | "DragWindow"
                | "DisableDragText"
                | "IsShowingLayered"
                | "IsShowingText"
                | "ExcludeClipboardContentFromMonitorProcessing"
                // Firefox lists this next to the bitmap of a copied image. It
                // stands for an object inside Firefox and has no bytes to read.
                | "application/x-moz-nativeimage"
        ),
    }
}

/// Why the clipboard could not be copied aside.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapshotError {
    /// Another program kept the clipboard open.
    Busy,
    /// A format that has to be carried over has no bytes to read.
    Unreadable(u32),
    TooLarge,
    TooSlow,
    Protected,
    Changed,
    OutOfMemory,
}

impl std::fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy => f.write_str("another program is holding it open"),
            Self::Unreadable(format) => {
                let name = if *format >= 0xC000 { format_name(*format) } else { String::new() };
                if name.is_empty() {
                    write!(f, "format {format:#x} cannot be read")
                } else {
                    write!(f, "format {format:#x} ({name}) cannot be read")
                }
            }
            Self::TooLarge => f.write_str("it holds too much"),
            Self::TooSlow => f.write_str("reading it takes too long"),
            Self::Protected => f.write_str("a privacy or ownership attribute prevents borrowing"),
            Self::Changed => f.write_str("the clipboard changed while preparing"),
            Self::OutOfMemory => f.write_str("cannot reserve memory for restoration"),
        }
    }
}

/// Allocate restoration resources before the first injected key. Read the
/// snapshot and its version under one lock.
pub struct Prepared {
    pub before: u32,
    formats: Vec<(u32, GlobalBytes)>,
}

fn private_format(name: &str) -> bool {
    matches!(name, "ExcludeClipboardContentFromMonitorProcessing" |
        "CanIncludeInClipboardHistory" | "CanUploadToCloudClipboard" |
        "EnterpriseDataProtectionId" | "Clipboard Viewer Ignore")
}

fn safe_to_borrow(format: u32, name: &str, formats: &[u32]) -> bool {
    if private_format(name) || name == "Preferred DropEffect" {
        return false;
    }
    if format == CF_BITMAP || name == "application/x-moz-nativeimage" {
        return formats.contains(&CF_DIB) || formats.contains(&CF_DIBV5);
    }
    !skipped(format, name)
}

pub fn snapshot(owner: HWND) -> Result<Prepared, SnapshotError> {
    let started = Instant::now();
    let clipboard = Open::new(owner).ok_or(SnapshotError::Busy)?;
    let before = sequence();
    let available = clipboard.formats();
    if available.len() != unsafe {
        windows::Win32::System::DataExchange::CountClipboardFormats()
    } as usize {
        return Err(SnapshotError::Changed);
    }
    let mut offered = Vec::new();
    for &format in &available {
        let name = if format >= 0xC000 { format_name(format) } else { String::new() };
        if !safe_to_borrow(format, &name, &available) || (format >= 0xC000 && name.is_empty()) {
            return Err(SnapshotError::Protected);
        }
        if !skipped(format, &name) {
            offered.push(format);
        }
    }
    let mut remaining = SNAPSHOT_BYTES;
    let mut missing = None;
    let snapshot = snapshot_formats(offered, started, |format| {
        let data = clipboard.bytes_within(format, remaining);
        if let Some(bytes) = &data {
            remaining -= bytes.len();
        } else {
            missing = Some(format);
        }
        data
    })?;
    if let Some(format) = missing {
        return Err(SnapshotError::Unreadable(format));
    }
    if sequence() != before {
        return Err(SnapshotError::Changed);
    }
    drop(clipboard);
    let mut formats = Vec::new();
    for (format, bytes) in snapshot.formats {
        let memory = GlobalBytes::new(&bytes).ok_or(SnapshotError::OutOfMemory)?;
        formats.push((format, memory));
    }
    Ok(Prepared { before, formats })
}

fn snapshot_formats(
    offered: Vec<u32>,
    started: Instant,
    mut copy: impl FnMut(u32) -> Option<Vec<u8>>,
) -> Result<Snapshot, SnapshotError> {
    let mut ordered: Vec<_> = offered.into_iter().enumerate().collect();
    // Read the lossless variants first. The enumeration also contains sibling
    // formats supplied explicitly by the owner, so keep those bytes too.
    ordered.sort_by_key(|&(_, format)| !matches!(format, CF_UNICODETEXT | CF_DIBV5));
    let mut formats = Vec::new();
    let mut total = 0;
    let mut missing_family = [None; 2];
    let mut saved_family = [false; 2];
    let mut saved_dibv5_bytes = 0usize;
    for (position, format) in ordered {
        // On multi-megapixel screenshots, reading both CF_DIBV5 and CF_DIB
        // doubles memory and triggers GDI synthesis; Windows synthesizes CF_DIB
        // from CF_DIBV5 on restore.
        if format == CF_DIB && saved_dibv5_bytes >= LARGE_DIB_BYTES {
            continue;
        }
        let family = match format {
            CF_TEXT | CF_OEMTEXT | CF_UNICODETEXT => Some(0),
            CF_DIB | CF_DIBV5 => Some(1),
            _ => None,
        };
        let Some(bytes) = copy(format) else {
            let Some(family) = family else {
                return Err(SnapshotError::Unreadable(format));
            };
            missing_family[family].get_or_insert(format);
            continue;
        };
        if let Some(family) = family {
            saved_family[family] = true;
        }
        if format == CF_DIBV5 {
            saved_dibv5_bytes = bytes.len();
        }
        total += bytes.len();
        if total > SNAPSHOT_BYTES {
            return Err(SnapshotError::TooLarge);
        }
        if started.elapsed() > SNAPSHOT_TIME {
            return Err(SnapshotError::TooSlow);
        }
        formats.push((position, format, bytes));
    }
    let lost = missing_family.into_iter().zip(saved_family).find_map(|(missing, saved)| missing.filter(|_| !saved));
    if let Some(format) = lost {
        return Err(SnapshotError::Unreadable(format));
    }
    if started.elapsed() > SNAPSHOT_TIME {
        return Err(SnapshotError::TooSlow);
    }
    // Keep the owner's format preference when restoring the data.
    formats.sort_by_key(|&(position, _, _)| position);
    Ok(Snapshot { formats: formats.into_iter().map(|(_, format, bytes)| (format, bytes)).collect() })
}

/// Check writer, clipboard version and input context while holding the
/// clipboard open. Never reopen it between reading and restoring.
pub fn take_copy(
    owner: HWND,
    prepared: Prepared,
    observed: u32,
    target: &win::WindowInfo,
    undisturbed: impl Fn() -> bool,
) -> Result<Option<RawCapture>, &'static str> {
    const CHANGED: &str = "剪贴板或焦点已变化，未覆盖新内容";
    let clipboard = Open::new(owner).ok_or("剪贴板正忙，未恢复旧内容")?;
    let ours = || {
        observed != 0 && observed != prepared.before && sequence() == observed
            && unsafe { GetClipboardOwner() }.is_ok_and(|writer| {
                use windows::Win32::UI::WindowsAndMessaging::{GA_ROOT, GetAncestor};
                win::window_pid(writer) == target.pid && (writer == target.handle()
                    || writer.0 as isize == target.focus || unsafe { GetAncestor(writer, GA_ROOT) } == target.handle())
            })
            && undisturbed()
    };
    if !ours() {
        return Err(CHANGED);
    }
    let formats = clipboard.formats();
    if formats.is_empty() || formats.iter().any(|&format| {
        format >= 0xC000 && private_format(&format_name(format))
    }) {
        return Err("复制内容受保护或尚未就绪，未读取");
    }
    let raw = read_open(&clipboard, &formats, true);
    if !ours() {
        return Err(CHANGED);
    }
    unsafe { EmptyClipboard() }.map_err(|_| "无法恢复旧剪贴板")?;
    let mut complete = true;
    for (format, memory) in prepared.formats {
        complete &= clipboard.place(format, memory);
    }
    if !complete {
        return Err("剪贴板未能完整还原，请检查后再继续");
    }
    Ok(raw)
}

/// Whether `path` has a picture extension we recognize for image assistants.
pub fn is_image_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "webp" | "bmp" | "gif"
            )
        })
}

/// Read a single local image file (up to `MAX_IMAGE_FILE_BYTES`) and normalize
/// it to PNG for the panel and assistant window.
pub fn load_image_file(path: &Path) -> Option<Image> {
    if !is_image_path(path) || !win::local_file(path) {
        return None;
    }
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_IMAGE_FILE_BYTES {
        return None;
    }
    use std::io::Read;
    let mut bytes = Vec::new();
    std::fs::File::open(path).ok()?.take(MAX_IMAGE_FILE_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_IMAGE_FILE_BYTES {
        return None;
    }
    crate::capture::image_bytes_to_png(bytes)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClipboardChoice {
    Files,
    ImageFromFile,
    Image,
    Text,
    None,
}

/// Decide what the clipboard represents when several formats coexist:
/// - Single image file in `CF_HDROP` (WeChat/QQ/Explorer) -> `Image` (preferring
///   clipboard bitmap when also present) or `ImageFromFile`.
/// - Bitmap/PNG alongside plain text (browser "Copy image" with URL/alt text) ->
///   `Image`, EXCEPT when spreadsheet/RTF formats are present (Excel/Word tables
///   attach a preview bitmap alongside text).
fn classify_clipboard(
    has_files: bool,
    single_image_file: bool,
    has_bitmap: bool,
    has_text: bool,
    has_rich_text_or_sheet: bool,
) -> ClipboardChoice {
    if has_files {
        return if single_image_file {
            if has_bitmap { ClipboardChoice::Image } else { ClipboardChoice::ImageFromFile }
        } else {
            ClipboardChoice::Files
        };
    }
    if has_bitmap {
        return if has_text && has_rich_text_or_sheet {
            ClipboardChoice::Text
        } else {
            ClipboardChoice::Image
        };
    }
    if has_text {
        ClipboardChoice::Text
    } else {
        ClipboardChoice::None
    }
}

fn is_rich_text_or_sheet_format(name: &str) -> bool {
    matches!(
        name,
        "Rich Text Format" | "Biff12" | "Biff8" | "XML Spreadsheet" | "Csv"
    )
}

fn has_rich_text_or_sheet(formats: &[u32]) -> bool {
    formats
        .iter()
        .any(|&format| format >= 0xC000 && is_rich_text_or_sheet_format(&format_name(format)))
}

fn has_bitmap_format(formats: &[u32]) -> bool {
    let png = format_id("PNG");
    let mime_png = format_id("image/png");
    formats.iter().any(|&f| matches!(f, CF_DIB | CF_DIBV5 | CF_BITMAP) || f == png || f == mime_png)
}

fn is_empty_selection_clipboard(clipboard: &Open, formats: &[u32]) -> bool {
    let has = |format: u32| formats.contains(&format);
    if has(format_id("VisualStudioEditorOperationsLineCutCopyClipboardTag"))
        || has(format_id("MSDEVLineSelect"))
    {
        return true;
    }
    let custom = format_id("Chromium Web Custom MIME Data Format");
    has(custom)
        && clipboard
            .bytes(custom)
            .is_some_and(|b| is_empty_selection_copy(&b))
}

/// Raw clipboard capture returned before DIB->PNG encoding so `capture.rs` can
/// restore the clipboard immediately before spending CPU on PNG compression.
pub struct RawCapture {
    content: Content,
    fallback_dib: Option<Vec<u8>>,
    fallback_file: Option<PathBuf>,
    promote_single_image_file: bool,
}

impl RawCapture {
    pub fn into_content(self) -> Option<Content> {
        match self.content {
            Content::Files(files) if self.promote_single_image_file && files.len() == 1 => {
                Some(match load_image_file(&files[0]) {
                    Some(image) => Content::Image(image),
                    None => Content::Files(files),
                })
            }
            Content::Image(image) => {
                if image.format == ImageFormat::Png {
                    return crate::capture::image_bytes_to_png(image.bytes).map(Content::Image);
                }
                if image.usable() {
                    let png = image.into_png();
                    if png.format == ImageFormat::Png {
                        return Some(Content::Image(png));
                    }
                }
                if let Some(dib) = self.fallback_dib {
                    let retry = Image { format: ImageFormat::Dib, bytes: dib };
                    if retry.usable() {
                        let png = retry.into_png();
                        if png.format == ImageFormat::Png {
                            return Some(Content::Image(png));
                        }
                    }
                }
                self.fallback_file.and_then(|path| load_image_file(&path)).map(Content::Image)
            }
            other => Some(other),
        }
    }
}

/// Read the clipboard without waiting for PNG encoding. Call `into_content`
/// after restoring the clipboard.
fn read_open(clipboard: &Open, formats: &[u32], fresh_copy: bool) -> Option<RawCapture> {
    let has = |format: u32| formats.contains(&format);

    let files = if has(CF_HDROP) {
        clipboard
            .bytes(CF_HDROP)
            .map(|bytes| parse_file_list(&bytes))
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let single_image_file = !fresh_copy && files.len() == 1 && is_image_path(&files[0]);
    let has_bitmap = has_bitmap_format(formats);
    let rich_or_sheet = has_bitmap && has_rich_text_or_sheet(formats);

    let text = if has(CF_UNICODETEXT) {
        let decoded = clipboard
            .bytes(CF_UNICODETEXT)
            .map(|bytes| decode_utf16(&bytes))
            .unwrap_or_default();
        if !decoded.trim().is_empty()
            && !(fresh_copy && is_empty_selection_clipboard(clipboard, formats))
        {
            Some(decoded)
        } else {
            None
        }
    } else {
        None
    };

    match classify_clipboard(
        !files.is_empty(),
        single_image_file,
        has_bitmap,
        text.is_some(),
        rich_or_sheet,
    ) {
        ClipboardChoice::Files => Some(RawCapture {
            content: Content::Files(files),
            fallback_dib: None,
            fallback_file: None,
            promote_single_image_file: false,
        }),
        ClipboardChoice::ImageFromFile => Some(RawCapture {
            content: Content::Files(files),
            fallback_dib: None,
            fallback_file: None,
            promote_single_image_file: true,
        }),
        ClipboardChoice::Image => {
            if let Some((image, fallback_dib)) = read_open_image_with_fallback(clipboard, formats)
            {
                return Some(RawCapture {
                    content: Content::Image(image),
                    fallback_dib,
                    fallback_file: single_image_file.then(|| files[0].clone()),
                    promote_single_image_file: false,
                });
            }
            if single_image_file {
                return Some(RawCapture {
                    content: Content::Files(files),
                    fallback_dib: None,
                    fallback_file: None,
                    promote_single_image_file: true,
                });
            }
            text.map(|text| RawCapture {
                content: Content::Text(text),
                fallback_dib: None,
                fallback_file: None,
                promote_single_image_file: false,
            })
        }
        ClipboardChoice::Text => text.map(|text| RawCapture {
            content: Content::Text(text),
            fallback_dib: None,
            fallback_file: None,
            promote_single_image_file: false,
        }),
        ClipboardChoice::None => None,
    }
}

/// The user explicitly asked for this version. File resolution and image
/// encoding take place after closing the clipboard.
pub fn read_explicit(owner: HWND, expected: u32) -> Result<Content, &'static str> {
    let clipboard = Open::new(owner).ok_or("剪贴板正忙")?;
    if expected != sequence() {
        return Err("剪贴板已变化，请重新选择");
    }
    let formats = clipboard.formats();
    let raw = read_open(&clipboard, &formats, false).ok_or("剪贴板为空或格式暂不支持")?;
    if expected != sequence() {
        return Err("剪贴板已变化，请重新选择");
    }
    drop(clipboard);
    raw.into_content().ok_or("图片过大或格式不支持")
}

/// Read the clipboard's image, even when the owner also exposes text.
pub fn read_image(owner: HWND) -> Option<Image> {
    let clipboard = Open::new(owner)?;
    let pair = read_open_image_with_fallback(&clipboard, &clipboard.formats())?;
    drop(clipboard);
    match (RawCapture {
        content: Content::Image(pair.0),
        fallback_dib: pair.1,
        fallback_file: None,
        promote_single_image_file: false,
    })
    .into_content()?
    {
        Content::Image(image) => Some(image),
        _ => None,
    }
}

fn read_open_image_with_fallback(clipboard: &Open, formats: &[u32]) -> Option<(Image, Option<Vec<u8>>)> {
    let has = |format| formats.contains(&format);
    for name in ["PNG", "image/png"] {
        let fmt = format_id(name);
        if has(fmt)
            && let Some(bytes) = clipboard
                .bytes(fmt)
                .filter(|b| b.starts_with(b"\x89PNG\r\n\x1a\n"))
        {
            return Some((Image { format: ImageFormat::Png, bytes }, None));
        }
    }
    if has(CF_DIBV5)
        && let Some(v5) = clipboard.bytes(CF_DIBV5).filter(|b| !b.is_empty())
    {
        // Keep CF_DIB as a decode fallback only when small enough not to
        // double memory on huge multi-monitor bitmaps.
        let fallback = (v5.len() < LARGE_DIB_BYTES && (has(CF_DIB) || has(CF_BITMAP)))
            .then(|| clipboard.bytes(CF_DIB).filter(|b| !b.is_empty()))
            .flatten();
        return Some((Image { format: ImageFormat::Dib, bytes: v5 }, fallback));
    }
    if (has(CF_DIB) || has(CF_DIBV5) || has(CF_BITMAP))
        && let Some(bytes) = clipboard.bytes(CF_DIB).filter(|b| !b.is_empty())
    {
        return Some((Image { format: ImageFormat::Dib, bytes }, None));
    }
    None
}

/// UTF-16 up to the first NUL.
fn decode_utf16(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .take_while(|&unit| unit != 0)
        .collect();
    String::from_utf16_lossy(&units)
}

/// `DROPFILES`: a 20-byte header whose first field is the offset of a
/// double-NUL-terminated list of paths.
fn parse_file_list(bytes: &[u8]) -> Vec<PathBuf> {
    if bytes.len() < 20 {
        return Vec::new();
    }
    let offset = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    let wide = u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]) != 0;
    let Some(list) = bytes.get(offset..) else {
        return Vec::new();
    };
    if wide {
        let units: Vec<u16> = list
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        units
            .split(|&unit| unit == 0)
            .take_while(|path| !path.is_empty())
            .map(|path| PathBuf::from(String::from_utf16_lossy(path)))
            .collect()
    } else {
        list.split(|&byte| byte == 0)
            .take_while(|path| !path.is_empty())
            .map(|path| PathBuf::from(String::from_utf8_lossy(path).into_owned()))
            .collect()
    }
}

/// VS Code and editors built on it copy the whole line when nothing is
/// selected, and say so in the metadata they attach to the copy.
fn is_empty_selection_copy(custom_data: &[u8]) -> bool {
    let marker: Vec<u8> =
        "\"isFromEmptySelection\":true".encode_utf16().flat_map(u16::to_le_bytes).collect();
    custom_data.windows(marker.len()).any(|window| window == marker)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protected_and_nonportable_formats_prevent_borrowing() {
        for name in ["ExcludeClipboardContentFromMonitorProcessing", "CanUploadToCloudClipboard",
            "CanIncludeInClipboardHistory", "FileContents", "Preferred DropEffect", "Link Source"] {
            assert!(!safe_to_borrow(0xc123, name, &[CF_UNICODETEXT]));
        }
        assert!(!safe_to_borrow(CF_BITMAP, "", &[CF_BITMAP]));
        assert!(safe_to_borrow(CF_BITMAP, "", &[CF_BITMAP, CF_DIB]));
        assert!(safe_to_borrow(0xc123, "HTML Format", &[CF_UNICODETEXT]));
    }

    #[test]
    fn snapshot_reads_richer_formats_first_and_keeps_each_representation() {
        const CUSTOM: u32 = 0xC000;
        let offered = vec![CUSTOM, CF_TEXT, CF_DIB, CF_UNICODETEXT, CF_DIBV5];
        let mut read = Vec::new();
        let saved = snapshot_formats(offered.clone(), Instant::now(), |format| {
            read.push(format);
            Some(format.to_le_bytes().to_vec())
        }).unwrap();
        assert_eq!(read, [CF_UNICODETEXT, CF_DIBV5, CUSTOM, CF_TEXT, CF_DIB]);
        let expected: Vec<_> = offered.into_iter().map(|format| (format, format.to_le_bytes().to_vec())).collect();
        assert_eq!(saved.formats, expected);
    }

    #[test]
    fn snapshot_uses_family_fallbacks_and_rejects_missing_unrelated_data() {
        let saved = snapshot_formats(vec![CF_UNICODETEXT, CF_TEXT, CF_DIBV5, CF_DIB], Instant::now(), |format| {
            matches!(format, CF_TEXT | CF_DIB).then(|| vec![1, 2, 3, 4])
        }).unwrap();
        assert_eq!(saved.formats.iter().map(|(format, _)| *format).collect::<Vec<_>>(), [CF_TEXT, CF_DIB]);
        let lost = snapshot_formats(vec![CF_UNICODETEXT], Instant::now(), |_| None);
        assert_eq!(lost.err(), Some(SnapshotError::Unreadable(CF_UNICODETEXT)));
        let lost = snapshot_formats(vec![CF_UNICODETEXT, CF_HDROP], Instant::now(), |format| {
            (format == CF_UNICODETEXT).then(|| utf16("测试"))
        });
        assert_eq!(lost.err(), Some(SnapshotError::Unreadable(CF_HDROP)));
        let heavy = snapshot_formats(vec![CF_HDROP], Instant::now(), |_| Some(vec![0u8; SNAPSHOT_BYTES + 1]));
        assert_eq!(heavy.err(), Some(SnapshotError::TooLarge));
    }

    fn utf16(text: &str) -> Vec<u8> {
        text.encode_utf16().flat_map(u16::to_le_bytes).collect()
    }

    #[test]
    fn text_stops_at_the_terminator() {
        let mut bytes = utf16("选中 text");
        bytes.extend([0, 0, b'x', 0]);
        assert_eq!(decode_utf16(&bytes), "选中 text");
        assert_eq!(decode_utf16(&[]), "");
    }

    #[test]
    fn file_lists_are_parsed() {
        let mut bytes = vec![0u8; 20];
        bytes[0] = 20;
        bytes[16] = 1;
        bytes.extend(utf16("C:\\a b\\一.txt\0D:\\two.png\0\0"));
        assert_eq!(
            parse_file_list(&bytes),
            [PathBuf::from("C:\\a b\\一.txt"), PathBuf::from("D:\\two.png")]
        );

        let mut ansi = vec![0u8; 20];
        ansi[0] = 20;
        ansi.extend(b"C:\\x.txt\0\0");
        assert_eq!(parse_file_list(&ansi), [PathBuf::from("C:\\x.txt")]);

        assert!(parse_file_list(&[0; 8]).is_empty());
        let mut bad_offset = vec![0u8; 20];
        bad_offset[0] = 200;
        assert!(parse_file_list(&bad_offset).is_empty());
    }

    #[test]
    fn empty_selection_copies_are_recognized() {
        let line_copy = utf16(
            "vscode-editor-data{\"version\":1,\"isFromEmptySelection\":true,\"mode\":\"rust\"}",
        );
        let real_copy = utf16(
            "vscode-editor-data{\"version\":1,\"isFromEmptySelection\":false,\"mode\":\"rust\"}",
        );
        assert!(is_empty_selection_copy(&line_copy));
        assert!(!is_empty_selection_copy(&real_copy));
        assert!(!is_empty_selection_copy(&[]));
    }

    #[test]
    fn handles_and_ole_links_are_not_snapshotted() {
        assert!(skipped(CF_BITMAP, ""));
        assert!(skipped(14, ""));
        assert!(skipped(0x250, ""));
        assert!(skipped(0xC123, "Link Source"));
        assert!(skipped(0xC123, "FileContents"));
        assert!(skipped(0xC123, "DataObjectAttributes"));
        assert!(skipped(0xC123, "InShellDragLoop"));
        assert!(skipped(0xC123, "ExcludeClipboardContentFromMonitorProcessing"));
        // A picture copied in Firefox must not stop the clipboard from being set aside.
        assert!(skipped(0xC123, "application/x-moz-nativeimage"));
        assert!(!skipped(0xC123, "Preferred DropEffect"));
        assert!(!skipped(0xC123, "HTML Format"));
        assert!(!skipped(CF_HDROP, ""));
    }

    #[test]
    fn snapshot_keeps_zero_byte_formats_and_skips_redundant_large_dib() {
        const MARKER: u32 = 0xC100;
        let saved = snapshot_formats(vec![CF_UNICODETEXT, MARKER], Instant::now(), |format| {
            Some(if format == MARKER { Vec::new() } else { utf16("ok") })
        })
        .unwrap();
        assert_eq!(saved.formats.len(), 2);
        assert!(saved.formats[1].1.is_empty());

        let mut read = Vec::new();
        let saved = snapshot_formats(vec![CF_DIB, CF_DIBV5], Instant::now(), |format| {
            read.push(format);
            Some(vec![0u8; LARGE_DIB_BYTES])
        })
        .unwrap();
        assert_eq!(read, [CF_DIBV5]);
        assert_eq!(saved.formats.len(), 1);
        assert_eq!(saved.formats[0].0, CF_DIBV5);
    }

    #[test]
    fn clipboard_classification_handles_images_files_and_spreadsheets() {
        // Browser "Copy image" with image URL/alt text in CF_UNICODETEXT.
        assert_eq!(classify_clipboard(false, false, true, true, false), ClipboardChoice::Image);
        // Plain screenshot with no text.
        assert_eq!(classify_clipboard(false, false, true, false, false), ClipboardChoice::Image);
        // WeChat/QQ image copy: single image CF_HDROP + CF_DIB + optional text.
        assert_eq!(classify_clipboard(true, true, true, true, false), ClipboardChoice::Image);
        // Explorer Ctrl+C on a single image file (no bitmap format).
        assert_eq!(classify_clipboard(true, true, false, false, false), ClipboardChoice::ImageFromFile);
        // Explorer Ctrl+C on non-image or multiple files.
        assert_eq!(classify_clipboard(true, false, false, false, false), ClipboardChoice::Files);
        // Excel cells: CF_UNICODETEXT + Biff12/XML Spreadsheet + CF_DIB preview.
        assert_eq!(classify_clipboard(false, false, true, true, true), ClipboardChoice::Text);
        // Word copied image: CF_DIB + RTF, empty text.
        assert_eq!(classify_clipboard(false, false, true, false, true), ClipboardChoice::Image);
        // Plain text copy.
        assert_eq!(classify_clipboard(false, false, false, true, false), ClipboardChoice::Text);
        // Empty or filtered empty-selection line copy.
        assert_eq!(classify_clipboard(false, false, false, false, false), ClipboardChoice::None);
    }

    #[test]
    fn image_path_extensions_are_case_insensitive() {
        assert!(is_image_path(Path::new("C:\\pics\\shot.PNG")));
        assert!(is_image_path(Path::new("photo.jpeg")));
        assert!(is_image_path(Path::new("pic.webp")));
        assert!(is_image_path(Path::new("anim.gif")));
        assert!(!is_image_path(Path::new("report.pdf")));
        assert!(!is_image_path(Path::new("notes.txt")));
    }
}
