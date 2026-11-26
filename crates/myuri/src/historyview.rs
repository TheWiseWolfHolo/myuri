//! The history page of the settings window: saved conversations on the
//! left, the chosen one on the right, to read, continue or delete.

use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::text::{TextView, TextViewState};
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

struct EntryMedia {
    pictures: Vec<Option<MediaImage>>,
    shots: Vec<Option<MediaImage>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HistorySlot {
    Picture(usize, usize),
    Shot(usize, usize),
}

pub struct HistoryView {
    dir: PathBuf,
    palette: Palette,
    summaries: Vec<Summary>,
    open: Option<Conversation>,
    /// Replies of the open conversation, rendered as Markdown.
    replies: Vec<Option<Entity<TextViewState>>>,
    /// Decoded media headers parallel to `open.messages`, cached per selection.
    media: Vec<EntryMedia>,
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
            cx.subscribe_in(&search, window, |_, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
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
        let mut view = Self {
            dir,
            palette,
            summaries: Vec::new(),
            open: None,
            replies: Vec::new(),
            media: Vec::new(),
            lightbox: None,
            search,
            confirm: false,
            _subscriptions: subscriptions,
        };
        view.refresh(cx);
        view
    }

    /// Read the list again, keeping the open conversation if it still exists.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.summaries = history::list(&self.dir);
        let current = self.open.as_ref().map(|conversation| conversation.id.clone());
        let next = current
            .filter(|id| self.summaries.iter().any(|summary| &summary.id == id))
            .or_else(|| self.summaries.first().map(|summary| summary.id.clone()));
        match next {
            Some(id) => self.select(&id, cx),
            None => {
                self.open = None;
                self.replies.clear();
                self.media.clear();
                self.lightbox = None;
            }
        }
        cx.notify();
    }

    fn select(&mut self, id: &str, cx: &mut Context<Self>) {
        self.confirm = false;
        self.lightbox = None;
        self.open = history::load(&self.dir, id);
        self.replies = self
            .open
            .iter()
            .flat_map(|conversation| &conversation.messages)
            .map(|entry| {
                (entry.role == "assistant" && !entry.text.is_empty())
                    .then(|| cx.new(|cx| TextViewState::markdown(&entry.text, cx)))
            })
            .collect();
        self.media = self
            .open
            .iter()
            .flat_map(|conversation| &conversation.messages)
            .map(|entry| EntryMedia {
                pictures: entry
                    .pictures
                    .iter()
                    .map(|(mime, data)| MediaImage::from_base64(mime, data))
                    .collect(),
                shots: entry
                    .shots
                    .iter()
                    .map(|path| MediaImage::from_file(PathBuf::from(path)))
                    .collect(),
            })
            .collect();
        cx.notify();
    }

    fn delete(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.open.as_ref().map(|conversation| conversation.id.clone()) else {
            return;
        };
        if !std::mem::replace(&mut self.confirm, true) {
            return cx.notify();
        }
        let _ = history::delete(&self.dir, &id);
        self.open = None;
        self.lightbox = None;
        self.refresh(cx);
    }

    fn open_lightbox(&mut self, target: HistorySlot, cx: &mut Context<Self>) {
        let mut items = Vec::new();
        let mut selected = 0;
        for (msg_idx, entry_media) in self.media.iter().enumerate() {
            for (pic_idx, media) in entry_media.pictures.iter().enumerate() {
                if let Some(media) = media {
                    if target == HistorySlot::Picture(msg_idx, pic_idx) {
                        selected = items.len();
                    }
                    items.push(LightboxItem {
                        media: media.clone(),
                        editable: false,
                    });
                }
            }
            for (shot_idx, media) in entry_media.shots.iter().enumerate() {
                if let Some(media) = media {
                    if target == HistorySlot::Shot(msg_idx, shot_idx) {
                        selected = items.len();
                    }
                    items.push(LightboxItem {
                        media: media.clone(),
                        editable: false,
                    });
                }
            }
        }
        self.lightbox = Lightbox::open(items, selected);
        cx.notify();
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
        let query = self.search.read(cx).value().trim().to_lowercase();
        let now = now();
        let chosen = self.open.as_ref().map(|conversation| conversation.id.as_str());
        let rows = self
            .summaries
            .iter()
            .filter(|summary| {
                query.is_empty()
                    || summary.title.to_lowercase().contains(&query)
                    || summary.assistant.to_lowercase().contains(&query)
            })
            .enumerate()
            .map(|(index, summary)| {
                let id = summary.id.clone();
                let open = chosen == Some(summary.id.as_str());
                div()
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
                    .on_click(cx.listener(move |this, _, _, cx| this.select(&id, cx)))
            })
            .collect::<Vec<_>>();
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
            .child(
                div()
                    .id("conversations")
                    .flex_1()
                    .min_h(px(0.0))
                    .overflow_y_scroll()
                    .p(px(6.0))
                    .flex()
                    .flex_col()
                    .gap(px(1.0))
                    .children(rows),
            )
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
                .when(primary, |button| button.bg(palette.accent).text_color(gpui_kit::rgb(0xFFFFFF)))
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
                button("delete-conversation", if self.confirm { "再点一次删除" } else { "删除" }, false)
                    .on_click(cx.listener(|this, _, _, cx| this.delete(cx))),
            )
            .child(button("resume", "继续对话", true).on_click(move |_, _, _| {
                events::post(UiMsg::Resume(id.clone()));
            }));

        let single_user_w = ((pane_width - 52.0) * 0.72).clamp(180.0, 320.0);
        let grid_user_w = ((pane_width - 52.0) * 0.36).clamp(110.0, 176.0);
        let shot_max_w = (pane_width - 52.0).clamp(200.0, 380.0);

        let messages = conversation.messages.iter().enumerate().map(|(msg_idx, entry)| {
            let reply = self.replies.get(msg_idx).and_then(|r| r.as_ref());
            let entry_media = self.media.get(msg_idx);
            if entry.role == "user" {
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
                                .child("图片")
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
            } else {
                let shots_el = (!entry.shots.is_empty()).then(|| {
                    let cards = entry.shots.iter().enumerate().map(|(shot_idx, path)| {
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
                                .child(path.clone())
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
                    .children(reply.map(|view| TextView::new(view).selectable(true)))
                    .children(shots_el)
                    .children(entry.audio.as_ref().map(|audio| {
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
            }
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
            .child(
                div()
                    .id("transcript")
                    .flex_1()
                    .min_h(px(0.0))
                    .overflow_y_scroll()
                    .pb(px(26.0))
                    .flex()
                    .flex_col()
                    .gap(px(16.0))
                    .children(messages),
            )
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
        let body = match self.open.clone() {
            Some(conversation) => self.transcript(&conversation, pane_width, cx).into_any_element(),
            None => div()
                .flex_1()
                .h_full()
                .flex()
                .items_center()
                .justify_center()
                .text_color(palette.faint)
                .child("聊过的对话会出现在这里")
                .into_any_element(),
        };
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
    use super::format_meta;

    #[test]
    fn meta_omits_empty_model_without_dangling_separator() {
        assert_eq!(format_meta("OCR", "", 4), "OCR · 4 条");
        assert_eq!(format_meta("OCR", "openai/gpt-4o", 4), "OCR · openai/gpt-4o · 4 条");
        assert_eq!(format_meta("", "   ", 2), "2 条");
    }
}
