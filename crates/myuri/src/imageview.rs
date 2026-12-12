//! Image presentation and interactive lightbox preview shared by the assistant
//! chat window and the conversation history view.

use std::cell::Cell;
use std::io::Cursor;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use base64::Engine;
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    Context, CursorStyle, ElementId, FontWeight, InteractiveElement, MouseButton, MouseDownEvent,
    MouseMoveEvent, ObjectFit, ParentElement, Rgba, ScrollEvent, SharedString, Stateful,
    StatefulInteractiveElement, Styled, StyledImage, Window, div, img, px, rgba, svg,
};
use image::ImageDecoder;
use image::metadata::Orientation;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::Foundation::HWND;

use myuri_core::image as core_image;

use crate::theme::{self, Palette};

/// Minimum zoom scale relative to natural image pixels.
const MIN_ZOOM: f32 = 0.25;
/// Maximum zoom scale relative to natural image pixels.
const MAX_ZOOM: f32 = 5.0;
/// Multiplicative step per scroll tick or +/- button click.
const ZOOM_STEP: f32 = 1.2;

/// A decoded-header image ready for aspect-exact display and lightbox preview.
///
/// The encoded bytes live once inside `gpui` (`gpui_kit::Image::bytes()`), so
/// thumbnails and lightbox views do not duplicate image payloads in memory.
#[derive(Clone)]
pub struct MediaImage {
    pub gpui: Arc<gpui_kit::Image>,
    /// Natural display width in pixels (after EXIF orientation).
    pub width: u32,
    /// Natural display height in pixels (after EXIF orientation).
    pub height: u32,
    /// Backing file on disk when this image came from a saved file (e.g. a shot).
    pub path: Option<PathBuf>,
}

impl MediaImage {
    /// Construct from encoded image bytes (PNG, JPEG, WebP, GIF, BMP).
    pub fn from_bytes(bytes: Vec<u8>) -> Option<Self> {
        let format = gpui_format(&bytes)?;
        let (width, height) = natural_dimensions(&bytes).unwrap_or((0, 0));
        Some(Self {
            gpui: Arc::new(gpui_kit::Image::from_bytes(format, bytes)),
            width,
            height,
            path: None,
        })
    }

    /// Construct from a saved file on disk.
    pub fn from_file(path: PathBuf) -> Option<Self> {
        let bytes = std::fs::read(&path).ok()?;
        let mut media = Self::from_bytes(bytes)?;
        media.path = Some(path);
        Some(media)
    }

    /// Construct from encoded bytes together with their saved file path.
    pub fn from_saved_bytes(bytes: Vec<u8>, path: PathBuf) -> Option<Self> {
        let mut media = Self::from_bytes(bytes)?;
        media.path = Some(path);
        Some(media)
    }

    /// Construct from a base64 payload (as stored in `Picture` or history).
    /// Also upgrades raw headerless DIB payloads if legacy data had `image/bmp`.
    pub fn from_base64(mime: &str, data: &str) -> Option<Self> {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(data.trim())
            .ok()?;
        if mime.eq_ignore_ascii_case("image/bmp") && !bytes.starts_with(b"BM") {
            let bmp = dib_to_bmp(&bytes)?;
            return Self::from_bytes(bmp);
        }
        Self::from_bytes(bytes)
    }

    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn bytes(&self) -> &[u8] {
        self.gpui.bytes()
    }
}

/// Detect the GPUI image format from magic bytes.
pub fn gpui_format(bytes: &[u8]) -> Option<gpui_kit::ImageFormat> {
    match core_image::extension(bytes) {
        "png" => Some(gpui_kit::ImageFormat::Png),
        "jpg" | "jpeg" => Some(gpui_kit::ImageFormat::Jpeg),
        "webp" => Some(gpui_kit::ImageFormat::Webp),
        "gif" => Some(gpui_kit::ImageFormat::Gif),
        "bmp" => Some(gpui_kit::ImageFormat::Bmp),
        _ => None,
    }
}

/// Wrap a raw Windows `CF_DIB` / `CF_DIBV5` buffer in a valid 14-byte
/// `BITMAPFILEHEADER` so standard decoders and vision APIs accept it as BMP.
pub fn dib_to_bmp(dib: &[u8]) -> Option<Vec<u8>> {
    if dib.starts_with(b"BM") {
        return Some(dib.to_vec());
    }
    if dib.len() < 40 {
        return None;
    }
    let header_size = u32::from_le_bytes(dib[0..4].try_into().ok()?);
    if header_size < 40 || (header_size as usize) > dib.len() {
        return None;
    }
    let bit_count = u16::from_le_bytes(dib[14..16].try_into().ok()?);
    let compression = u32::from_le_bytes(dib[16..20].try_into().ok()?);
    let colors_used = u32::from_le_bytes(dib[32..36].try_into().ok()?);

    // Palette / bitfield masks sit immediately after the DIB header.
    let extra_bytes: u32 = if colors_used > 0 {
        colors_used.checked_mul(4)?
    } else if bit_count <= 8 {
        (1u32.checked_shl(u32::from(bit_count))?).checked_mul(4)?
    } else if header_size == 40 && compression == 3 {
        // BI_BITFIELDS: 3 RGB masks after BITMAPINFOHEADER.
        12
    } else if header_size == 40 && compression == 6 {
        // BI_ALPHABITFIELDS: 4 RGBA masks after BITMAPINFOHEADER.
        16
    } else {
        0
    };

    let pixel_offset = 14u32.checked_add(header_size)?.checked_add(extra_bytes)?;
    let dib_len = u32::try_from(dib.len()).ok()?;
    let file_size = 14u32.checked_add(dib_len)?;
    if pixel_offset > file_size {
        return None;
    }

    let mut bmp = Vec::with_capacity(14 + dib.len());
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&file_size.to_le_bytes());
    bmp.extend_from_slice(&0u32.to_le_bytes());
    bmp.extend_from_slice(&pixel_offset.to_le_bytes());
    bmp.extend_from_slice(dib);
    Some(bmp)
}

/// Read an image's natural `(width, height)` from its header without decoding
/// pixels, honoring EXIF orientation so it matches GPUI's rendered orientation.
pub fn natural_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    // GIF is decoded by GPUI itself, while the `image` crate here omits the `gif` feature.
    if bytes.len() >= 10 && (bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
        let w = u32::from(u16::from_le_bytes([bytes[6], bytes[7]]));
        let h = u32::from(u16::from_le_bytes([bytes[8], bytes[9]]));
        return (w > 0 && h > 0).then_some((w, h));
    }
    let reader = ::image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut decoder = reader.into_decoder().ok()?;
    let (w, h) = decoder.dimensions();
    if w == 0 || h == 0 {
        return None;
    }
    let swaps = matches!(
        decoder.orientation().ok(),
        Some(
            Orientation::Rotate90
                | Orientation::Rotate270
                | Orientation::Rotate90FlipH
                | Orientation::Rotate270FlipH
        )
    );
    Some(if swaps { (h, w) } else { (w, h) })
}

/// Fit an image of `natural` pixels into `(max_w, max_h)` while preserving its
/// exact aspect ratio. When `upscale` is false, small images keep 1:1 scale so
/// crisp UI crops are never blurred.
pub fn fit_size(natural: (u32, u32), max_w: f32, max_h: f32, upscale: bool) -> (f32, f32) {
    let max_w = max_w.max(1.0);
    let max_h = max_h.max(1.0);
    let (nw, nh) = natural;
    if nw == 0 || nh == 0 {
        return (max_w.min(200.0), max_h.min(150.0));
    }
    let (nw, nh) = (nw as f32, nh as f32);
    let raw = (max_w / nw).min(max_h / nh);
    let scale = if upscale { raw } else { raw.min(1.0) };
    ((nw * scale).max(1.0), (nh * scale).max(1.0))
}

/// Compute `(frame_w, frame_h, img_w, img_h)` for a clickable thumbnail card.
/// Normal images hug their frame 1:1 with zero padding; extreme thin slivers or
/// tiny icons keep their exact aspect ratio inside a comfortable hit target.
pub fn card_geometry(
    natural: (u32, u32),
    max_w: f32,
    max_h: f32,
    min_hit_w: f32,
    min_hit_h: f32,
) -> (f32, f32, f32, f32) {
    let (img_w, img_h) = fit_size(natural, max_w, max_h, false);
    let frame_w = img_w.max(min_hit_w).min(max_w.max(min_hit_w));
    let frame_h = img_h.max(min_hit_h).min(max_h.max(min_hit_h));
    (frame_w, frame_h, img_w, img_h)
}

/// Compute `(chip_w, chip_h, img_w, img_h)` for a composer attachment chip at a
/// uniform `height`, preserving natural aspect ratio without cropping.
pub fn chip_geometry(natural: (u32, u32), height: f32, min_w: f32, max_w: f32) -> (f32, f32, f32, f32) {
    let (nw, nh) = natural;
    if nw == 0 || nh == 0 {
        return (height, height, height, height);
    }
    let ratio = nw as f32 / nh as f32;
    let natural_w_at_h = height * ratio;
    if natural_w_at_h >= min_w && natural_w_at_h <= max_w {
        let w = natural_w_at_h;
        (w, height, w, height)
    } else {
        let chip_w = natural_w_at_h.clamp(min_w, max_w);
        let (img_w, img_h) = fit_size(natural, chip_w, height, true);
        (chip_w, height, img_w, img_h)
    }
}

/// Render a crisp, bubble-free, aspect-exact clickable image card.
///
/// The returned `Stateful<Div>` already has its `.id(...)`, `.cursor_pointer()`,
/// hairline border, hover highlight, and unobtrusive hover-only expand badge;
/// callers attach `.on_click(...)` to open the lightbox.
pub fn image_card(
    id: impl Into<ElementId>,
    group_name: impl Into<SharedString>,
    media: &MediaImage,
    max_w: f32,
    max_h: f32,
    radius: f32,
    palette: Palette,
) -> Stateful<gpui_kit::Div> {
    let group_name: SharedString = group_name.into();
    let (frame_w, frame_h, img_w, img_h) = card_geometry(media.dimensions(), max_w, max_h, 48.0, 44.0);
    let img_radius = if (frame_w - img_w).abs() < 0.5 && (frame_h - img_h).abs() < 0.5 {
        (radius - 1.0).max(0.0)
    } else {
        4.0f32.min(img_w.min(img_h) * 0.25)
    };
    let badge_bg = if is_dark_palette(palette) {
        rgba(0x141413BA)
    } else {
        rgba(0x1F1E1DB0)
    };
    let show_expand = frame_w >= 72.0 && frame_h >= 60.0;
    div()
        .id(id)
        .group(group_name.clone())
        .w(px(frame_w + 2.0))
        .h(px(frame_h + 2.0))
        .flex_none()
        .relative()
        .rounded(px(radius))
        .overflow_hidden()
        .border_1()
        .border_color(palette.hairline)
        .bg(palette.raised)
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .hover(move |style| style.border_color(palette.accent))
        .child(
            img(media.gpui.clone())
                .w(px(img_w))
                .h(px(img_h))
                .rounded(px(img_radius))
                .object_fit(ObjectFit::Contain),
        )
        .when(show_expand, |card| {
            card.child(
                div()
                    .absolute()
                    .top(px(7.0))
                    .right(px(7.0))
                    .size(px(24.0))
                    .rounded(px(7.0))
                    .bg(badge_bg)
                    .flex()
                    .items_center()
                    .justify_center()
                    .opacity(0.0)
                    .group_hover(group_name, |style| style.opacity(1.0))
                    .child(
                        svg()
                            .path("icons/maximize-2.svg")
                            .size(px(12.5))
                            .text_color(gpui_kit::rgb(0xFFFFFF)),
                    ),
            )
        })
}

/// One entry in a lightbox gallery.
#[derive(Clone)]
pub struct LightboxItem {
    pub media: MediaImage,
    /// Whether the host allows sending this image into image-edit mode ("改图").
    pub editable: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ZoomMode {
    /// Fit inside the lightbox stage (capped at 100% for small images).
    Fit,
    /// Explicit zoom scale relative to natural image pixels.
    Scale(f32),
}

/// Actions dispatched by the lightbox to its hosting view (`ChatView` / `HistoryView`).
pub enum LightboxAction {
    Close,
    Copy,
    Save,
    OpenExternal(PathBuf),
    Reveal(PathBuf),
    EditReference(Vec<u8>),
}

/// Outcome of routing a keystroke to an open lightbox.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyOutcome {
    Ignored,
    Handled,
    Close,
    Copy,
}

/// Half-open bounds in the original, EXIF-oriented pixel grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Region {
    left: u32,
    top: u32,
    right: u32,
    bottom: u32,
}

impl Region {
    fn visible(natural: (u32, u32), display: (f32, f32), stage: (f32, f32), pan: (f32, f32)) -> Option<Self> {
        fn axis(pixels: u32, rendered: f32, viewport: f32, offset: f32) -> Option<(u32, u32)> {
            if pixels == 0 || rendered <= 0.0 || viewport <= 0.0 { return None; }
            if rendered <= viewport { return Some((0, pixels)); }
            let edge = (rendered - viewport) * 0.5;
            let start = f64::from(edge - offset.clamp(-edge, edge));
            let ratio = f64::from(pixels) / f64::from(rendered);
            let a = (start * ratio).round() as u32;
            let b = ((start + f64::from(viewport)) * ratio).round() as u32;
            (b > a).then_some((a, b.min(pixels)))
        }
        let (left, right) = axis(natural.0, display.0, stage.0, pan.0)?;
        let (top, bottom) = axis(natural.1, display.1, stage.1, pan.1)?;
        Some(Self { left, top, right, bottom })
    }

    fn between(a: (u32, u32), b: (u32, u32)) -> Self {
        Self {
            left: a.0.min(b.0), top: a.1.min(b.1),
            right: a.0.max(b.0) + 1, bottom: a.1.max(b.1) + 1,
        }
    }

    fn inside(self, other: Self) -> bool {
        self.left >= other.left && self.top >= other.top && self.left < self.right
            && self.right <= other.right && self.top < self.bottom && self.bottom <= other.bottom
    }

    fn pixel(self, at: (f32, f32), bounds: gpui_kit::Bounds<gpui_kit::Pixels>, natural: (u32, u32)) -> (u32, u32) {
        let x = (at.0 - f32::from(bounds.origin.x)) / f32::from(bounds.size.width);
        let y = (at.1 - f32::from(bounds.origin.y)) / f32::from(bounds.size.height);
        (((x * natural.0 as f32) as u32).clamp(self.left, self.right - 1),
         ((y * natural.1 as f32) as u32).clamp(self.top, self.bottom - 1))
    }

    /// GPUI already decoded and oriented the original into BGRA. Copy only
    /// selected rows, preserving alpha. Never sample a scaled screen bitmap.
    fn pixels(self, bytes: &[u8], natural: (u32, u32)) -> Result<image::RgbaImage, &'static str> {
        let (w, h) = natural;
        if !self.inside(Self { left: 0, top: 0, right: w, bottom: h })
            || u64::from(w) * u64::from(h) != (bytes.len() / 4) as u64
            || bytes.len() % 4 != 0
        {
            return Err("图片尺寸不符");
        }
        let width = self.right - self.left;
        let height = self.bottom - self.top;
        let count = u64::from(width) * u64::from(height);
        // DIB and PNG both need a Windows global-memory allocation.
        if count > 16_000_000 { return Err("裁区超过 1600 万像素"); }
        let mut rgba = Vec::with_capacity(count as usize * 4);
        for y in self.top..self.bottom {
            let start = (y as usize * w as usize + self.left as usize) * 4;
            rgba.extend_from_slice(&bytes[start..start + width as usize * 4]);
        }
        for p in rgba.chunks_exact_mut(4) { p.swap(0, 2); }
        image::RgbaImage::from_raw(width, height, rgba).ok_or("裁区不可用")
    }
}

#[derive(Default)]
struct Crop {
    selected: Option<Region>,
    start: Option<(u32, u32)>,
    pending: Option<Arc<()>>,
    note: Option<&'static str>,
}

/// Interactive in-window image preview overlay state.
pub struct Lightbox {
    pub items: Vec<LightboxItem>,
    pub index: usize,
    pub zoom: ZoomMode,
    /// Pan offset relative to stage center, in logical pixels.
    pub pan: (f32, f32),
    crop: Option<Crop>,
    /// Active drag state: (start_x, start_y, start_pan_x, start_pan_y, moved).
    drag: Option<(f32, f32, f32, f32, bool)>,
    /// True right after a real pan drag ends so the subsequent click does not close.
    just_dragged: bool,
    pub copied: bool,
    pub copied_generation: u64,
    pub status: Option<String>,
    pub status_generation: u64,
}

impl Lightbox {
    pub fn open(items: Vec<LightboxItem>, index: usize) -> Option<Self> {
        if items.is_empty() {
            return None;
        }
        Some(Self {
            index: index.min(items.len() - 1),
            items,
            zoom: ZoomMode::Fit,
            pan: (0.0, 0.0),
            crop: None,
            drag: None,
            just_dragged: false,
            copied: false,
            copied_generation: 0,
            status: None,
            status_generation: 0,
        })
    }

    pub fn current(&self) -> Option<&LightboxItem> {
        self.items.get(self.index)
    }

    /// Available stage rectangle inside the window viewport.
    pub fn stage_size(viewport: (f32, f32)) -> (f32, f32) {
        ((viewport.0 - 48.0).max(1.0), (viewport.1 - 116.0).max(1.0))
    }

    /// Scale factor that fits the current image into `stage` without upscaling.
    pub fn fit_scale(&self, stage: (f32, f32)) -> f32 {
        let Some(item) = self.current() else {
            return 1.0;
        };
        let (nw, nh) = item.media.dimensions();
        if nw == 0 || nh == 0 {
            return 1.0;
        }
        ((stage.0 / nw as f32).min(stage.1 / nh as f32)).min(1.0)
    }

    pub fn effective_scale(&self, stage: (f32, f32)) -> f32 {
        match self.zoom {
            ZoomMode::Fit => self.fit_scale(stage),
            ZoomMode::Scale(scale) => scale.clamp(self.min_scale(stage), MAX_ZOOM),
        }
    }

    fn min_scale(&self, stage: (f32, f32)) -> f32 {
        self.fit_scale(stage).min(MIN_ZOOM)
    }

    /// Rendered `(width, height)` in logical pixels at the current zoom.
    pub fn display_size(&self, stage: (f32, f32)) -> (f32, f32) {
        let Some(item) = self.current() else {
            return (0.0, 0.0);
        };
        let (nw, nh) = item.media.dimensions();
        if nw == 0 || nh == 0 {
            return (stage.0.min(360.0), stage.1.min(260.0));
        }
        let scale = self.effective_scale(stage);
        ((nw as f32 * scale).max(1.0), (nh as f32 * scale).max(1.0))
    }

    pub fn can_pan(&self, stage: (f32, f32)) -> bool {
        let (dw, dh) = self.display_size(stage);
        dw > stage.0 + 1.0 || dh > stage.1 + 1.0
    }

    pub fn is_dragging(&self) -> bool {
        self.drag.is_some() || self.crop.as_ref().is_some_and(|c| c.start.is_some())
    }

    fn visible(&self, stage: (f32, f32)) -> Option<Region> {
        Region::visible(self.current()?.media.dimensions(), self.display_size(stage), stage, self.pan)
    }

    fn selection(&self, stage: (f32, f32)) -> Option<Region> {
        let visible = self.visible(stage)?;
        let rect = self.crop.as_ref()?.selected.unwrap_or(visible);
        rect.inside(visible).then_some(rect)
    }

    fn toggle_crop(&mut self) {
        self.end_drag();
        self.just_dragged = false;
        self.crop = self.crop.is_none().then(Crop::default);
    }

    fn refresh_crop(&mut self) {
        if let Some(crop) = self.crop.as_mut() {
            // Never silently enlarge an explicit selection after zooming.
            // A selection that moved offstage needs a new choice.
            crop.start = None;
            crop.pending = None;
            crop.note = None;
        }
    }

    fn select_pixel(&mut self, pixel: (u32, u32)) {
        if let Some(crop) = self.crop.as_mut() {
            crop.pending = None;
            crop.note = None;
            let start = *crop.start.get_or_insert(pixel);
            crop.selected = Some(Region::between(start, pixel));
        }
    }

    fn clamp_pan(&mut self, stage: (f32, f32)) {
        let (dw, dh) = self.display_size(stage);
        let max_x = ((dw - stage.0) * 0.5).max(0.0);
        let max_y = ((dh - stage.1) * 0.5).max(0.0);
        self.pan.0 = self.pan.0.clamp(-max_x, max_x);
        self.pan.1 = self.pan.1.clamp(-max_y, max_y);
    }

    pub fn reset_view(&mut self) {
        self.refresh_crop();
        self.zoom = ZoomMode::Fit;
        self.pan = (0.0, 0.0);
        self.drag = None;
        self.just_dragged = false;
    }

    pub fn prev(&mut self) {
        if self.items.len() > 1 {
            self.index = (self.index + self.items.len() - 1) % self.items.len();
            self.crop = None;
            self.reset_view();
            self.copied = false;
            self.status = None;
        }
    }

    pub fn next(&mut self) {
        if self.items.len() > 1 {
            self.index = (self.index + 1) % self.items.len();
            self.crop = None;
            self.reset_view();
            self.copied = false;
            self.status = None;
        }
    }

    pub fn zoom_by(&mut self, factor: f32, stage: (f32, f32)) {
        let current = self.effective_scale(stage);
        let fit = self.fit_scale(stage);
        let next = (current * factor).clamp(self.min_scale(stage), MAX_ZOOM);
        // Snap smoothly back to Fit when zooming down past or right onto fit scale.
        if factor < 1.0 && (next - fit).abs() / fit.max(0.01) < 0.06 {
            self.reset_view();
            return;
        }
        if next != current {
            self.end_drag();
            self.refresh_crop();
            let ratio = next / current;
            self.pan = (self.pan.0 * ratio, self.pan.1 * ratio);
        }
        self.zoom = ZoomMode::Scale(next);
        self.clamp_pan(stage);
    }

    pub fn zoom_in(&mut self, stage: (f32, f32)) {
        self.zoom_by(ZOOM_STEP, stage);
    }

    pub fn zoom_out(&mut self, stage: (f32, f32)) {
        self.zoom_by(1.0 / ZOOM_STEP, stage);
    }

    pub fn toggle_actual_size(&mut self, stage: (f32, f32)) {
        self.refresh_crop();
        match self.zoom {
            ZoomMode::Scale(s) if (s - 1.0).abs() < 0.02 => self.reset_view(),
            _ => {
                self.zoom = ZoomMode::Scale(1.0);
                self.clamp_pan(stage);
            }
        }
    }

    pub fn toggle_double_click(&mut self, stage: (f32, f32)) {
        match self.zoom {
            ZoomMode::Fit => {
                let fit = self.fit_scale(stage);
                let target = if fit < 0.85 { 1.0 } else { 2.0 };
                self.zoom = ZoomMode::Scale(target);
                self.clamp_pan(stage);
            }
            ZoomMode::Scale(_) => self.reset_view(),
        }
    }

    pub fn on_wheel(&mut self, delta_y: f32, stage: (f32, f32)) {
        if delta_y > 0.0 {
            self.zoom_by(1.16, stage);
        } else if delta_y < 0.0 {
            self.zoom_by(1.0 / 1.16, stage);
        }
    }

    pub fn start_drag(&mut self, pos: (f32, f32), stage: (f32, f32)) {
        self.just_dragged = false;
        if self.can_pan(stage) {
            self.refresh_crop();
            self.clamp_pan(stage);
            self.drag = Some((pos.0, pos.1, self.pan.0, self.pan.1, false));
        }
    }

    pub fn update_drag(&mut self, pos: (f32, f32), stage: (f32, f32)) -> bool {
        let Some((sx, sy, px0, py0, ref mut moved)) = self.drag else {
            return false;
        };
        let dx = pos.0 - sx;
        let dy = pos.1 - sy;
        if dx.abs() > 2.0 || dy.abs() > 2.0 {
            *moved = true;
        }
        self.pan = (px0 + dx, py0 + dy);
        self.clamp_pan(stage);
        true
    }

    pub fn end_drag(&mut self) {
        if let Some(crop) = self.crop.as_mut() && crop.start.take().is_some() {
            self.just_dragged = true;
        }
        if let Some((_, _, _, _, moved)) = self.drag.take() {
            self.just_dragged = moved;
        }
    }

    pub fn consume_backdrop_click(&mut self) -> bool {
        if self.just_dragged {
            self.just_dragged = false;
            return false;
        }
        true
    }

    pub fn clear_dragged(&mut self) {
        self.just_dragged = false;
    }

    pub fn zoom_label(&self, stage: (f32, f32)) -> String {
        match self.zoom {
            ZoomMode::Fit => "适应".into(),
            ZoomMode::Scale(_) => format!("{}%", (self.effective_scale(stage) * 100.0).round() as u32),
        }
    }

    /// Route keyboard input while the lightbox is open.
    pub fn handle_key(&mut self, key: &str, ctrl: bool, stage: (f32, f32)) -> KeyOutcome {
        if ctrl {
            return match key {
                "c" => KeyOutcome::Copy,
                "+" | "=" => {
                    self.zoom_in(stage);
                    KeyOutcome::Handled
                }
                "-" => {
                    self.zoom_out(stage);
                    KeyOutcome::Handled
                }
                "0" => {
                    self.reset_view();
                    KeyOutcome::Handled
                }
                _ => KeyOutcome::Ignored,
            };
        }
        match key {
            "escape" if self.crop.is_some() => {
                self.toggle_crop();
                KeyOutcome::Handled
            }
            "escape" => KeyOutcome::Close,
            "left" => {
                self.prev();
                KeyOutcome::Handled
            }
            "right" => {
                self.next();
                KeyOutcome::Handled
            }
            "+" | "=" => {
                self.zoom_in(stage);
                KeyOutcome::Handled
            }
            "-" => {
                self.zoom_out(stage);
                KeyOutcome::Handled
            }
            "0" => {
                self.reset_view();
                KeyOutcome::Handled
            }
            "1" => {
                self.toggle_actual_size(stage);
                KeyOutcome::Handled
            }
            _ => KeyOutcome::Ignored,
        }
    }
}

fn copy_crop<V: 'static>(
    host: &mut V,
    stage: (f32, f32),
    preview: Option<Region>,
    image_id: u64,
    access: impl Fn(&mut V) -> &mut Option<Lightbox> + Copy + 'static,
    window: &mut Window,
    cx: &mut Context<V>,
) {
    let Some(lb) = access(host).as_mut() else { return };
    let Some(item) = lb.current().filter(|item| item.media.gpui.id() == image_id) else { return };
    let area = lb.selection(stage);
    let natural = item.media.dimensions();
    let image = item.media.gpui.clone();
    let Some(crop) = lb.crop.as_mut() else { return };
    if crop.pending.is_some() || crop.start.is_some() { return; }
    let Some(area) = area.filter(|area| Some(*area) == preview) else {
        crop.note = Some("裁区已变化，请重新框选");
        return cx.notify();
    };
    let expected = crate::clipboard::sequence();
    let Ok(RawWindowHandle::Win32(handle)) = HasWindowHandle::window_handle(window).map(|h| h.as_raw()) else {
        crop.note = Some("无法确认当前窗口");
        return cx.notify();
    };
    let owner = handle.hwnd.get();
    let Some(rendered) = image.get_render_image(window, cx) else {
        crop.note = Some("图片未就绪");
        return cx.notify();
    };
    if rendered.frame_count() != 1 {
        crop.note = Some("多帧图片无法确认当前帧");
        return cx.notify();
    }
    let size = rendered.size(0);
    if (u32::from(size.width), u32::from(size.height)) != natural {
        crop.note = Some("预览与原图尺寸不符");
        return cx.notify();
    }
    let job = Arc::new(());
    crop.pending = Some(job.clone());
    crop.note = None;
    let viewport = window.viewport_size();
    cx.notify();
    let encode = cx.background_executor().spawn(async move {
        let pixels = area.pixels(rendered.as_bytes(0).ok_or("图片内容不可用")?, natural)?;
        let selected = image::DynamicImage::ImageRgba8(pixels);
        let mut png = Cursor::new(Vec::new());
        let mut bmp = Cursor::new(Vec::new());
        selected.write_to(&mut png, image::ImageFormat::Png).map_err(|_| "无法编码 PNG")?;
        selected.write_to(&mut bmp, image::ImageFormat::Bmp).map_err(|_| "无法编码位图")?;
        Ok::<_, &'static str>((bmp.into_inner(), png.into_inner()))
    });
    cx.spawn_in(window, async move |this, cx| {
        let result = encode.await;
        let _ = this.update_in(cx, |host, window, cx| {
            let Some(lb) = access(host).as_mut() else { return };
            let current = lb.current().is_some_and(|item| item.media.gpui.id() == image_id)
                && lb.selection(stage) == Some(area) && window.viewport_size() == viewport;
            let Some(crop) = lb.crop.as_mut() else { return };
            if !crop.pending.as_ref().is_some_and(|p| Arc::ptr_eq(p, &job)) { return; }
            crop.pending = None;
            crop.note = Some(match result {
                Err(error) => error,
                Ok(_) if !current || !window.is_window_active() => "窗口已变化，取消复制",
                Ok((bmp, png)) => {
                    if crate::clipboard::write_prepared_image(HWND(owner as _), &bmp, Some(&png), Some(expected)) {
                        "已复制裁区"
                    } else {
                        "剪贴板已变化或不可用"
                    }
                }
            });
            cx.notify();
        });
    }).detach();
}

/// Render the full-window interactive lightbox overlay.
pub fn render_lightbox<V: 'static>(
    lightbox: &Lightbox,
    palette: Palette,
    viewport: (f32, f32),
    cx: &mut Context<V>,
    access: impl Fn(&mut V) -> &mut Option<Lightbox> + Copy + 'static,
    on_action: impl Fn(&mut V, LightboxAction, &mut Window, &mut Context<V>) + Copy + 'static,
) -> Option<Stateful<gpui_kit::Div>> {
    let item = lightbox.current()?.clone();
    let stage = Lightbox::stage_size(viewport);
    let cropping = lightbox.crop.is_some();
    let preview = lightbox.selection(stage);
    let visible = lightbox.visible(stage);
    let image_id = item.media.gpui.id();
    // Both chat and settings embed this overlay at different offsets. Get
    // the actual paint bounds in logical units, including mixed-DPI resizing.
    let bounds = Rc::new(Cell::new(None));
    let for_press = bounds.clone();
    let for_drag = bounds.clone();
    let (display_w, display_h) = lightbox.display_size(stage);
    let (pan_x, pan_y) = {
        let max_x = ((display_w - stage.0) * 0.5).max(0.0);
        let max_y = ((display_h - stage.1) * 0.5).max(0.0);
        (lightbox.pan.0.clamp(-max_x, max_x), lightbox.pan.1.clamp(-max_y, max_y))
    };
    let can_pan = lightbox.can_pan(stage);
    let dragging = lightbox.is_dragging();
    let multi = lightbox.items.len() > 1;
    let total = lightbox.items.len();
    let index = lightbox.index;
    let dark = is_dark_palette(palette);

    let scrim = if dark {
        rgba(0x141413EA)
    } else {
        rgba(0x1E1D1AD6)
    };
    let bar_bg = palette.raised;
    let bar_border = palette.hairline;
    let frame_border = if dark {
        rgba(0xF0EEE626)
    } else {
        rgba(0xFFFFFF40)
    };

    // Center the image in the visual canvas between top bar (44px) and bottom toolbar (68px).
    let stage_center_x = viewport.0 * 0.5;
    let stage_center_y = 46.0 + stage.1 * 0.5;
    let frame_w = display_w + 2.0;
    let frame_h = display_h + 2.0;
    let left = stage_center_x - frame_w * 0.5 + pan_x;
    let top = stage_center_y - frame_h * 0.5 + pan_y;
    let rounded_frame: f32 = if can_pan || cropping { 0.0 } else { 10.0 };
    let img_radius = (rounded_frame - 1.0).max(0.0);

    let image_cursor = if cropping && lightbox.drag.is_none() {
        CursorStyle::Crosshair
    } else if dragging {
        CursorStyle::ClosedHand
    } else if can_pan {
        CursorStyle::OpenHand
    } else {
        CursorStyle::PointingHand
    };

    let (nw, nh) = item.media.dimensions();
    let meta = match (multi, nw > 0 && nh > 0) {
        (true, true) => Some(format!("{} / {} · {} × {}", index + 1, total, nw, nh)),
        (true, false) => Some(format!("{} / {}", index + 1, total)),
        (false, true) => Some(format!("{} × {}", nw, nh)),
        (false, false) => None,
    };

    let zoom_label = lightbox.zoom_label(stage);
    let at_actual = matches!(lightbox.zoom, ZoomMode::Scale(s) if (s - 1.0).abs() < 0.02);
    let copied = lightbox.copied;
    let (meta, status) = if let Some(crop) = lightbox.crop.as_ref() {
        let label = preview.map_or_else(|| "请重新框选".to_string(), |r| {
            format!("裁区 {} × {}", r.right - r.left, r.bottom - r.top)
        });
        match crop.note {
            Some(note) => (None, Some(note.to_string())),
            None => (Some(label), (viewport.0 >= 468.0).then(|| "拖选 · Shift 平移 · Ctrl+C 整图".into())),
        }
    } else {
        (meta, lightbox.status.clone())
    };
    let path_for_reveal = item.media.path.clone();
    let path_for_open = item.media.path.clone();
    let has_path = item.media.path.is_some();
    let edit_image = (!cropping && item.editable).then(|| item.media.gpui.clone());

    let bar_icon_btn = |id: &'static str, icon: &'static str, color: Rgba| {
        div()
            .id(id)
            .size(px(28.0))
            .flex_none()
            .rounded(px(7.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .hover(move |style| style.bg(palette.selected))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(svg().path(icon).size(px(14.5)).text_color(color))
    };

    let divider = || {
        div()
            .w(px(1.0))
            .h(px(16.0))
            .mx(px(3.0))
            .flex_none()
            .bg(palette.hairline)
    };

    let mut toolbar = div()
        .id("lightbox-toolbar")
        .h(px(36.0))
        .px(px(5.0))
        .rounded(px(11.0))
        .border_1()
        .border_color(bar_border)
        .bg(bar_bg)
        .shadow_lg()
        .flex()
        .items_center()
        .gap(px(2.0))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(|_, _, cx| cx.stop_propagation())
        .child(
            bar_icon_btn("lb-zoom-out", "icons/zoom-out.svg", palette.muted).on_click(
                cx.listener(move |this, _, _, cx| {
                    if let Some(lb) = access(this).as_mut() {
                        lb.zoom_out(stage);
                        cx.notify();
                    }
                }),
            ),
        )
        .child(
            div()
                .id("lb-zoom-reset")
                .h(px(28.0))
                .min_w(px(46.0))
                .px(px(7.0))
                .rounded(px(7.0))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .font(theme::mono())
                .text_size(px(11.5))
                .text_color(palette.ink)
                .hover(move |style| style.bg(palette.selected))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(lb) = access(this).as_mut() {
                        lb.reset_view();
                        cx.notify();
                    }
                }))
                .child(zoom_label),
        )
        .child(
            bar_icon_btn("lb-zoom-in", "icons/zoom-in.svg", palette.muted).on_click(
                cx.listener(move |this, _, _, cx| {
                    if let Some(lb) = access(this).as_mut() {
                        lb.zoom_in(stage);
                        cx.notify();
                    }
                }),
            ),
        )
        .child(
            div()
                .id("lb-actual")
                .h(px(28.0))
                .px(px(7.0))
                .rounded(px(7.0))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .font(theme::mono())
                .text_size(px(11.5))
                .font_weight(if at_actual {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::NORMAL
                })
                .text_color(if at_actual {
                    palette.accent
                } else {
                    palette.muted
                })
                .when(at_actual, |el| el.bg(palette.accent_wash))
                .hover(move |style| style.bg(palette.selected))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(lb) = access(this).as_mut() {
                        lb.toggle_actual_size(stage);
                        cx.notify();
                    }
                }))
                .child("1:1"),
        )
        .child(divider())
        .when(!cropping, |bar| bar.child(
            bar_icon_btn(
                "lb-copy",
                if copied {
                    "icons/check.svg"
                } else {
                    "icons/copy.svg"
                },
                if copied {
                    palette.accent
                } else {
                    palette.muted
                },
            )
            .on_click(cx.listener(move |this, _, window, cx| {
                on_action(this, LightboxAction::Copy, window, cx);
            })),
        ));

    if let Some(crop) = lightbox.crop.as_ref() {
        toolbar = toolbar.when(crop.selected.is_some(), |bar| bar.child(
            div().id("lb-visible-area").h(px(28.0)).px(px(6.0)).rounded(px(7.0))
                .flex().items_center().cursor_pointer().text_size(px(12.0))
                .text_color(palette.muted).hover(move |style| style.bg(palette.selected))
                .child("可见区")
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(lb) = access(this).as_mut() && lb.crop.is_some() {
                        lb.crop = Some(Crop::default());
                        cx.notify();
                    }
                })),
        )).child(
            div().id("lb-copy-area").h(px(28.0)).px(px(8.0)).rounded(px(7.0))
                .flex().items_center().cursor_pointer().text_size(px(12.0))
                .bg(palette.accent_wash).text_color(palette.accent)
                .hover(move |style| style.bg(palette.selected))
                .child(if crop.pending.is_some() { "复制中…" } else { "复制裁区" })
                .on_click(cx.listener(move |this, _, window, cx| {
                    copy_crop(this, stage, preview, image_id, access, window, cx);
                })),
        );
    } else if has_path {
        if let Some(path) = path_for_reveal {
            toolbar = toolbar.child(
                bar_icon_btn("lb-reveal", "icons/folder-open.svg", palette.muted).on_click(
                    cx.listener(move |this, _, window, cx| {
                        on_action(this, LightboxAction::Reveal(path.clone()), window, cx);
                    }),
                ),
            );
        }
        if let Some(path) = path_for_open {
            toolbar = toolbar.child(
                bar_icon_btn("lb-open-external", "icons/external-link.svg", palette.muted)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        on_action(this, LightboxAction::OpenExternal(path.clone()), window, cx);
                    })),
            );
        }
    } else {
        toolbar = toolbar.child(
            bar_icon_btn("lb-save", "icons/download.svg", palette.muted).on_click(cx.listener(
                move |this, _, window, cx| {
                    on_action(this, LightboxAction::Save, window, cx);
                },
            )),
        );
    }

    if let Some(image) = edit_image {
        toolbar = toolbar.child(divider()).child(
            div()
                .id("lb-edit-ref")
                .h(px(28.0))
                .px(px(9.0))
                .rounded(px(7.0))
                .flex()
                .items_center()
                .gap(px(5.0))
                .cursor_pointer()
                .text_size(px(12.0))
                .text_color(palette.ink)
                .hover(move |style| style.bg(palette.selected))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, window, cx| {
                    on_action(this, LightboxAction::EditReference(image.bytes().to_vec()), window, cx);
                }))
                .child(
                    svg()
                        .path("icons/wand-sparkles.svg")
                        .size(px(13.5))
                        .text_color(palette.accent),
                )
                .child("改图"),
        );
    }

    let nav_button = |id: &'static str, icon: &'static str| {
        div()
            .id(id)
            .size(px(34.0))
            .rounded_full()
            .border_1()
            .border_color(bar_border)
            .bg(bar_bg)
            .shadow_md()
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .hover(move |style| style.bg(palette.selected))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(svg().path(icon).size(px(16.0)).text_color(palette.ink))
    };

    Some(
        div()
            .id("lightbox-backdrop")
            .absolute()
            .inset_0()
            .bg(scrim)
            .overflow_hidden()
            .occlude()
            .on_scroll(cx.listener(move |this, event: &ScrollEvent, _, cx| {
                let delta_y = f32::from(event.delta.pixel_delta(px(20.0)).y);
                if let Some(lb) = access(this).as_mut() {
                    lb.on_wheel(delta_y, stage);
                    cx.stop_propagation();
                    cx.notify();
                }
            }))
            .on_mouse_move(cx.listener(move |this, event: &MouseMoveEvent, _, cx| {
                if let Some(lb) = access(this).as_mut() {
                    if event.pressed_button == Some(MouseButton::Left) {
                        let pos = (f32::from(event.position.x), f32::from(event.position.y));
                        if lb.crop.as_ref().is_some_and(|c| c.start.is_some())
                            && let (Some(region), Some(frame)) = (visible, for_drag.get())
                        {
                            lb.select_pixel(region.pixel(pos, frame, (nw, nh)));
                            cx.notify();
                        } else if lb.update_drag(pos, stage) {
                            cx.notify();
                        }
                    } else if lb.is_dragging() {
                        lb.end_drag();
                        cx.notify();
                    }
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| {
                    if let Some(lb) = access(this).as_mut()
                        && lb.is_dragging()
                    {
                        lb.end_drag();
                        cx.notify();
                    }
                }),
            )
            .on_click(cx.listener(move |this, _, window, cx| {
                if let Some(lb) = access(this).as_mut() && lb.consume_backdrop_click() {
                    if lb.crop.is_some() {
                        lb.toggle_crop();
                        cx.notify();
                    } else {
                        on_action(this, LightboxAction::Close, window, cx);
                    }
                }
            }))
            // Stage image layer
            .child(
                div()
                    .id("lightbox-image")
                    .absolute()
                    .left(px(left))
                    .top(px(top))
                    .w(px(frame_w))
                    .h(px(frame_h))
                    .rounded(px(rounded_frame))
                    .overflow_hidden()
                    .border_1()
                    .border_color(frame_border)
                    .bg(palette.raised)
                    .shadow_lg()
                    .cursor(image_cursor)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            if let Some(lb) = access(this).as_mut() {
                                if lb.crop.is_some() && !event.modifiers.shift {
                                    if let (Some(region), Some(frame)) = (visible, for_press.get()) {
                                        let pos = (f32::from(event.position.x), f32::from(event.position.y));
                                        lb.end_drag();
                                        lb.select_pixel(region.pixel(pos, frame, (nw, nh)));
                                    }
                                } else if event.click_count >= 2 && lb.crop.is_none() {
                                    lb.clear_dragged();
                                    lb.toggle_double_click(stage);
                                } else {
                                    lb.start_drag(
                                        (f32::from(event.position.x), f32::from(event.position.y)),
                                        stage,
                                    );
                                }
                                cx.notify();
                            }
                        }),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        if let Some(lb) = access(this).as_mut() {
                            lb.clear_dragged();
                        }
                    }))
                    .child(
                        div().relative().w(px(display_w)).h(px(display_h))
                            .child(img(item.media.gpui).size_full().rounded(px(img_radius)).object_fit(ObjectFit::Contain))
                            .when(cropping, |frame| frame.child(gpui_kit::canvas(
                                move |rect, _, _| bounds.set(Some(rect)),
                                |_, _, _, _| {},
                            ).absolute().inset_0()))
                            .children(preview.map(|area| {
                                let x = |n| display_w * (n as f32 / nw as f32);
                                let y = |n| display_h * (n as f32 / nh as f32);
                                let (l, t, r, b) = (x(area.left), y(area.top), x(area.right), y(area.bottom));
                                let mask = |x: f32, y: f32, w: f32, h: f32| {
                                    div().absolute().left(px(x)).top(px(y)).w(px(w)).h(px(h)).bg(rgba(0x090A0CA8))
                                };
                                div().absolute().inset_0()
                                    .child(mask(0.0, 0.0, display_w, t))
                                    .child(mask(0.0, b, display_w, display_h - b))
                                    .child(mask(0.0, t, l, b - t))
                                    .child(mask(r, t, display_w - r, b - t))
                                    .child(div().absolute().left(px(l)).top(px(t))
                                        .w(px(r - l)).h(px(b - t)).border_1().border_color(palette.accent))
                            })),
                    ),
            )
            // Top bar: dimensions/index on the left, close button on the right
            .child(
                div()
                    .absolute()
                    .top(px(12.0))
                    .left(px(14.0))
                    .right(px(14.0))
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex()
                            .min_w(px(0.0))
                            .flex_1()
                            .items_center()
                            .gap(px(6.0))
                            .children(meta.map(|text| {
                                div()
                                    .h(px(28.0))
                                    .px(px(10.0))
                                    .rounded(px(8.0))
                                    .border_1()
                                    .border_color(bar_border)
                                    .bg(bar_bg)
                                    .shadow_sm()
                                    .flex()
                                    .items_center()
                                    .font(theme::mono())
                                    .text_size(px(11.5))
                                    .text_color(palette.muted)
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation()
                                    })
                                    .child(text)
                            }))
                            .children(status.map(|text| {
                                div()
                                    .h(px(28.0))
                                    .px(px(10.0))
                                    .rounded(px(8.0))
                                    .bg(palette.accent)
                                    .shadow_sm()
                                    .flex()
                                    .items_center()
                                    .text_size(px(11.5))
                                    .text_color(gpui_kit::rgb(0xFFFFFF))
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation()
                                    })
                                    .child(text)
                            })),
                    )
                    .child(
                        div().id("lb-crop").h(px(30.0)).px(px(9.0)).rounded(px(8.0)).flex_none()
                            .border_1().border_color(bar_border).bg(bar_bg).shadow_sm()
                            .flex().items_center().cursor_pointer()
                            .text_size(px(12.0)).text_color(palette.ink)
                            .hover(move |style| style.bg(palette.selected))
                            .child(if cropping { "取消" } else { "裁区" })
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                if let Some(lb) = access(this).as_mut() {
                                    lb.toggle_crop();
                                    cx.notify();
                                }
                            })),
                    )
                    .child(
                        div()
                            .id("lb-close")
                            .size(px(30.0))
                            .rounded(px(8.0))
                            .border_1()
                            .border_color(bar_border)
                            .bg(bar_bg)
                            .shadow_sm()
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(move |style| style.bg(palette.selected))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(move |this, _, window, cx| {
                                on_action(this, LightboxAction::Close, window, cx);
                            }))
                            .child(
                                svg()
                                    .path("icons/x.svg")
                                    .size(px(15.0))
                                    .text_color(palette.ink),
                            ),
                    ),
            )
            // Left / Right gallery arrows when there are multiple images
            .when(multi && !cropping, |overlay| {
                let arrow_top = (stage_center_y - 17.0).max(52.0);
                overlay
                    .child(
                        div()
                            .absolute()
                            .left(px(12.0))
                            .top(px(arrow_top))
                            .child(nav_button("lb-prev", "icons/chevron-left.svg").on_click(
                                cx.listener(move |this, _, _, cx| {
                                    if let Some(lb) = access(this).as_mut() {
                                        lb.prev();
                                        cx.notify();
                                    }
                                }),
                            )),
                    )
                    .child(
                        div()
                            .absolute()
                            .right(px(12.0))
                            .top(px(arrow_top))
                            .child(nav_button("lb-next", "icons/chevron-right.svg").on_click(
                                cx.listener(move |this, _, _, cx| {
                                    if let Some(lb) = access(this).as_mut() {
                                        lb.next();
                                        cx.notify();
                                    }
                                }),
                            )),
                    )
            })
            // Bottom centered floating pill toolbar
            .child(
                div()
                    .absolute()
                    .bottom(px(16.0))
                    .left_0()
                    .right_0()
                    .flex()
                    .justify_center()
                    .child(toolbar),
            ),
    )
}

fn is_dark_palette(palette: Palette) -> bool {
    palette.surface.r < 0.5
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_png(w: u32, h: u32) -> Vec<u8> {
        let img = ::image::RgbaImage::new(w, h);
        let mut out = Vec::new();
        ::image::DynamicImage::ImageRgba8(img)
            .write_to(&mut Cursor::new(&mut out), ::image::ImageFormat::Png)
            .unwrap();
        out
    }

    fn sample_jpeg(w: u32, h: u32) -> Vec<u8> {
        let img = ::image::RgbImage::new(w, h);
        let mut out = Vec::new();
        ::image::DynamicImage::ImageRgb8(img)
            .write_to(&mut Cursor::new(&mut out), ::image::ImageFormat::Jpeg)
            .unwrap();
        out
    }

    fn sample_bmp(w: u32, h: u32) -> Vec<u8> {
        let img = ::image::RgbaImage::new(w, h);
        let mut out = Vec::new();
        ::image::DynamicImage::ImageRgba8(img)
            .write_to(&mut Cursor::new(&mut out), ::image::ImageFormat::Bmp)
            .unwrap();
        out
    }

    #[test]
    fn natural_dimensions_reads_png_jpeg_bmp_and_gif() {
        assert_eq!(natural_dimensions(&sample_png(320, 180)), Some((320, 180)));
        assert_eq!(natural_dimensions(&sample_jpeg(100, 240)), Some((100, 240)));
        assert_eq!(natural_dimensions(&sample_bmp(64, 48)), Some((64, 48)));
        // Minimal GIF89a header with width=400 (0x0190), height=250 (0x00FA).
        let gif = b"GIF89a\x90\x01\xFA\x00\x00\x00\x00";
        assert_eq!(natural_dimensions(gif), Some((400, 250)));
        assert_eq!(natural_dimensions(b"not an image"), None);
    }

    #[test]
    fn dib_to_bmp_prepends_valid_file_header_and_decodes() {
        let full_bmp = sample_bmp(48, 32);
        let raw_dib = &full_bmp[14..];
        let rebuilt = dib_to_bmp(raw_dib).expect("valid DIB wraps into BMP");
        assert!(rebuilt.starts_with(b"BM"));
        assert_eq!(natural_dimensions(&rebuilt), Some((48, 32)));
        assert!(::image::load_from_memory(&rebuilt).is_ok());
        // Already-valid BMP passes through intact.
        assert_eq!(dib_to_bmp(&full_bmp).as_deref(), Some(full_bmp.as_slice()));
        assert!(dib_to_bmp(&[0u8; 12]).is_none());
    }

    #[test]
    fn fit_size_preserves_exact_aspect_ratio_without_upscaling() {
        // Landscape 16:9 inside 320x240 -> 320x180 (exact 16:9).
        let (w, h) = fit_size((1920, 1080), 320.0, 240.0, false);
        assert!((w - 320.0).abs() < 0.01);
        assert!((h - 180.0).abs() < 0.01);

        // Portrait 9:16 inside 320x240 -> 135x240 (exact 9:16).
        let (w, h) = fit_size((1080, 1920), 320.0, 240.0, false);
        assert!((w - 135.0).abs() < 0.01);
        assert!((h - 240.0).abs() < 0.01);

        // Small capture 120x80 stays crisp 1:1 when upscale=false.
        assert_eq!(fit_size((120, 80), 320.0, 240.0, false), (120.0, 80.0));

        // Ultra-wide 2000x100 keeps exact 20:1 ratio without cropping.
        let (w, h) = fit_size((2000, 100), 320.0, 240.0, false);
        assert!((w - 320.0).abs() < 0.01);
        assert!((h - 16.0).abs() < 0.01);
    }

    #[test]
    fn card_and_chip_geometry_never_crop() {
        // Normal landscape hugs frame 1:1 with zero dead padding.
        let (fw, fh, iw, ih) = card_geometry((1600, 900), 320.0, 240.0, 48.0, 44.0);
        assert_eq!((fw, fh), (iw, ih));
        assert!((fw - 320.0).abs() < 0.01);
        assert!((fh - 180.0).abs() < 0.01);

        // Extreme thin sliver keeps exact ratio while guaranteeing clickable target height.
        let (fw, fh, iw, ih) = card_geometry((2000, 60), 320.0, 240.0, 48.0, 44.0);
        assert!((fw - 320.0).abs() < 0.01);
        assert!((fh - 44.0).abs() < 0.01);
        assert!((iw - 320.0).abs() < 0.01);
        assert!((ih - 9.6).abs() < 0.1);

        // Attachment chip scales width to match aspect ratio cleanly.
        let (cw, ch, iw, ih) = chip_geometry((1600, 900), 56.0, 42.0, 112.0);
        assert!((ch - 56.0).abs() < 0.01);
        assert!((cw - 99.55).abs() < 0.2);
        assert!((iw - cw).abs() < 0.01);
        assert!((ih - ch).abs() < 0.01);
    }

    #[test]
    fn crop_matches_source_pixels_at_zoom_limits_and_inset_origins() {
        let source = (1600, 900);
        let stage = (800.0, 600.0);
        let scaled = (3200.0, 1800.0);
        let middle = Region::visible(source, scaled, stage, (0.0, 0.0)).unwrap();
        assert_eq!(middle, Region { left: 600, top: 300, right: 1000, bottom: 600 });
        let corner = Region::visible(source, scaled, stage, (-9999.0, 9999.0)).unwrap();
        assert_eq!(corner, Region { left: 1200, top: 0, right: 1600, bottom: 300 });
        let full = Region::visible(source, (800.0, 450.0), stage, (0.0, 0.0)).unwrap();
        assert_eq!(full, Region { left: 0, top: 0, right: 1600, bottom: 900 });
        assert!(Region::visible((0, 1), (1.0, 1.0), stage, (0.0, 0.0)).is_none());

        // The settings view and chat have different origins. The frame can
        // also be shifted by fractional logical pixels on mixed-DPI displays.
        let frame = gpui_kit::Bounds::new(
            gpui_kit::point(px(150.25), px(44.5)),
            gpui_kit::size(px(800.0), px(450.0)),
        );
        assert_eq!(full.pixel((150.75, 46.0), frame, source), (1, 3));
        assert_eq!(full.pixel((1000.0, -200.0), frame, source), (1599, 0));
        assert_eq!(Region::between((4, 3), (1, 2)), Region { left: 1, top: 2, right: 5, bottom: 4 });
    }

    #[test]
    fn crop_keeps_bgra_alpha_and_excludes_other_pixels() {
        let bgra = [1, 2, 3, 4, 5, 6, 7, 8, 10, 20, 30, 40, 50, 60, 70, 80];
        let strip = Region::between((1, 0), (1, 1));
        assert_eq!(strip.pixels(&bgra, (2, 2)).unwrap().as_raw(), &[7, 6, 5, 8, 70, 60, 50, 80]);
        let single = Region::between((1, 1), (1, 1));
        assert_eq!(single.pixels(&bgra, (2, 2)).unwrap().dimensions(), (1, 1));
        assert!(single.pixels(&bgra[..15], (2, 2)).is_err());
        assert!(Region::between((0, 0), (2, 1)).pixels(&bgra, (2, 2)).is_err());
    }

    #[test]
    fn crop_cancel_and_navigation_never_reuse_a_pending_copy() {
        let media = MediaImage::from_bytes(sample_png(60, 40)).unwrap();
        let item = LightboxItem { media, editable: false };
        let mut lb = Lightbox::open(vec![item.clone(), item], 0).unwrap();
        let stage = (30.0, 20.0);
        lb.toggle_crop();
        lb.select_pixel((4, 4));
        lb.select_pixel((10, 8));
        lb.end_drag();
        assert_eq!(lb.selection(stage), Some(Region::between((4, 4), (10, 8))));
        lb.crop.as_mut().unwrap().pending = Some(Arc::new(()));
        lb.zoom_in(stage);
        assert!(lb.crop.as_ref().unwrap().pending.is_none());
        // Zoom takes the left edge of the selection out of view, so a larger
        // visible area cannot replace it without another user choice.
        assert!(lb.selection(stage).is_none());
        lb.reset_view();
        assert_eq!(lb.selection(stage), Some(Region::between((4, 4), (10, 8))));
        assert_eq!(lb.handle_key("c", true, stage), KeyOutcome::Copy);
        assert_eq!(lb.handle_key("escape", false, stage), KeyOutcome::Handled);
        assert!(lb.crop.is_none());
        lb.toggle_crop();
        lb.next();
        assert!(lb.crop.is_none());
        assert_eq!(lb.handle_key("escape", false, stage), KeyOutcome::Close);
    }

    #[test]
    fn lightbox_navigation_zoom_pan_and_keys() {
        let m1 = MediaImage::from_bytes(sample_png(1600, 900)).unwrap();
        let m2 = MediaImage::from_bytes(sample_png(300, 300)).unwrap();
        let mut lb = Lightbox::open(
            vec![
                LightboxItem { media: m1, editable: false },
                LightboxItem { media: m2, editable: true },
            ],
            0,
        )
        .unwrap();
        let stage = (800.0, 600.0);

        // Initial fit scales 1600x900 to 800x450 (0.5x).
        assert!((lb.fit_scale(stage) - 0.5).abs() < 0.001);
        assert!(!lb.can_pan(stage));

        // Double-click from <0.85x fit jumps to 100% actual pixels (1600x900), enabling pan.
        lb.toggle_double_click(stage);
        assert_eq!(lb.zoom, ZoomMode::Scale(1.0));
        assert!(lb.can_pan(stage));

        // Pan clamps inside half-overflow bounds: max_x = (1600-800)/2 = 400, max_y = (900-600)/2 = 150.
        lb.start_drag((0.0, 0.0), stage);
        lb.update_drag((999.0, -999.0), stage);
        assert_eq!(lb.pan, (400.0, -150.0));
        lb.end_drag();
        assert!(!lb.consume_backdrop_click());
        assert!(lb.consume_backdrop_click());
        // Releasing a drag inside the image clears `just_dragged` so the next backdrop click works.
        lb.start_drag((0.0, 0.0), stage);
        lb.update_drag((12.0, 12.0), stage);
        lb.end_drag();
        lb.clear_dragged();
        assert!(lb.consume_backdrop_click());

        // Switching image resets zoom & pan; small 300x300 stays at 1.0x in Fit, double-click -> 2.0x.
        assert_eq!(lb.handle_key("right", false, stage), KeyOutcome::Handled);
        assert_eq!(lb.index, 1);
        assert_eq!(lb.zoom, ZoomMode::Fit);
        assert_eq!(lb.pan, (0.0, 0.0));
        assert!((lb.fit_scale(stage) - 1.0).abs() < 0.001);
        lb.toggle_double_click(stage);
        assert_eq!(lb.zoom, ZoomMode::Scale(2.0));

        // Keyboard shortcuts work as expected.
        assert_eq!(lb.handle_key("0", false, stage), KeyOutcome::Handled);
        assert_eq!(lb.zoom, ZoomMode::Fit);
        assert_eq!(lb.handle_key("c", true, stage), KeyOutcome::Copy);
        assert_eq!(lb.handle_key("escape", false, stage), KeyOutcome::Close);
    }
}
