//! The history page of the settings window: saved conversations on the
//! left, the chosen one on the right, to read, continue or delete.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::text::TextViewState;
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    AnyWindowHandle, AppContext, Context, Entity, FontWeight, InteractiveElement, IntoElement,
    ParentElement, Render, StatefulInteractiveElement, Styled, Subscription, Window, div, px,
    relative, svg,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::Foundation::HWND;

use myuri_core::history::{self, Conversation, Summary};

use crate::events::{self, UiMsg};
use crate::images;
use crate::imageview::{self, KeyOutcome, Lightbox, LightboxAction, LightboxItem, MediaImage};
use crate::theme::{self, Palette};
use crate::win;

fn allowed(name: &str, dir: &std::path::Path, exts: &[&str]) -> bool {
    let path = std::path::Path::new(name);
    dir.is_absolute() && path.parent() == Some(dir)
        && path.file_name().and_then(|s| s.to_str()).is_some_and(|s| !s.contains(':'))
        && path.extension().and_then(|s| s.to_str()).is_some_and(|s| exts.contains(&s))
        && path.symlink_metadata().is_ok_and(|m| m.is_file() && !m.is_symlink())
}

const IMAGE_EXTENSIONS: &[&str] = &["png", "webp", "jpg", "jpeg", "gif", "bmp"];
const AUDIO_EXTENSIONS: &[&str] = &["wav", "mp3"];

/// Paths from a restored bundle cannot be trusted as shell targets.
pub(crate) fn restrict_media(conversation: &mut Conversation) {
    let image_dir = images::folder();
    let audio_dir = crate::speech::folder();
    for entry in &mut conversation.messages {
        entry.shots.retain(|path| allowed(path, &image_dir, IMAGE_EXTENSIONS));
        if entry.audio.as_ref().is_some_and(|a| !allowed(&a.path, &audio_dir, AUDIO_EXTENSIONS)) {
            entry.audio = None;
        }
    }
}

/// Build case-folded keys once, off the UI thread. Scrolling only looks up
/// visible rows. An empty query uses the original ordering without a second list.
#[derive(Default)]
struct Summaries {
    rows: Vec<Summary>,
    searchable: Vec<String>,
    query: String,
    matches: Option<Vec<usize>>,
}

impl Summaries {
    fn new(rows: Vec<Summary>) -> Self {
        let searchable = rows.iter().map(|s| {
            format!("{}\0{}\0{}", s.title, s.assistant, s.model).to_lowercase()
        }).collect();
        Self { rows, searchable, ..Default::default() }
    }

    fn filter(&mut self, query: &str) {
        let query = query.trim().to_lowercase();
        if self.query == query { return; }
        self.matches = (!query.is_empty()).then(|| self.searchable.iter().enumerate()
            .filter_map(|(i, key)| key.contains(&query).then_some(i)).collect());
        self.query = query;
    }

    fn count(&self) -> usize {
        self.matches.as_ref().map_or(self.rows.len(), Vec::len)
    }

    fn get(&self, row: usize) -> Option<&Summary> {
        let index = match &self.matches {
            Some(items) => *items.get(row)?,
            None => row,
        };
        self.rows.get(index)
    }

    fn remove(&mut self, id: &str) {
        if let Some(row) = self.rows.iter().position(|item| item.id == id) {
            self.rows.remove(row);
            self.searchable.remove(row);
            if let Some(matches) = &mut self.matches {
                matches.retain(|index| *index != row);
                for index in matches.iter_mut().filter(|i| **i > row) { *index -= 1; }
            }
        }
    }
}

struct EntryMedia {
    pictures: Vec<Option<MediaImage>>,
    shots: Vec<Option<MediaImage>>,
    audio_allowed: bool,
}

impl EntryMedia {
    fn decode(entry: &history::Entry) -> Self {
        Self {
            pictures: entry.pictures.iter().map(|(mime,data)| MediaImage::from_base64(mime,data)).collect(),
            shots: entry.shots.iter().map(|path| {
                if !allowed(path, &images::folder(), IMAGE_EXTENSIONS) { return None; }
                let path = PathBuf::from(path);
                let bytes = myuri_core::backup::read_bounded(&path, myuri_core::backup::MAX_ARCHIVE).ok()?;
                MediaImage::from_saved_bytes(bytes, path)
            }).collect(),
            audio_allowed: entry.audio.as_ref().is_some_and(|a| allowed(&a.path, &crate::speech::folder(), AUDIO_EXTENSIONS)),
        }
    }
}

enum MediaRow {
    Empty,
    Unloaded,
    Loading,
    Ready(EntryMedia),
}

impl MediaRow {
    fn for_entry(entry: &history::Entry) -> Self {
        if entry.pictures.is_empty() && entry.shots.is_empty() && entry.audio.is_none() { Self::Empty } else { Self::Unloaded }
    }
    fn request(&mut self) -> bool {
        if !matches!(self, Self::Unloaded) { return false; }
        *self = Self::Loading;
        true
    }
    fn decoded(&self) -> Option<&EntryMedia> {
        if let Self::Ready(entry) = self { Some(entry) } else { None }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HistorySlot {
    Picture(usize, usize),
    Shot(usize, usize),
}

pub struct HistoryView {
    dir: PathBuf,
    palette: Palette,
    summaries: Summaries,
    loaded: bool,
    pending: bool,
    generation: u64,
    notice: Option<String>,
    open: Option<Arc<Conversation>>,
    /// Replies of the open conversation, rendered as Markdown.
    replies: Vec<Option<Entity<TextViewState>>>,
    transcript_list: gpui_kit::ListState,
    /// Decoded media headers parallel to `open.messages`, cached per selection.
    media: Vec<MediaRow>,
    gallery: Vec<HistorySlot>,
    lightbox: Option<Lightbox>,
    search: Entity<InputState>,
    /// The delete button was pressed once.
    confirm: bool,
    _subscriptions: Vec<Subscription>,
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default()
}

fn window_hwnd(window: &Window) -> HWND {
    match HasWindowHandle::window_handle(window).map(|handle| handle.as_raw()) {
        Ok(RawWindowHandle::Win32(handle)) => HWND(handle.hwnd.get() as _),
        _ => HWND::default(),
    }
}

/// HistoryView sits right of Settings' 150px nav and below its 44px titlebar.
fn lightbox_viewport(window: &Window) -> (f32, f32) {
    let vp = window.viewport_size();
    (
        (f32::from(vp.width) - 150.0).max(320.0),
        (f32::from(vp.height) - 44.0).max(260.0),
    )
}

impl HistoryView {
    pub fn set_palette(&mut self, palette: Palette, cx: &mut Context<Self>) {
        self.palette = palette;
        cx.notify();
    }

    pub fn close_lightbox(&mut self, cx: &mut Context<Self>) {
        if self.lightbox.take().is_some() {
            cx.notify();
        }
    }

    pub fn new(dir: PathBuf, palette: Palette, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("搜索"));
        let handle: AnyWindowHandle = Window::window_handle(window);
        let weak = cx.weak_entity();
        let subscriptions = vec![
            cx.subscribe_in(&search, window, |this, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    this.summaries.filter(&this.search.read(cx).value());
                    cx.notify();
                }
            }),
            cx.intercept_keystrokes(move |event, window, cx| {
                if Window::window_handle(window) != handle {
                    return;
                }
                let Some(view) = weak.upgrade() else { return };
                let keystroke = &event.keystroke;
                let ctrl = keystroke.modifiers.control
                    && keystroke.modifiers.number_of_modifiers() == 1;
                let plain = !keystroke.modifiers.modified();
                if !plain && !ctrl {
                    return;
                }
                let stage = Lightbox::stage_size(lightbox_viewport(window));
                view.update(cx, |this, cx| {
                    let Some(lb) = this.lightbox.as_mut() else {
                        return;
                    };
                    match lb.handle_key(keystroke.key.as_str(), ctrl, stage) {
                        KeyOutcome::Close => {
                            this.lightbox = None;
                            cx.stop_propagation();
                            cx.notify();
                        }
                        KeyOutcome::Copy => {
                            this.lightbox_copy(window, cx);
                            cx.stop_propagation();
                        }
                        KeyOutcome::Handled => {
                            cx.stop_propagation();
                            cx.notify();
                        }
                        KeyOutcome::Ignored => {
                            if plain {
                                cx.stop_propagation();
                            }
                        }
                    }
                });
            }),
        ];
        Self {
            loaded: false,
            pending: false,
            generation: 0,
            notice: None,
            dir,
            palette,
            summaries: Summaries::default(),
            open: None,
            replies: Vec::new(),
            transcript_list: gpui_kit::ListState::new(0, gpui_kit::ListAlignment::Top, px(160.0)),
            media: Vec::new(),
            gallery: Vec::new(),
            lightbox: None,
            search,
            confirm: false,
            _subscriptions: subscriptions,
        }
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.loaded = true;
        self.pending = true;
        self.notice = None;
        self.generation += 1;
        let generation = self.generation;
        let dir = self.dir.clone();
        cx.spawn(async move |this, cx| {
            let summaries = cx.background_executor().spawn(async move {
                crate::window::flush_history();
                Summaries::new(history::list(&dir))
            }).await;
            let _ = this.update(cx, |this, cx| {
                if this.generation != generation { return; }
                this.pending = false;
                this.summaries = summaries;
                this.summaries.filter(&this.search.read(cx).value());
                let next = this.open.as_ref().map(|c| c.id.clone())
                    .filter(|id| this.summaries.rows.iter().any(|summary| &summary.id == id));
                if let Some(id) = next {
                    this.select(&id, cx);
                } else {
                    this.open = None;
                    this.replies.clear();
                    this.media.clear();
                    this.lightbox = None;
                }
                cx.notify();
            });
        }).detach();
        cx.notify();
    }

    fn select(&mut self, id: &str, cx: &mut Context<Self>) {
        self.confirm = false;
        self.lightbox = None;
        self.gallery.clear();
        self.notice = None;
        self.pending = true;
        self.generation += 1;
        let generation = self.generation;
        self.open = None;
        self.media.clear();
        self.replies.clear();
        let (dir, id) = (self.dir.clone(), id.to_string());
        cx.spawn(async move |this, cx| {
            let loaded = cx.background_executor().spawn(async move {
                let conversation = history::load(&dir, &id)?;
                let media = conversation.messages.iter().map(MediaRow::for_entry).collect::<Vec<_>>();
                Some((Arc::new(conversation), media))
            }).await;
            let _ = this.update(cx, |this, cx| {
                if this.generation != generation { return; }
                this.pending = false;
                if let Some((conversation, media)) = loaded {
                    this.replies = vec![None; conversation.messages.len()];
                    this.transcript_list.reset(conversation.messages.len());
                    this.open = Some(conversation);
                    this.media = media;
                } else {
                    this.notice = Some("这段对话已移除或文件无法读取".into());
                }
                cx.notify();
            });
        }).detach();
        cx.notify();
    }

    fn delete(&mut self, cx: &mut Context<Self>) {
        if self.pending { return; }
        let Some(id) = self.open.as_ref().map(|conversation| conversation.id.clone()) else { return };
        if !std::mem::replace(&mut self.confirm, true) { return cx.notify(); }
        self.pending = true;
        self.confirm = false;
        self.generation += 1;
        let generation = self.generation;
        let response = crate::window::delete_history(self.dir.clone(), id.clone());
        cx.spawn(async move |this, cx| {
            let result = response.recv().await;
            let _ = this.update(cx, |this, cx| {
                if this.generation == generation { this.pending = false; }
                match result {
                    Ok(Ok(())) => {
                        this.summaries.remove(&id);
                        if this.open.as_ref().is_some_and(|saved| saved.id == id) {
                            this.open = None;
                            this.media.clear();
                            this.replies.clear();
                            this.lightbox = None;
                        }
                    }
                    Ok(Err(reason)) => this.notice = Some(format!("删除失败，{reason}")),
                    Err(_) => this.notice = Some("没有收到删除结果".into()),
                }
                cx.notify();
            });
        }).detach();
        cx.notify();
    }

    fn ensure_media(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(open) = &self.open else { return };
        if !self.media.get_mut(index).is_some_and(MediaRow::request) { return; }
        let source = Arc::downgrade(open);
        cx.spawn(async move |this, cx| {
            let worker = source.clone();
            let decoded = cx.background_executor().spawn(async move {
                let open = worker.upgrade()?;
                Some(EntryMedia::decode(open.messages.get(index)?))
            }).await;
            let Some(decoded) = decoded else { return };
            let _ = this.update(cx, |this, cx| {
                let Some(open) = &this.open else { return };
                if !source.ptr_eq(&Arc::downgrade(open)) { return; }
                this.media[index] = MediaRow::Ready(decoded);
                this.transcript_list.remeasure_items(index..index+1);
                if let Some(target) = this.gallery_target() { this.show_gallery(target); }
                cx.notify();
            });
        }).detach();
    }

    fn gallery_target(&self) -> Option<HistorySlot> {
        self.gallery.get(self.lightbox.as_ref()?.index).copied()
    }

    fn open_lightbox(&mut self, target: HistorySlot, cx: &mut Context<Self>) {
        self.show_gallery(target);
        cx.notify();
    }

    fn show_gallery(&mut self, target: HistorySlot) {
        let mut items = Vec::new();
        self.gallery.clear();
        for (msg_idx, row) in self.media.iter().enumerate() {
            let Some(entry) = row.decoded() else { continue };
            for (slots, kind) in [(&entry.pictures, HistorySlot::Picture as fn(usize, usize) -> HistorySlot),
                                  (&entry.shots, HistorySlot::Shot)] {
                for (index, image) in slots.iter().enumerate() {
                    if let Some(media) = image {
                        self.gallery.push(kind(msg_idx, index));
                        items.push(LightboxItem { media: media.clone(), editable: false });
                    }
                }
            }
        }
        let Some(index) = self.gallery.iter().position(|slot| *slot == target) else { return };
        if let Some(lightbox) = &mut self.lightbox {
            // A neighbouring image finished loading. Preserve the current zoom and pan.
            lightbox.items = items;
            lightbox.index = index;
        } else {
            self.lightbox = Lightbox::open(items, index);
        }
    }

    fn warm_neighbours(&mut self, cx: &mut Context<Self>) {
        let Some(HistorySlot::Picture(at, _) | HistorySlot::Shot(at, _)) = self.gallery_target() else { return };
        let adjacent = |index: &usize| match self.media.get(*index) {
            Some(MediaRow::Empty) | None => false,
            Some(MediaRow::Ready(entry)) => entry.pictures.iter().chain(&entry.shots).any(Option::is_some),
            _ => true,
        };
        let before = (0..at).rev().find(adjacent);
        let after = (at+1..self.media.len()).find(adjacent);
        for index in [before, after].into_iter().flatten() {
            self.ensure_media(index, cx);
        }
    }

    fn lightbox_copy(&mut self, window: &Window, cx: &mut Context<Self>) {
        let Some(lb) = self.lightbox.as_mut() else {
            return;
        };
        let Some(item) = lb.current() else { return };
        if !crate::clipboard::write_image(window_hwnd(window), item.media.bytes()) {
            return;
        }
        lb.copied = true;
        lb.copied_generation = lb.copied_generation.wrapping_add(1);
        let generation = lb.copied_generation;
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(1400))
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(lb) = this.lightbox.as_mut()
                    && lb.copied_generation == generation
                {
                    lb.copied = false;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn lightbox_save(&mut self, cx: &mut Context<Self>) {
        let Some(lb) = self.lightbox.as_mut() else {
            return;
        };
        let Some(item) = lb.items.get_mut(lb.index) else {
            return;
        };
        let label = match images::save(&images::folder(), item.media.bytes(), 0) {
            Ok(path) => {
                item.media.path = Some(path);
                "已保存到图片文件夹".to_string()
            }
            Err(reason) => format!("保存失败：{reason}"),
        };
        lb.status = Some(label);
        lb.status_generation = lb.status_generation.wrapping_add(1);
        let generation = lb.status_generation;
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(2200))
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(lb) = this.lightbox.as_mut()
                    && lb.status_generation == generation
                {
                    lb.status = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn handle_lightbox_action(
        &mut self,
        action: LightboxAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            LightboxAction::Close => {
                self.lightbox = None;
                cx.notify();
            }
            LightboxAction::Copy => self.lightbox_copy(window, cx),
            LightboxAction::Save => self.lightbox_save(cx),
            LightboxAction::Reveal(path) => win::shell_select(&path),
            LightboxAction::OpenExternal(path) => win::shell_open(&path),
            LightboxAction::EditReference(_) => {}
        }
    }

    fn list(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let palette = self.palette;
        let now = now();
        let count = self.summaries.count();
        let rows = cx.processor(move |this: &mut Self, range: std::ops::Range<usize>, _, cx| {
            let chosen = this.open.as_ref().map(|c| c.id.as_str());
            range.filter_map(|index| {
                let summary = this.summaries.get(index)?;
                let id = summary.id.clone();
                let open = chosen == Some(summary.id.as_str());
                Some(div()
                    .id(("conversation", index))
                    .flex_none()
                    .px(px(9.0))
                    .py(px(7.0))
                    .rounded(px(8.0))
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .cursor_pointer()
                    .when(open, |row| row.bg(palette.selected))
                    .hover(move |style| style.bg(palette.selected))
                    .child(div().truncate().child(summary.title.clone()))
                    .child(
                        div()
                            .truncate()
                            .text_size(px(11.0))
                            .text_color(palette.faint)
                            .child(format!("{} · {}", summary.assistant, history::ago(now, summary.updated))),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| this.select(&id, cx))))
            }).collect::<Vec<_>>()
        });
        let bar = div().flex_none().p(px(6.0)).pb(px(2.0)).child(
            div()
                .h(px(30.0))
                .rounded(px(8.0))
                .bg(palette.raised)
                .border_1()
                .border_color(palette.hairline)
                .flex()
                .items_center()
                .pl(px(8.0))
                .child(svg().path("icons/search.svg").size(px(13.0)).flex_none().text_color(palette.faint))
                .child(div().flex_1().min_w(px(0.0)).text_size(px(12.5)).child(Input::new(&self.search).appearance(false))),
        );
        div()
            .w(px(250.0))
            .flex_none()
            .h_full()
            .border_l_1()
            .border_r_1()
            .border_color(palette.hairline)
            .flex()
            .flex_col()
            .child(bar)
            .children(self.notice.clone().map(|notice| div().p(px(7.0)).text_color(palette.muted).child(notice)))
            .child(gpui_kit::uniform_list("conversations", count, rows).p(px(6.0)).flex_1().h_full())
    }

    fn transcript(
        &self,
        conversation: &Conversation,
        pane_width: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let palette = self.palette;
        let button = |id: &'static str, label: &'static str, primary: bool| {
            div()
                .id(id)
                .h(px(30.0))
                .flex_none()
                .px(px(13.0))
                .rounded(px(8.0))
                .flex()
                .items_center()
                .cursor_pointer()
                .text_size(px(12.5))
                .font_weight(FontWeight::MEDIUM)
                .when(primary, |button| button.bg(palette.primary).text_color(palette.primary_ink))
                .when(!primary, |button| button.text_color(palette.muted).border_1().border_color(palette.hairline))
                .hover(|style| style.opacity(0.88))
                .child(label)
        };
        let id = conversation.id.clone();
        let meta = format_meta(
            &conversation.assistant,
            &conversation.model,
            conversation.messages.len(),
        );
        let head = div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(8.0))
            .pb(px(12.0))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(div().truncate().font(theme::serif()).text_size(px(19.0)).child(conversation.title()))
                    .child(div().truncate().text_size(px(11.5)).text_color(palette.faint).child(meta)),
            )
            .child(
                button("delete-conversation", if self.confirm { "确认仅删记录" } else { "删除记录" }, false)
                    .on_click(cx.listener(|this, _, _, cx| this.delete(cx))),
            )
            .child(button("resume", "继续对话", true).on_click(move |_, _, _| {
                events::post(UiMsg::Resume(id.clone()));
            }));

        let single_user_w = ((pane_width - 52.0) * 0.72).clamp(180.0, 320.0);
        let grid_user_w = ((pane_width - 52.0) * 0.36).clamp(110.0, 176.0);
        let shot_max_w = (pane_width - 52.0).clamp(200.0, 380.0);

        let messages = cx.processor(move |this: &mut Self, msg_idx: usize, _, cx| {
            this.ensure_media(msg_idx, cx);
            let Some(entry) = this.open.as_ref().and_then(|c| c.messages.get(msg_idx)) else {
                return div().into_any_element();
            };
            if entry.role == "assistant" && !entry.text.is_empty() && this.replies[msg_idx].is_none() {
                this.replies[msg_idx] = Some(cx.new(|cx| TextViewState::markdown(&entry.text, cx)));
            }
            let reply = this.replies[msg_idx].as_ref();
            let entry_media = this.media.get(msg_idx).and_then(MediaRow::decoded);
            let row = if entry.role == "user" {
                let pic_count = entry.pictures.len();
                let pictures_el = (pic_count > 0).then(|| {
                    let multi = pic_count > 1;
                    let (max_w, max_h) = if multi {
                        (grid_user_w, 160.0)
                    } else {
                        (single_user_w, 260.0)
                    };
                    let cards = (0..pic_count).map(|pic_idx| {
                        let media = entry_media
                            .and_then(|m| m.pictures.get(pic_idx))
                            .and_then(|m| m.as_ref());
                        match media {
                            Some(media) => imageview::image_card(
                                ("hist-pic", msg_idx * 131 + pic_idx),
                                format!("hist-pic-{msg_idx}-{pic_idx}"),
                                media,
                                max_w,
                                max_h,
                                12.0,
                                palette,
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.open_lightbox(HistorySlot::Picture(msg_idx, pic_idx), cx);
                            }))
                            .into_any_element(),
                            None => div()
                                .px(px(11.0))
                                .py(px(7.0))
                                .rounded(px(10.0))
                                .border_1()
                                .border_color(palette.hairline)
                                .bg(palette.raised)
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .text_size(px(12.5))
                                .text_color(palette.muted)
                                .child(
                                    svg()
                                        .path("icons/image.svg")
                                        .size(px(14.0))
                                        .text_color(palette.faint),
                                )
                                .child(if entry_media.is_none() { "正在读取图片…" } else { "图片不可用" })
                                .into_any_element(),
                        }
                    });
                    div()
                        .flex()
                        .flex_wrap()
                        .justify_end()
                        .items_end()
                        .gap(px(6.0))
                        .children(cards)
                });
                let bubble = (!entry.text.is_empty()).then(|| {
                    div()
                        .max_w(relative(0.86))
                        .px(px(13.0))
                        .py(px(9.0))
                        .rounded(px(14.0))
                        .bg(palette.selected)
                        .line_height(relative(1.55))
                        .child(entry.text.clone())
                });
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .items_end()
                    .gap(px(6.0))
                    .children(pictures_el)
                    .children(bubble)
                    .children(entry.receipt.as_ref().filter(|r| r.status != history::Status::Complete)
                        .map(|r| div().text_size(px(11.5)).text_color(palette.muted).child(r.status.label())))
                    .children(entry.receipt.as_ref().filter(|r| !r.instruction.is_empty()).map(|r| div().child(r.instruction.clone())))
            } else {
                let shots_el = (!entry.shots.is_empty()).then(|| {
                    let cards = entry.shots.iter().enumerate().map(|(shot_idx, _)| {
                        let media = entry_media
                            .and_then(|m| m.shots.get(shot_idx))
                            .and_then(|m| m.as_ref());
                        match media {
                            Some(media) => imageview::image_card(
                                ("hist-shot", msg_idx * 131 + shot_idx),
                                format!("hist-shot-{msg_idx}-{shot_idx}"),
                                media,
                                shot_max_w,
                                300.0,
                                12.0,
                                palette,
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.open_lightbox(HistorySlot::Shot(msg_idx, shot_idx), cx);
                            }))
                            .into_any_element(),
                            None => div()
                                .font(theme::sans())
                                .text_size(px(12.0))
                                .text_color(palette.muted)
                                .child(if entry_media.is_none() { "正在读取图片…" } else { "原图不可用" })
                                .into_any_element(),
                        }
                    });
                    div()
                        .flex()
                        .flex_col()
                        .items_start()
                        .gap(px(8.0))
                        .children(cards)
                });
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .font(theme::serif())
                    .text_size(px(14.5))
                    .line_height(relative(1.7))
                    .children(reply.map(crate::window::answer_view))
                    .children(shots_el)
                    .children(entry.calls.iter().map(|call| {
                        let status = if call.unknown { "结果未知" } else if call.denied { "未执行" } else if call.failed { "未完成" } else { "已完成" };
                        div().font(theme::mono()).text_size(px(12.0)).p(px(8.0)).bg(palette.raised)
                            .child(format!("{}　{status}\n{}\n{}", call.name, call.arguments, call.result))
                    }))
                    .children(entry.receipt.as_ref().map(|r| div().font(theme::sans()).text_size(px(11.5)).text_color(palette.muted)
                        .child(format!("{} · {}{}",r.model,r.status.label(),if r.edited { " · 已编辑" } else { "" }))))
                    .children(entry.audio.as_ref().filter(|_| entry_media.is_some_and(|m| m.audio_allowed)).map(|audio| {
                        let secs = audio.duration_ms / 1000;
                        let open = PathBuf::from(&audio.path);
                        let select = open.clone();
                        div()
                            .max_w(px(420.0))
                            .p(px(9.0))
                            .rounded(px(9.0))
                            .border_1()
                            .border_color(palette.hairline)
                            .bg(palette.raised)
                            .font(theme::sans())
                            .text_size(px(12.0))
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(svg().path("icons/audio-lines.svg").size(px(14.0)).flex_none().text_color(palette.accent))
                            .child(div().flex_none().text_color(palette.muted).child(format!("{}:{:02}", secs / 60, secs % 60)))
                            .child(div().flex_1().min_w(px(0.0)).truncate().text_color(palette.muted).child(audio.summary.clone()))
                            .child(
                                div()
                                    .id(format!("hist-open-{}", audio.path))
                                    .px(px(7.0))
                                    .py(px(2.0))
                                    .rounded(px(6.0))
                                    .cursor_pointer()
                                    .text_color(palette.muted)
                                    .hover(move |style| style.bg(palette.selected))
                                    .child("打开")
                                    .on_click(move |_, _, _| win::shell_open(&open)),
                            )
                            .child(
                                div()
                                    .id(format!("hist-dir-{}", audio.path))
                                    .px(px(7.0))
                                    .py(px(2.0))
                                    .rounded(px(6.0))
                                    .cursor_pointer()
                                    .text_color(palette.muted)
                                    .hover(move |style| style.bg(palette.selected))
                                    .child("文件夹")
                                    .on_click(move |_, _, _| win::shell_select(&select)),
                            )
                    }))
            };
            row.py(px(8.0)).into_any_element()
        });
        div()
            .flex_1()
            .min_w(px(0.0))
            .h_full()
            .px(px(26.0))
            .pt(px(6.0))
            .flex()
            .flex_col()
            .child(head)
            .child(gpui_kit::list(self.transcript_list.clone(), messages).flex_1().min_h(px(0.0)).w_full())
    }
}

fn format_meta(assistant: &str, model: &str, count: usize) -> String {
    let mut parts = Vec::with_capacity(3);
    if !assistant.trim().is_empty() {
        parts.push(assistant.trim().to_string());
    }
    if !model.trim().is_empty() {
        parts.push(model.trim().to_string());
    }
    parts.push(format!("{count} 条"));
    parts.join(" · ")
}

impl Render for HistoryView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.palette;
        let vp = window.viewport_size();
        // Settings nav (150px) + conversation list (250px) sit to the left of the transcript pane.
        let pane_width = (f32::from(vp.width) - 400.0).max(260.0);
        if !self.loaded { self.refresh(cx); }
        let body = match self.open.as_ref() {
            Some(conversation) => self.transcript(conversation, pane_width, cx).into_any_element(),
            None => div()
                .flex_1()
                .h_full()
                .flex()
                .items_center()
                .justify_center()
                .text_color(palette.faint)
                .child(if self.pending { "正在读取…" } else if self.summaries.rows.is_empty() { "聊过的对话会出现在这里" } else { "选择左侧对话查看内容" })
                .into_any_element(),
        };
        self.warm_neighbours(cx);
        let lb_viewport = lightbox_viewport(window);
        let lightbox = self.lightbox.as_ref().and_then(|lb| {
            imageview::render_lightbox(
                lb,
                palette,
                lb_viewport,
                cx,
                |this: &mut Self| &mut this.lightbox,
                Self::handle_lightbox_action,
            )
        });
        div()
            .relative()
            .size_full()
            .flex()
            .child(self.list(cx))
            .child(body)
            .children(lightbox)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_index_only_filters_when_the_query_changes() {
        let mut rows = Summaries::new((0..10_000).map(|i| Summary {
            id: format!("sample-{i}"),
            title: format!("提问 {i}"),
            assistant: "翻译".into(),
            model: if i % 10 == 0 { "Model-A" } else { "Model-B" }.into(),
            ..Default::default()
        }).collect());
        assert_eq!(rows.count(), 10_000);
        assert!(rows.matches.is_none());
        rows.filter("model-a");
        assert_eq!(rows.count(), 1_000);
        let allocation = rows.matches.as_ref().unwrap().as_ptr();
        for _ in 0..100 {
            rows.filter(" Model-A ");
            assert_eq!(rows.matches.as_ref().unwrap().as_ptr(), allocation);
            assert_eq!(rows.get(999).unwrap().id, "sample-9990");
        }
        rows.remove("sample-10");
        assert_eq!(rows.get(1).unwrap().id, "sample-20");
        assert_eq!(rows.count(), 999);
        rows.filter("");
        assert_eq!(rows.count(), 9_999);
        eprintln!("history: 10000 summaries, 100 unchanged queries reuse one result set");
    }

    #[test]
    fn history_media_is_decoded_once_per_visible_row() {
        use base64::Engine;
        let mut bytes = std::io::Cursor::new(Vec::new());
        ::image::DynamicImage::new_rgba8(5, 3).write_to(&mut bytes, ::image::ImageFormat::Png).unwrap();
        let picture = base64::engine::general_purpose::STANDARD.encode(bytes.into_inner());
        let entries: Vec<_> = (0..1_000).map(|i| history::Entry {
            role: if i % 2 == 0 { "user" } else { "assistant" }.into(),
            text: "样".repeat(200),
            pictures: if i % 2 == 0 { vec![("image/png".to_owned(), picture.clone())] } else { Vec::new() },
            ..Default::default()
        }).collect();
        let mut media = entries.iter().map(MediaRow::for_entry).collect::<Vec<_>>();
        assert_eq!(media.iter().filter(|item| item.decoded().is_some()).count(), 0);
        let mut decodes = 0;
        for range in [0..12, 0..12, 6..18] {
            for index in range {
                if !media[index].request() { continue; }
                assert!(!media[index].request());
                let loaded = EntryMedia::decode(&entries[index]);
                assert_eq!(loaded.pictures[0].as_ref().unwrap().dimensions(), (5, 3));
                media[index] = MediaRow::Ready(loaded);
                decodes += 1;
            }
        }
        assert_eq!(decodes, 9);
        assert!(matches!(media[18], MediaRow::Unloaded));
        eprintln!("history: 500 turns, 200000 chars, 500 PNGs; open 0 decodes, first 12 rows 6, repaint +0, next 6 rows +3");
    }

    #[test]
    fn meta_omits_empty_model_without_dangling_separator() {
        assert_eq!(format_meta("OCR", "", 4), "OCR · 4 条");
        assert_eq!(format_meta("OCR", "openai/gpt-4o", 4), "OCR · openai/gpt-4o · 4 条");
        assert_eq!(format_meta("", "   ", 2), "2 条");
    }
}
