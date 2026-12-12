//! The panel: a small borderless window by the cursor, listing the assistants
//! that fit what was captured.
//!
//! The window is created once at startup and kept hidden, so asking for the
//! panel only moves and shows it.

use gpui_kit::component::input::{Input, InputEvent, InputState};

use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    AnyWindowHandle, App, AppContext, Bounds, Context, Entity, FocusHandle, InteractiveElement, IntoElement, KeyDownEvent,
    MouseButton, ParentElement, Render, ScrollHandle, StatefulInteractiveElement, Styled, Subscription, Window,
    WindowBackgroundAppearance, WindowBounds, WindowKind, WindowOptions, div, point, px,
    size,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use regex::Regex;
use windows::Win32::Foundation::{COLORREF, HWND, RECT};
use windows::Win32::Graphics::Dwm::{
    DWMWA_BORDER_COLOR, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmSetWindowAttribute,
};
use windows::Win32::UI::Input::Ime::{HIMC, ImmAssociateContext};
use windows::Win32::UI::WindowsAndMessaging::{
    GWL_STYLE, GetForegroundWindow, GetWindowRect, HWND_TOPMOST, IsWindow, SW_HIDE,
    SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW,
    SetForegroundWindow, SetWindowLongPtrW, SetWindowPos, ShowWindow, WS_CLIPCHILDREN, WS_POPUP,
};

use myuri_core::config::{Assistant, ContentKind, ThemeChoice};
use myuri_core::gesture::Pos;
use myuri_core::matching::{self, Keys};

use crate::applog::{debug, info};
use crate::hook::Shortcut;
use crate::capture::{CaptureHandle, Captured, Content, Image, ImageFormat, Origin};
use crate::events::{QuickResult, UiMsg, UiSender};
use crate::icon::Glyph;
use crate::theme::{self, Palette};
use crate::win;

// Lengths at 100% scaling.
const WIDTH: f32 = 320.0;
const HEADER: f32 = 38.0;
const ROW: f32 = 32.0;
const FOOTER: f32 = 32.0;
const PADDING: f32 = 6.0;
const MAX_ROWS: usize = 14;
/// Space between the cursor and the panel's nearest corner. The cursor starts
/// outside the list, so resting on a row always means the user moved there.
const GAP: f32 = 10.0;

pub struct Panel {
    window: AnyWindowHandle,
    view: Entity<PanelView>,
    hwnd: isize,
}

impl Panel {
    pub fn open(
        cx: &mut App,
        theme: ThemeChoice,
        assistants: &[Assistant],
        ui: UiSender,
        worker: CaptureHandle,
    ) -> Option<Self> {
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                point(px(0.0), px(0.0)),
                size(px(WIDTH), px(HEADER + ROW)),
            ))),
            titlebar: None,
            focus: false,
            show: false,
            kind: WindowKind::PopUp,
            is_movable: false,
            is_resizable: false,
            is_minimizable: false,
            window_background: WindowBackgroundAppearance::Opaque,
            ..Default::default()
        };
        let assistants = assistants.to_vec();
        let mut hwnd = 0;
        gpui_kit::open_window(options, cx, |window, cx| {
            cx.new(|cx| {
                let view = PanelView::new(theme, assistants, ui, worker, window, cx);
                hwnd = view.hwnd;
                view
            })
        })
        .map(|(window, view)| Self { window, view, hwnd })
        .inspect_err(|error| info!("panel: cannot create the window: {error}"))
        .ok()
    }

    pub fn set_result(&self, result: Option<QuickResult>, cx: &mut App) {
        self.view.update(cx, |view, cx| {
            view.result = result;
            if view.visible { cx.notify(); }
        });
    }

    pub fn hwnd(&self) -> isize {
        self.hwnd
    }

    pub fn update(
        &self,
        cx: &mut App,
        f: impl FnOnce(&mut PanelView, &mut Window, &mut Context<PanelView>),
    ) {
        let _ = self.window.update(cx, |_, window, cx| {
            self.view.update(cx, |view, cx| f(view, window, cx));
        });
    }
}

struct Entry {
    assistant: Assistant,
    keys: Keys,
    glyph: Glyph,
    pattern: Option<Regex>,
    preferred: bool,
}

impl Entry {
    fn new(assistant: Assistant) -> Self {
        let pattern = assistant.pattern.as_deref().map(|pattern| {
            Regex::new(pattern).expect("assistant match pattern was validated when reading configuration")
        });
        Self {
            keys: Keys::new(&assistant.name),
            glyph: Glyph::of(&assistant),
            assistant,
            pattern,
            preferred: false,
        }
    }
}

fn prioritize(entries: &mut [Entry], capture: &Captured) {
    let selected = match capture.content.as_ref() {
        Some((Content::Text(text), Origin::Selection)) => Some(text.as_str()),
        _ => None,
    };
    for entry in entries {
        entry.preferred = selected.zip(entry.pattern.as_ref()).is_some_and(|(text, re)| re.is_match(text));
    }
}

fn ranked_rows(entries: &[Entry], kind: Option<ContentKind>, query: &str) -> Vec<usize> {
    let fitting: Vec<_> = entries.iter().enumerate()
        .filter_map(|(index, entry)| entry.assistant.accepts(kind).then_some(index))
        .collect();
    let ranked = matching::rank(fitting.iter().map(|&index| &entries[index].keys), query);
    let mut listed: Vec<_> = ranked.into_iter().map(|position| fitting[position]).collect();
    let prefer_specific = query.is_empty() && kind.is_some();
    listed.sort_by_key(|&index| {
        (
            query.is_empty() && !entries[index].preferred,
            prefer_specific && entries[index].assistant.input.is_empty(),
        )
    });
    if !query.is_empty() {
        let term = matching::normalize(query);
        listed.sort_by_key(|&index| matching::normalize(&entries[index].assistant.name) != term);
    }
    listed
}

pub struct PanelView {
    /// The native window, as an integer so the view stays `Send`-agnostic.
    hwnd: isize,
    ui: UiSender,
    focus: FocusHandle,
    worker: CaptureHandle,
    result: Option<QuickResult>,
    entry: Shortcut,
    pending: bool,
    held: bool,
    entered: bool,
    keyboard_failed: bool,
    searching: bool,
    search: Entity<InputState>,
    ime: isize,
    summary: Option<(String, String)>,
    recent: Option<(String, ContentKind, u64, u64, crate::events::Temporary)>,
    aim_from: Pos,
    revision: u64,
    theme: ThemeChoice,
    palette: Palette,
    entries: Vec<Entry>,

    /// The request being answered or shown.
    press: Option<u64>,
    anchor: Pos,
    requested_at: u64,
    capture: Captured,
    /// Indices into `entries` that fit the content and the typed filter.
    listed: Vec<usize>,
    query: String,
    scroll: ScrollHandle,
    /// Row highlighted by the keyboard or the pointer.
    selected: usize,
    /// Row the pointer is resting on.
    hovered: Option<usize>,
    visible: bool,
    /// Whether the panel has had the keyboard since it was last shown. Losing
    /// it closes the panel; a stale notice from an earlier showing must not.
    activated: bool,
    /// The window that had the focus before the panel took it.
    previous: isize,
    _subscriptions: Vec<Subscription>,
}

impl PanelView {
    fn new(
        theme: ThemeChoice,
        assistants: Vec<Assistant>,
        ui: UiSender,
        worker: CaptureHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let hwnd = match HasWindowHandle::window_handle(window).map(|handle| handle.as_raw()) {
            Ok(RawWindowHandle::Win32(handle)) => handle.hwnd.get(),
            _ => 0,
        };
        let ime = unsafe {
            let hwnd = HWND(hwnd as _);
            // No caption and no frame: the client area is the whole window.
            SetWindowLongPtrW(hwnd, GWL_STYLE, (WS_POPUP | WS_CLIPCHILDREN).0 as isize);
            let _ = SetWindowPos(
                hwnd,
                HWND::default(),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
            // Windows 11 rounds the corners and draws the border and shadow.
            let corners = DWMWCP_ROUND;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                (&raw const corners).cast(),
                size_of_val(&corners) as u32,
            );
            // Typing filters by pinyin initials, so keys must arrive as plain
            // letters rather than go to an input method.
            ImmAssociateContext(hwnd, HIMC::default()).0 as isize
        };
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("输入助手名称或拼音"));
        let subscriptions = vec![
            cx.subscribe_in(&search, window, |this, _, event: &InputEvent, _, cx| {
                if !this.current() || !this.searching { return; }
                match event {
                    InputEvent::Change => {
                        this.query = this.search.read(cx).value().to_string();
                        this.refilter();
                        this.place(false);
                        cx.notify();
                    }
                    InputEvent::PressEnter { .. } => this.choose(this.selected, false, cx),
                    _ => {}
                }
            }),
            cx.observe_window_activation(window, |this, window, cx| {
                if window.is_window_active() {
                    this.activated = true;
                    this.keyboard_failed = false;
                } else if this.visible && this.activated {
                    // The user clicked somewhere else.
                    this.hide(false);
                    cx.notify();
                }
            }),
            cx.observe_window_appearance(window, |this, window, cx| {
                let dark = theme::is_dark(this.theme, window.appearance());
                theme::apply_to_components(dark, cx);
                this.apply_theme(this.theme, window);
                cx.notify();
            }),
        ];
        let mut view = Self {
            hwnd,
            ui,
            focus: cx.focus_handle(),
            worker,
            result: None,
            entry: Shortcut::Panel,
            pending: false,
            held: false,
            entered: false,
            keyboard_failed: false,
            searching: false,
            search,
            ime,
            summary: None,
            recent: None,
            aim_from: Pos::default(),
            revision: 0,
            theme,
            palette: theme::palette(false),
            entries: Vec::new(),
            press: None,
            anchor: Pos::default(),
            requested_at: 0,
            capture: Captured::default(),
            listed: Vec::new(),
            query: String::new(),
            scroll: ScrollHandle::new(),
            selected: 0,
            hovered: None,
            visible: false,
            activated: false,
            previous: 0,
            _subscriptions: subscriptions,
        };
        view.apply_theme(theme, window);
        view.set_assistants(assistants);
        view
    }

    fn hwnd(&self) -> HWND {
        HWND(self.hwnd as _)
    }

    pub fn set_assistants(&mut self, assistants: Vec<Assistant>) {
        self.entries = assistants
            .into_iter()
            .filter(|assistant| assistant.enabled)
            .map(Entry::new)
            .collect();
        if !self.pending {
            prioritize(&mut self.entries, &self.capture);
            self.refilter();
            if self.visible {
                self.place(false);
            }
        }
    }

    pub fn apply_theme(&mut self, theme: ThemeChoice, window: &Window) {
        self.theme = theme;
        self.palette = theme::palette(theme::is_dark(theme, window.appearance()));
        let line = self.palette.hairline;
        let channel = |value: f32| (value * 255.0).round() as u32;
        let color = COLORREF(channel(line.r) | channel(line.g) << 8 | channel(line.b) << 16);
        unsafe {
            let _ = DwmSetWindowAttribute(
                self.hwnd(),
                DWMWA_BORDER_COLOR,
                (&raw const color).cast(),
                size_of::<COLORREF>() as u32,
            );
        }
    }

    /// While the pointer is held or a copy is pending, this window must not
    /// steal the foreground from the application that owns the selection.
    pub fn trigger(&mut self, press: u64, pos: Pos, entry: Shortcut, window: &mut Window, cx: &mut Context<Self>) {
        if self.worker.active() != press {
            return;
        }
        if self.visible {
            self.hide(false);
        }
        self.press = Some(press);
        self.anchor = pos;
        self.requested_at = win::now_ms();
        self.previous = unsafe { GetForegroundWindow() }.0 as isize;
        self.entry = entry;
        self.held = matches!(entry, Shortcut::Mouse { held: true });
        self.pending = true;
        self.entered = false;
        self.activated = false;
        self.query.clear();
        self.searching = false;
        self.capture = Captured::default();
        self.listed.clear();
        self.hovered = None;
        self.keyboard_failed = false;
        self.summary = None;
        self.visible = true;
        if entry == Shortcut::Blank {
            self.blank(window, cx);
            return;
        }
        self.place(true);
        cx.notify();
    }

    pub fn captured(&mut self, press: u64, capture: Captured, window: &mut Window, cx: &mut Context<Self>) {
        if !self.current() || !self.pending || self.press != Some(press) {
            return;
        }
        // A stale copy must not raise a menu over a newly-focused window.
        if capture.source.as_ref().is_some_and(|source| !source.still_focused())
            || (unsafe { GetForegroundWindow() }.0 as isize != self.previous
                && unsafe { GetForegroundWindow() } != self.hwnd()) {
            self.hide(false);
            return cx.notify();
        }
        self.pending = false;
        self.capture = capture;
        let direct = match self.entry {
            Shortcut::Translate => Some("translate"),
            Shortcut::Explain => Some("explain"),
            Shortcut::ClipboardOcr => Some("ocr"),
            _ => None,
        };
        let repeat = self.entry == Shortcut::Repeat;
        if (direct.is_some() || repeat) && self.capture.issue.is_none() {
            let kind = self.capture.content.as_ref().map(|(item, _)| item.kind());
            let suitable = |entry: &Entry| {
                let assistant = &entry.assistant;
                kind.is_some() && assistant.accepts(kind)
                    && match direct {
                        Some(task) => assistant.task() == task &&
                            kind == Some(if task == "ocr" { ContentKind::Image } else { ContentKind::Text }),
                        None => self.recent.as_ref().is_some_and(|(id, previous_kind, time, session, ticket)| {
                            !ticket.revoked() && Some(*previous_kind) == kind && *session == self.worker.session()
                                && win::now_ms().saturating_sub(*time) <= 5 * 60 * 1000 && *id == assistant.stable_id()
                        }),
                    }
            };
            let mut matches = self.entries.iter().filter(|entry| suitable(entry));
            let found = matches.next().map(|entry| entry.assistant.clone());
            if let Some(assistant) = found && matches.next().is_none() {
                self.submit(assistant, true, cx);
                return;
            }
            self.capture.issue = Some(if repeat {
                "上次动作不可用，请选择助手"
            } else {
                "无法确定直达助手，请选择"
            });
        }
        self.present(window, cx);
    }

    fn current(&self) -> bool {
        self.visible && self.press.is_none_or(|id| self.worker.active() == id)
    }

    fn clipboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.press.is_none() || !self.current() || !self.worker.allowed() {
            return;
        }
        let id = self.worker.begin();
        self.press = Some(id);
        self.entry = Shortcut::Clipboard;
        self.pending = true;
        self.held = false;
        self.searching = false;
        self.query.clear();
        self.capture = Captured::default();
        self.summary = None;
        self.listed.clear();
        self.hovered = None;
        self.requested_at = win::now_ms();
        window.focus(&self.focus, cx);
        self.place(false);
        self.worker.clipboard(id);
        cx.notify();
    }

    fn documents(&mut self, cx: &mut Context<Self>) {
        if self.press.is_none() || !self.current() || !self.worker.allowed() {
            return;
        }
        let mut options = self.entries.iter().filter(|entry| {
            entry.assistant.task() == "document" && entry.assistant.accepts(Some(ContentKind::Files))
        });
        let Some(assistant) = options.next().map(|entry| entry.assistant.clone()) else {
            self.ui.send(UiMsg::InputNotice("请先启用文档问答助手".into()));
            return;
        };
        if options.next().is_some() {
            self.ui.send(UiMsg::InputNotice("有多个文档助手，请在设置中保留一个直达助手".into()));
            return;
        }
        if self.press.is_some_and(|id| !self.worker.end(id)) { return; }
        self.hide(true);
        self.ui.send(UiMsg::ManualDocument { assistant, anchor: self.anchor });
        cx.notify();
    }

    fn blank(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.current() {
            return;
        }
        self.pending = false;
        self.held = false;
        self.capture = Captured::default();
        self.query.clear();
        self.searching = false;
        let mut options = self.entries.iter().filter(|entry| {
            entry.assistant.task() == "ask" && entry.assistant.accepts(None)
        });
        if let Some(assistant) = options.next().map(|entry| entry.assistant.clone()) && options.next().is_none() {
            self.submit(assistant, false, cx);
            return;
        }
        self.capture.issue = Some("请选择一个可空白提问的助手");
        self.present(window, cx);
    }

    /// Show the panel with stand-in content.
    pub fn preview(&mut self, kind: Option<ContentKind>, window: &mut Window, cx: &mut Context<Self>) {
        if self.visible { self.hide(false); }
        let content = kind.map(|kind| match kind {
            ContentKind::Text => Content::Text(
                "The quick brown fox jumps over the lazy dog，然后被狼追了三条街。\n第二行不会显示。".into(),
            ),
            ContentKind::Image => Content::Image(Image { format: ImageFormat::Png, bytes: Vec::new() }),
            ContentKind::Files => {
                Content::Files(vec!["C:\\示例\\季度报告.pdf".into(), "C:\\示例\\附录.xlsx".into()])
            }
        });
        self.press = None;
        self.anchor = win::cursor_pos();
        self.requested_at = win::now_ms();
        self.held = false;
        self.entry = Shortcut::Panel;
        self.keyboard_failed = false;
        self.activated = false;
        self.pending = false;
        self.worker.end(self.worker.active());
        self.capture = content.map_or_else(Captured::default, |item| Captured::new(item, Origin::Selection));
        self.previous = unsafe { GetForegroundWindow() }.0 as isize;
        self.present(window, cx);
    }

    pub fn released(&mut self, press: u64, pos: Pos, window: &mut Window, cx: &mut Context<Self>) {
        if !self.current() || self.press != Some(press) || !self.held {
            return;
        }
        self.held = false;
        if self.pending {
            return;
        }
        if self.capture.source.as_ref().is_some_and(|target| !target.still_focused()) {
            self.hide(false);
            return cx.notify();
        }
        if self.worker.ready(press)
            && pos.distance(self.aim_from) >= (3.0 * win::scale_at(self.anchor)).ceil() as i32
            && let Some(row) = self.hit(pos) {
            self.choose(row, true, cx);
            return;
        }
        if self.entered && win::root_window_at(pos) != self.hwnd() {
            self.close_panel(cx);
            return;
        }
        self.take_keyboard(window, cx);
    }

    fn hit(&self, pos: Pos) -> Option<usize> {
        if win::root_window_at(pos) != self.hwnd() {
            return None;
        }
        let mut rect = RECT::default();
        unsafe { GetWindowRect(self.hwnd(), &mut rect) }.ok()?;
        let scale = win::scale_at(self.anchor);
        let x = (pos.x - rect.left) as f32 / scale;
        let y = (pos.y - rect.top) as f32 / scale;
        let width = (rect.right - rect.left) as f32 / scale;
        let height = (rect.bottom - rect.top) as f32 / scale;
        if x < PADDING || x >= width - PADDING || y < HEADER || y >= height - FOOTER {
            return None;
        }
        let item_y = y - HEADER - PADDING - f32::from(self.scroll.offset().y);
        if item_y < 0.0 {
            return None;
        }
        let row = (item_y / ROW) as usize;
        (row < self.listed.len()).then_some(row)
    }

    pub fn dismiss(&mut self, cx: &mut Context<Self>) {
        // Hook and worker cancel by ending their ID first. A queued notice
        // must not dismiss a newer, still-live invocation.
        if self.press.is_some() && self.current() { return; }
        self.close_panel(cx);
    }

    fn close_panel(&mut self, cx: &mut Context<Self>) {
        if self.visible {
            self.hide(true);
            cx.notify();
        }
    }

    fn take_keyboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.worker.disarm();
        let hwnd = self.hwnd();
        self.keyboard_failed = unsafe {
            GetForegroundWindow() != hwnd && !SetForegroundWindow(hwnd).as_bool()
        };
        if self.keyboard_failed {
            self.place(false);
        } else {
            window.focus(&self.focus, cx);
            self.activated = true;
        }
        cx.notify();
    }

    fn present(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.summary = self.capture.content.as_ref().map(|(item, origin)| summarize(item, *origin));
        prioritize(&mut self.entries, &self.capture);
        self.query.clear();
        self.searching = false;
        self.hovered = None;
        self.entered = false;
        self.refilter();
        self.visible = true;
        self.place(true);
        if self.held {
            self.arm_after_layout(window, cx);
        } else {
            self.take_keyboard(window, cx);
        }
        cx.notify();
        debug!("panel: ready {} ms after the request, {} rows",
            win::now_ms().saturating_sub(self.requested_at), self.listed.len());
    }

    fn arm_after_layout(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.worker.disarm();
        let revision = self.revision;
        // Wait through the drawing pass before accepting real pointer motion.
        cx.on_next_frame(window, move |this, _, _| {
            if this.current() && this.held && this.revision == revision
                && let Some(id) = this.press
            {
                this.aim_from = win::cursor_pos();
                this.worker.arm(id);
            }
        });
    }

    fn refilter(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.worker.disarm();
        let kind = self.capture.content.as_ref().map(|(content, _)| content.kind());
        self.listed = ranked_rows(&self.entries, kind, &self.query);
        self.selected = 0;
        self.hovered = None;
        self.scroll.set_offset(point(px(0.0), px(0.0)));
    }

    fn visible_rows(&self) -> usize {
        let Some(area) = win::work_area_at(self.anchor) else { return MAX_ROWS };
        let height = (area.bottom - area.top) as f32 / win::scale_at(self.anchor);
        (((height - HEADER - FOOTER - 2.0 * PADDING) / ROW).floor() as usize).clamp(1, MAX_ROWS)
    }

    /// Size the window to its content. With `at_anchor` it is also moved next
    /// to the cursor, shown and given the keyboard.
    fn place(&mut self, at_anchor: bool) {
        let scale = win::scale_at(self.anchor);
        let rows = self.listed.len().clamp(1, self.visible_rows()) as f32;
        let query = if self.searching || !self.query.is_empty() || self.keyboard_failed { ROW } else { 0.0 };
        let height = if self.pending { HEADER } else {
            HEADER + FOOTER + query + rows * ROW + PADDING * 2.0
        };
        let mut width = (WIDTH * scale).round() as i32;
        let mut height = (height * scale).round() as i32;
        if let Some(area) = win::work_area_at(self.anchor) {
            width = width.min((area.right-area.left).max(1));
            height = height.min((area.bottom-area.top).max(1));
        }
        unsafe {
            if !at_anchor {
                let mut rect = RECT::default();
                let clamped = GetWindowRect(self.hwnd(), &mut rect)
                    .ok()
                    .and_then(|()| {
                        win::work_area_at(self.anchor).map(|area| {
                            let origin = (rect.left, rect.top);
                            let next = clamp_in_area(origin, (width, height), area);
                            (next != origin).then_some(next)
                        })
                    })
                    .flatten();
                match clamped {
                    Some((x, y)) => {
                        let _ = SetWindowPos(
                            self.hwnd(),
                            HWND::default(),
                            x,
                            y,
                            width,
                            height,
                            SWP_NOZORDER | SWP_NOACTIVATE,
                        );
                    }
                    None => {
                        let _ = SetWindowPos(
                            self.hwnd(),
                            HWND::default(),
                            0,
                            0,
                            width,
                            height,
                            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                        );
                    }
                }
                return;
            }
            let gap = (GAP * scale).round() as i32;
            let (x, y) = match win::work_area_at(self.anchor) {
                Some(area) => panel_origin(self.anchor, (width, height), area, gap, scale),
                None => (self.anchor.x + gap, self.anchor.y + gap),
            };
            let _ = SetWindowPos(
                self.hwnd(),
                HWND_TOPMOST,
                x,
                y,
                width,
                height,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
    }

    /// Hide the panel. With `give_focus_back`, the window that was in front
    /// before gets the keyboard again.
    fn hide(&mut self, give_focus_back: bool) {
        unsafe {
            let restore = give_focus_back && GetForegroundWindow() == self.hwnd();
            ImmAssociateContext(self.hwnd(), HIMC::default());
            let _ = ShowWindow(self.hwnd(), SW_HIDE);
            let previous = HWND(self.previous as _);
            if restore && IsWindow(previous).as_bool() {
                let _ = SetForegroundWindow(previous);
            }
        }
        self.visible = false;
        if let Some(id) = self.press.take() {
            self.worker.end(id);
        }
        self.hovered = None;
        self.pending = false;
        self.held = false;
        self.summary = None;
        self.query.clear();
        self.searching = false;
        // Lets go of the captured text or image.
        self.capture = Captured::default();
    }

    fn choose(&mut self, row: usize, quick: bool, cx: &mut Context<Self>) {
        if !self.current() || self.pending { return; }
        let Some(&index) = self.listed.get(row) else { return };
        self.submit(self.entries[index].assistant.clone(), quick, cx);
    }

    fn submit(&mut self, assistant: Assistant, quick: bool, cx: &mut Context<Self>) {
        let Some(id) = self.press else {
            self.close_panel(cx);
            return;
        };
        if !self.visible || !self.worker.end(id) {
            return;
        }
        let ticket = crate::events::Temporary(id);
        if ticket.revoked() {
            self.hide(false);
            return cx.notify();
        }
        let capture = std::mem::take(&mut self.capture);
        debug!("panel: choosing assistant for {}", capture.describe());
        if let Some((content, _)) = &capture.content && capture.issue.is_none() {
            self.recent = Some((assistant.stable_id(), content.kind(), win::now_ms(), self.worker.session(), ticket));
        }
        self.hide(true);
        self.ui.send(UiMsg::Chosen {
            assistant, capture, anchor: self.anchor, quick, ticket, origin: self.previous,
        });
        cx.notify();
    }

    fn search_mode(&mut self, enabled: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.searching = enabled;
        unsafe {
            let ime = if enabled { HIMC(self.ime as _) } else { HIMC::default() };
            ImmAssociateContext(self.hwnd(), ime);
        }
        self.query.clear();
        self.refilter();
        self.search.update(cx, |search, cx| {
            search.set_value("", window, cx);
            if enabled {
                search.focus(window, cx);
            }
        });
        if !enabled {
            window.focus(&self.focus, cx);
        }
        self.place(false);
        cx.notify();
    }

    fn recall(&mut self, result: QuickResult, cx: &mut Context<Self>) {
        if !self.current() || self.held || self.result != Some(result) || result.ticket.revoked() {
            return;
        }
        if !self.press.is_some_and(|id| self.worker.end(id)) { return; }
        self.hide(true);
        self.ui.send(UiMsg::Recall { result, foreground: self.previous });
        cx.notify();
    }

    fn on_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.current() || self.held || self.pending { return; }
        let keystroke = &event.keystroke;
        let modifiers = keystroke.modifiers;
        if self.press.is_none() && (modifiers.control || modifiers.platform || modifiers.alt) {
            cx.stop_propagation();
            return;
        }
        if self.searching {
            if keystroke.key == "escape" && !event.is_held {
                self.search_mode(false, window, cx);
            }
            return;
        }
        if modifiers.control && !modifiers.alt && !modifiers.platform && !event.is_held {
            match keystroke.key.as_str() {
                "r" if !modifiers.shift => {
                    if let Some(result) = self.result { return self.recall(result, cx); }
                }
                "v" => return self.clipboard(window, cx),
                "n" => return self.blank(window, cx),
                "m" => return self.documents(cx),
                "f" => return self.search_mode(true, window, cx),
                _ => {}
            }
        }
        if modifiers.control || modifiers.alt || modifiers.platform { return; }
        let rows = self.listed.len();
        match keystroke.key.as_str() {
            "escape" if event.is_held => return,
            "escape" if self.query.is_empty() => return self.close_panel(cx),
            "escape" => {
                self.query.clear();
                self.refilter();
                self.place(false);
            }
            "enter" if !event.is_held => return self.choose(self.selected, false, cx),
            "down" | "tab" if rows > 0 && !(keystroke.key == "tab" && modifiers.shift) => {
                self.selected = (self.selected + 1) % rows;
            }
            "up" | "tab" if rows > 0 => self.selected = (self.selected + rows - 1) % rows,
            "home" => self.selected = 0,
            "end" => self.selected = rows.saturating_sub(1),
            "pageup" => self.selected = self.selected.saturating_sub(self.visible_rows()),
            "pagedown" => self.selected = (self.selected + self.visible_rows()).min(rows.saturating_sub(1)),
            "backspace" => {
                if self.query.pop().is_some() {
                    self.refilter();
                    self.place(false);
                }
            }
            key => {
                let mut chars = key.chars();
                let (Some(typed), None) = (chars.next(), chars.next()) else { return };
                if !typed.is_alphanumeric() { return; }
                if self.query.is_empty() && !event.is_held
                    && let Some(digit @ 1..=9) = typed.to_digit(10)
                    && digit as usize <= rows
                {
                    return self.choose(digit as usize - 1, false, cx);
                }
                self.query.push(typed);
                self.refilter();
                self.place(false);
            }
        }
        self.scroll.scroll_to_item(self.selected);
        cx.notify();
    }

    fn header(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let palette = self.palette;
        let (lead, detail) = if self.press.is_none() {
            (self.summary.as_ref().map(|(lead,_)| lead.clone()).unwrap_or_else(|| "无内容".into()),
                "离线示例".to_string())
        } else if self.pending {
            (if matches!(self.entry, Shortcut::Clipboard | Shortcut::ClipboardOcr) {
                "正在读取剪贴板".to_string()
            } else { "正在读取选区".to_string() }, String::new())
        } else if let Some((lead, detail)) = &self.summary {
            let mut detail = detail.clone();
            if self.capture.ranges.len() > 1 {
                detail = format!("{} 段 · {detail}", self.capture.ranges.len());
            }
            let label = self.capture.issue.map(str::to_string).unwrap_or_else(|| lead.clone());
            (label, detail)
        } else {
            (self.capture.issue.unwrap_or("未选择内容").to_string(), String::new())
        };
        div().h(px(HEADER)).flex_none().px(px(12.0)).flex().items_center()
            .border_b_1().border_color(palette.hairline).gap(px(8.0))
            .child(div().flex_1().min_w(px(0.0)).truncate().font(theme::serif())
                .text_size(px(13.5)).child(lead))
            .child(div().flex_none().text_size(px(11.0)).text_color(palette.muted).child(detail))
            .children(self.result.filter(|result| {
                self.press.is_some() && !self.held && !self.pending && !self.searching && !result.ticket.revoked()
            }).map(|result| {
                div().id("recall").flex_none().cursor_pointer().px(px(4.0)).py(px(3.0)).rounded(px(4.0))
                    .text_size(px(11.5)).text_color(palette.accent).child("召回 Ctrl+R")
                    .hover(move |el| el.bg(palette.selected))
                    .on_click(cx.listener(move |this, _, _, cx| this.recall(result, cx)))
            }))
    }

    fn footer(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let palette = self.palette;
        let button = |id: &'static str, title: &'static str| {
            div().id(id).px(px(5.0)).py(px(3.0)).rounded(px(4.0)).cursor_pointer()
                .hover(move |el| el.bg(palette.selected).text_color(palette.ink))
                .child(title)
        };
        div().h(px(FOOTER)).flex_none().px(px(7.0)).flex().items_center().justify_between()
            .border_t_1().border_color(palette.hairline).text_color(palette.muted).text_size(px(11.5))
            .when(self.press.is_some() && self.worker.allowed(), |bar| bar
                .child(button("material", "材料 Ctrl+M")
                    .on_click(cx.listener(|this, _, _, cx| this.documents(cx))))
                .child(button("clipboard", "剪贴板 Ctrl+V")
                .on_click(cx.listener(|this, _, window, cx| this.clipboard(window, cx)))))
            .when(self.press.is_some(), |bar| bar.child(button("blank", "空白 Ctrl+N").on_click(cx.listener(|this, _, window, cx| this.blank(window, cx))))
            .child(button("search", if self.searching { "退出搜索" } else { "搜索 Ctrl+F" })
                .on_click(cx.listener(|this, _, window, cx| this.search_mode(!this.searching, window, cx)))))
            .when(self.press.is_none(), |bar| bar
                .child("选择后关闭，不读取剪贴板或发送请求")
                .child(button("close-preview", "关闭").on_click(cx.listener(|this, _, _, cx| this.close_panel(cx)))))
    }

    fn row(&self, row: usize, entry: usize, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let palette = self.palette;
        let assistant = &self.entries[entry].assistant;
        let selected = row == self.selected;
        let revision = self.revision;
        let icon =
            self.entries[entry].glyph.render(20.0, if selected { palette.accent } else { palette.muted });
        div()
            .id(("row", row))
            .h(px(ROW))
            .flex_none()
            .mx(px(PADDING))
            .px(px(8.0))
            .rounded(px(6.0))
            .flex()
            .items_center()
            .gap(px(10.0))
            .when(selected, |row| row.bg(palette.selected))
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                if !this.current() || this.revision != revision { return; }
                if *hovered {
                    if this.held && !this.press.is_some_and(|id| this.worker.ready(id)) {
                        return;
                    }
                    this.entered |= this.held;
                    this.hovered = Some(row);
                    this.selected = row;
                } else if this.hovered == Some(row) {
                    this.hovered = None;
                }
                cx.notify();
            }))
            .on_click(cx.listener(move |this, _, _, cx| {
                if this.revision == revision { this.choose(row, false, cx); }
            }))
            .on_mouse_up(MouseButton::Right, cx.listener(move |this, _, _, cx| {
                if !this.held && this.revision == revision { this.choose(row, false, cx); }
            }))
            .child(icon)
            .child(div().flex_1().min_w(px(0.0)).truncate().child(assistant.name.clone()))
            .when(row < 9 && self.query.is_empty() && !self.searching, |el| {
                el.child(
                    div()
                        .flex_none()
                        .font(theme::mono())
                        .text_size(px(11.0))
                        .text_color(palette.muted)
                        .child((row + 1).to_string()),
                )
            })
    }
}

impl Render for PanelView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.palette;
        let list = div()
            .id("list")
            .flex_1()
            .min_h(px(0.0))
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .on_scroll(cx.listener(|this, _, window, cx| {
                if this.held {
                    this.arm_after_layout(window, cx);
                }
            }))
            .py(px(PADDING))
            .flex()
            .flex_col();
        let list = if self.listed.is_empty() {
            let message = if self.query.is_empty() { "没有适用的助手" } else { "没有匹配的助手" };
            list.child(
                div()
                    .h(px(ROW))
                    .px(px(14.0))
                    .flex()
                    .items_center()
                    .text_color(palette.muted)
                    .child(message),
            )
        } else {
            let rows: Vec<_> = self
                .listed
                .iter()
                .enumerate()
                .map(|(row, &entry)| self.row(row, entry, cx))
                .collect();
            list.children(rows)
        };
        div()
            .id("panel")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            .size_full()
            .flex()
            .flex_col()
            .bg(palette.surface)
            .text_color(palette.ink)
            .font(theme::sans())
            .text_size(px(13.0))
            .child(self.header(cx))
            .when(!self.pending, |panel| panel
                .when(self.searching, |el| el.child(div().h(px(ROW)).flex_none().px(px(8.0))
                    .child(Input::new(&self.search).appearance(false))))
                .when(!self.searching && !self.query.is_empty(), |el| el.child(
                    div().h(px(ROW)).flex_none().px(px(12.0)).flex().items_center().font(theme::mono())
                        .child(self.query.clone())))
                .when(self.keyboard_failed && self.query.is_empty() && !self.searching, |el| el.child(
                    div().h(px(ROW)).flex_none().px(px(12.0)).text_color(palette.muted)
                        .child("键盘仍在原窗口，请点击面板")))
                .child(list)
                .child(self.footer(cx)))
    }
}

/// When there is enough room horizontally, align the first action with
/// the cursor instead of putting it an entire menu height above the pointer.
fn panel_origin(anchor: Pos, size: (i32, i32), area: RECT, gap: i32, scale: f32) -> (i32,i32) {
    let (x,y) = beside(anchor,size,area,gap);
    if (x >= anchor.x + gap || x + size.0 <= anchor.x - gap)
        && y < anchor.y && size.1 > (HEADER * scale).round() as i32 {
        let first = ((HEADER + PADDING + ROW * 0.5) * scale).round() as i32;
        return clamp_in_area((x,anchor.y-first),size,area);
    }
    (x,y)
}

/// Top-left corner for a panel of `size` next to `anchor`: below and to the
/// right when there is room, otherwise flipped to the other side, and always
/// inside `area`.
pub fn beside(anchor: Pos, size: (i32, i32), area: RECT, gap: i32) -> (i32, i32) {
    let along = |at: i32, extent: i32, low: i32, high: i32| {
        let (after, before) = (at + gap, at - gap - extent);
        let chosen = if after + extent <= high {
            after
        } else if before >= low {
            before
        } else if high - after >= at - gap - low {
            // Fits on neither side: take the roomier one.
            after
        } else {
            before
        };
        chosen.clamp(low, (high - extent).max(low))
    };
    (along(anchor.x, size.0, area.left, area.right), along(anchor.y, size.1, area.top, area.bottom))
}

/// Keep a resized window inside `area` (for example when typing a filter query
/// adds the header bar while the panel sits against the bottom edge).
fn clamp_in_area(origin: (i32, i32), size: (i32, i32), area: RECT) -> (i32, i32) {
    (
        origin.0.clamp(area.left, (area.right - size.0).max(area.left)),
        origin.1.clamp(area.top, (area.bottom - size.1).max(area.top)),
    )
}

/// The header's two parts: what was captured, and how much of it.
fn summarize(content: &Content, origin: Origin) -> (String, String) {
    let (lead, detail) = match content {
        Content::Text(text) => {
            let line = text.lines().map(str::trim).find(|line| !line.is_empty()).unwrap_or("");
            let lead: String = line.split_whitespace()
                .flat_map(|word| word.chars().chain(std::iter::once(' '))).take(80).collect();
            let lead = lead.trim_end().to_string();
            (lead, format!("{} 字", text.chars().filter(|c| !c.is_whitespace()).count()))
        }
        Content::Image(image) => (
            "图片".to_string(),
            image.dimensions().map(|(w, h)| format!("{w} × {h}")).unwrap_or_default(),
        ),
        Content::Files(files) => {
            let name = files
                .first()
                .and_then(|path| path.file_name())
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            (name, if files.len() > 1 { format!("{} 个文件", files.len()) } else { String::new() })
        }
    };
    let detail = match origin {
        Origin::Selection if detail.is_empty() => "选区".to_string(),
        Origin::Selection => format!("选区 · {detail}"),
        Origin::Clipboard if detail.is_empty() => "剪贴板".to_string(),
        Origin::Clipboard => format!("剪贴板 · {detail}"),
    };
    (lead, detail)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matching_selected_text_takes_priority_without_bypassing_filters() {
        let assistants = myuri_core::config::parse_assistants(r#"
[[assistant]]
name = "通用"

[[assistant]]
name = "报错解释"
match = '^ERROR [0-9]+'

[[assistant]]
name = "报错核对"
match = '^ERROR'

[[assistant]]
name = "图片说明"
input = ["image"]
match = '.'
"#).unwrap();
        let mut entries: Vec<_> = assistants.into_iter().map(Entry::new).collect();
        let text = || Content::Text("ERROR 1234".into());
        let text_kind = Some(ContentKind::Text);
        prioritize(&mut entries, &Captured::new(text(), Origin::Selection));
        assert_eq!(ranked_rows(&entries, text_kind, ""), [1, 2, 0]);
        assert_eq!(ranked_rows(&entries, text_kind, "bc"), [1, 2]);
        assert_eq!(ranked_rows(&entries, text_kind, "ty"), [0]);
        prioritize(&mut entries, &Captured::new(text(), Origin::Clipboard));
        assert_eq!(ranked_rows(&entries, text_kind, ""), [0, 1, 2]);
        // Image-specific assistants rank above catch-all entries when an image is captured.
        prioritize(&mut entries, &Captured::default());
        assert_eq!(ranked_rows(&entries, Some(ContentKind::Image), ""), [3, 0, 1, 2]);
        // Typing a query still lets matching catch-all entries surface normally.
        assert_eq!(ranked_rows(&entries, Some(ContentKind::Image), "ty"), [0]);
    }

    #[test]
    fn resizing_near_the_bottom_edge_keeps_the_panel_inside_the_work_area() {
        assert_eq!(clamp_in_area((500, 920), (300, 160), AREA), (500, 880));
        assert_eq!(clamp_in_area((500, 300), (300, 160), AREA), (500, 300));
        assert_eq!(clamp_in_area((1700, 950), (300, 160), AREA), (1620, 880));
    }

    const AREA: RECT = RECT { left: 0, top: 0, right: 1920, bottom: 1040 };

    #[test]
    fn side_placement_preserves_row_order_and_shortens_the_first_move() {
        let (x,y) = panel_origin(Pos::new(700,650),(320,510),AREA,10,1.0);
        assert!(x >= 710 && y + 510 <= AREA.bottom);
        assert!((y + 60 - 650).abs() < 100);
    }

    #[test]
    fn the_panel_sits_below_right_of_the_cursor() {
        assert_eq!(beside(Pos::new(500, 300), (300, 400), AREA, 10), (510, 310));
    }

    #[test]
    fn the_panel_flips_instead_of_covering_the_cursor() {
        // Near the right and bottom edges it goes to the left and above.
        assert_eq!(beside(Pos::new(1800, 900), (300, 400), AREA, 10), (1490, 490));
        // Only one axis flips when only one edge is near.
        assert_eq!(beside(Pos::new(1800, 100), (300, 400), AREA, 10), (1490, 110));
    }

    #[test]
    fn the_panel_never_leaves_the_work_area() {
        // No room on either side: stay inside.
        assert_eq!(beside(Pos::new(100, 100), (300, 1000), AREA, 10), (110, 40));
        let second = RECT { left: -1280, top: 0, right: 0, bottom: 720 };
        assert_eq!(beside(Pos::new(-20, 700), (300, 400), second, 10), (-330, 290));
    }

    #[test]
    fn text_is_summarized_by_its_first_line() {
        let content = Content::Text("\n  Hello   wide\tworld  \nsecond line".into());
        assert_eq!(summarize(&content, Origin::Selection), ("Hello wide world".into(), "选区 · 24 字".into()));
        assert_eq!(
            summarize(&Content::Text("你好".into()), Origin::Clipboard),
            ("你好".into(), "剪贴板 · 2 字".into())
        );
    }

    #[test]
    fn files_and_images_are_summarized() {
        let one = Content::Files(vec!["C:\\docs\\报告.pdf".into()]);
        assert_eq!(summarize(&one, Origin::Selection), ("报告.pdf".into(), "选区".into()));
        assert_eq!(summarize(&one, Origin::Clipboard), ("报告.pdf".into(), "剪贴板".into()));
        let two = Content::Files(vec!["C:\\a.txt".into(), "C:\\b.txt".into()]);
        assert_eq!(summarize(&two, Origin::Selection), ("a.txt".into(), "选区 · 2 个文件".into()));

        let image = Content::Image(Image { format: ImageFormat::Png, bytes: Vec::new() });
        assert_eq!(summarize(&image, Origin::Selection), ("图片".into(), "选区".into()));
    }
}
