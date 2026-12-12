//! A local snapshot of one parsed Markdown table. Never edit the assistant's
//! answer or collect an image from another turn to explain uncertain cells.
use super::*;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::{ClickEvent, EntityId, Focusable, ScrollStrategy, UniformListScrollHandle};
use std::collections::BTreeSet;

const CELL: f32 = 142.0;
const GUTTER: f32 = 48.0;

fn valid_cell(value: &str) -> bool {
    !value.contains(['\t', '\r', '\n', '\0'])
}

fn uncertain(value: &str) -> bool {
    ["[?]", "[？]", "［?］", "［？］"]
        .iter()
        .any(|token| value.contains(*token))
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub(super) struct Cell(usize, usize);

impl Cell {
    fn label(self) -> String {
        let mut n = self.1 + 1;
        let mut col = String::new();
        while n != 0 {
            n -= 1;
            col.insert(0, (b'A' + (n % 26) as u8) as char);
            n /= 26;
        }
        format!("{col}{}", self.0 + 1)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Selection {
    start: Cell,
    end: Cell,
}

impl Selection {
    fn bounds(self) -> (Cell, Cell) {
        let (Cell(a, b), Cell(c, d)) = (self.start, self.end);
        (Cell(a.min(c), b.min(d)), Cell(a.max(c), b.max(d)))
    }

    fn contains(self, Cell(row, col): Cell) -> bool {
        let (Cell(top, left), Cell(bottom, right)) = self.bounds();
        (top..=bottom).contains(&row) && (left..=right).contains(&col)
    }

    fn label(self) -> String {
        let (first, last) = self.bounds();
        if first == last {
            first.label()
        } else {
            format!("{}:{}", first.label(), last.label())
        }
    }
}

#[derive(Clone)]
pub(super) struct Grid {
    rows: Vec<Vec<String>>,
    pending: BTreeSet<Cell>,
    selection: Selection,
}

impl Grid {
    pub(super) fn new(table: &TableData) -> Option<Self> {
        let columns = table.headers.len();
        if columns == 0 {
            return None;
        }
        let rows: Vec<_> = std::iter::once(&table.headers)
            .chain(&table.rows)
            .cloned()
            .collect();
        let mut pending = BTreeSet::new();
        for (r, row) in rows.iter().enumerate() {
            if row.len() != columns {
                return None;
            }
            for (c, value) in row.iter().enumerate() {
                if !valid_cell(value) {
                    return None;
                }
                if uncertain(value) {
                    pending.insert(Cell(r, c));
                }
            }
        }
        let selection = Selection {
            start: Cell(0, 0),
            end: Cell(rows.len() - 1, columns - 1),
        };
        Some(Self {
            rows,
            selection,
            pending,
        })
    }

    fn all(&self) -> Selection {
        Selection {
            start: Cell(0, 0),
            end: Cell(self.rows.len() - 1, self.rows[0].len() - 1),
        }
    }

    fn select(&mut self, cell: Cell, extend: bool) {
        if !self.all().contains(cell) {
            return;
        }
        if !extend {
            self.selection.start = cell;
        }
        self.selection.end = cell;
    }

    fn current(&self) -> &str {
        let Cell(row, col) = self.selection.end;
        &self.rows[row][col]
    }

    fn confirm_cell(&mut self, value: String) -> Result<(), &'static str> {
        if self.selection.start != self.selection.end {
            return Err("请只选一个单元格");
        }
        if !valid_cell(&value) {
            return Err("单元格不能含制表符、换行或空字符");
        }
        let at = self.selection.end;
        self.rows[at.0][at.1] = value;
        self.pending.remove(&at);
        Ok(())
    }

    fn unresolved(&self) -> Option<Cell> {
        self.pending
            .iter()
            .copied()
            .find(|&c| self.selection.contains(c))
    }

    pub(super) fn copy_text(&self) -> Result<String, Cell> {
        if let Some(cell) = self.unresolved() {
            return Err(cell);
        }
        let (Cell(top, left), Cell(bottom, right)) = self.selection.bounds();
        let mut text = String::new();
        for r in top..=bottom {
            if r != top {
                text.push_str("\r\n");
            }
            text.push_str(&self.rows[r][left..=right].join("\t"));
        }
        Ok(text)
    }
}

#[derive(Clone)]
struct Source {
    owner: WeakEntity<ChatView>,
    reply: EntityId,
}

impl Source {
    fn images(&self, cx: &App) -> Vec<MediaImage> {
        let Some(owner) = self.owner.upgrade() else {
            return Vec::new();
        };
        let chat = owner.read(cx);
        let Some(index) = chat.messages.iter().position(|m| {
            m.view
                .as_ref()
                .is_some_and(|view| view.entity_id() == self.reply)
        }) else {
            return Vec::new();
        };
        let operation = chat.messages[index].receipt.operation;
        if operation == 0 {
            return Vec::new();
        }
        chat.messages[..index]
            .iter()
            .rev()
            .take_while(|m| m.receipt.operation == operation)
            .find(|m| m.role == Role::User)
            .map(|user| user.thumbs.iter().flatten().cloned().collect())
            .unwrap_or_default()
    }
}

pub(super) fn actions(data: &TableData, reply: EntityId) -> gpui_kit::AnyElement {
    let Some(grid) = Grid::new(data) else {
        return copy_button("复制 Markdown", data.markdown.clone().into()).into_any_element();
    };
    // Both actions share one parsed snapshot. Materialize TSV only on copy.
    let grid = Arc::new(grid);
    let clear = grid.pending.is_empty();
    let label = if clear {
        "选区核对"
    } else {
        "核对疑点后复制 TSV"
    };
    div()
        .flex()
        .items_center()
        .gap(px(5.0))
        .when(clear, |row| {
            let snapshot = grid.clone();
            row.child(
                block_button("copy-block", "复制 TSV").on_click(move |_, _, cx| {
                    if let Ok(text) = snapshot.copy_text() {
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                    }
                }),
            )
        })
        .child(
            block_button("inspect-table", label).on_click(move |_, window, cx| {
                open((*grid).clone(), reply, window, cx);
            }),
        )
        .into_any_element()
}

fn open(grid: Grid, reply: EntityId, window: &mut Window, cx: &mut App) {
    let owner = window
        .root::<gpui_kit::base::Root>()
        .flatten()
        .and_then(|root| root.read(cx).view().clone().downcast::<ChatView>().ok());
    let source = owner.as_ref().map(|owner| Source {
        owner: owner.downgrade(),
        reply,
    });
    let display = window.display(cx);
    let id = display.as_ref().map(|d| d.id());
    let has_image = source.as_ref().is_some_and(|s| !s.images(cx).is_empty());
    let max = display
        .as_ref()
        .map(|d| d.bounds().size)
        .unwrap_or(size(px(1080.0), px(740.0)));
    let width = (if has_image { 1060.0_f32 } else { 790.0_f32 })
        .min((f32::from(max.width) - 50.0).max(440.0));
    let height = 620.0_f32.min((f32::from(max.height) - 90.0).max(360.0));
    let options = WindowOptions {
        titlebar: Some(TitlebarOptions {
            title: Some("核对表格".into()),
            ..Default::default()
        }),
        display_id: id,
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            id,
            size(px(width), px(height)),
            cx,
        ))),
        window_min_size: Some(size(px(440.0), px(360.0))),
        ..Default::default()
    };
    let pin = owner
        .filter(|view| !view.read(cx).keep_open && view.read(cx).assistant.window.close_on_blur);
    if let Some(view) = &pin {
        view.update(cx, |this, cx| {
            this.keep_open = true;
            cx.notify();
        });
    }
    let restore = pin.as_ref().map(|view| view.downgrade());
    if gpui_kit::open_window(options, cx, move |window, cx| {
        cx.new(|cx| {
            if let Some(view) = restore {
                cx.on_release(move |_, cx| {
                    let _ = view.update(cx, |this, cx| {
                        this.keep_open = false;
                        cx.notify();
                    });
                })
                .detach();
            }
            Review::new(grid, source, window, cx)
        })
    })
    .is_err()
    {
        if let Some(view) = pin {
            view.update(cx, |this, cx| {
                this.keep_open = false;
                cx.notify();
            });
        }
        crate::events::post(crate::events::UiMsg::InputNotice(
            "未能打开本地核对窗口".into(),
        ));
    }
}

struct Review {
    grid: Grid,
    source: Option<Source>,
    preview: usize,
    zoom: bool,
    field: Entity<InputState>,
    vertical: UniformListScrollHandle,
    first_column: usize,
    resume: Option<Selection>,
    notice: String,
    _subscriptions: Vec<Subscription>,
}

impl Review {
    fn new(
        grid: Grid,
        source: Option<Source>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let field = cx.new(|cx| InputState::new(window, cx).placeholder("空格，可在这里校正"));
        let handle = Window::window_handle(window);
        let subscriptions = vec![
            cx.subscribe_in(&field, window, |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { shift: false, .. }) {
                    this.confirm(window, cx);
                }
            }),
            cx.observe_keystrokes(move |this, event, window, cx| {
                if Window::window_handle(window) != handle {
                    return;
                }
                let key = &event.keystroke;
                let m = key.modifiers;
                let editing = this.field.read(cx).focus_handle(cx).is_focused(window);
                if key.key.as_str() == "escape" && !m.modified() {
                    if editing || this.dirty(cx) {
                        this.fill(window, cx);
                    } else {
                        window.remove_window();
                    }
                    return;
                }
                if editing {
                    return;
                }
                if m.control && m.number_of_modifiers() == 1 {
                    match key.key.as_str() {
                        "c" => this.copy(window, cx),
                        "a" => this.all(window, cx),
                        _ => {}
                    }
                    return;
                }
                if m.modified() && !(m.shift && m.number_of_modifiers() == 1) {
                    return;
                }
                let Cell(r, c) = this.grid.selection.end;
                let next = match key.key.as_str() {
                    "up" => Cell(r.saturating_sub(1), c),
                    "down" => Cell(r + 1, c),
                    "left" => Cell(r, c.saturating_sub(1)),
                    "right" => Cell(r, c + 1),
                    _ => return,
                };
                this.choose(next, m.shift, true, window, cx);
            }),
        ];
        let mut view = Self {
            grid,
            source,
            field,
            preview: 0,
            zoom: false,
            first_column: 0,
            resume: None,
            vertical: UniformListScrollHandle::new(),
            notice: String::new(),
            _subscriptions: subscriptions,
        };
        view.fill(window, cx);
        view
    }

    fn single(&self) -> bool {
        self.grid.selection.start == self.grid.selection.end
    }

    fn dirty(&self, cx: &App) -> bool {
        self.single() && &*self.field.read(cx).value() != self.grid.current()
    }

    fn ready(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.dirty(cx) {
            return true;
        }
        self.notice = "请先确认或还原本格".into();
        cx.notify();
        false
    }

    fn fill(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = if self.single() {
            self.grid.current()
        } else {
            ""
        };
        self.field
            .update(cx, |field, cx| field.set_value(text.to_owned(), window, cx));
        if self.field.read(cx).focus_handle(cx).is_focused(window) {
            window.blur(cx);
        }
        self.notice.clear();
        cx.notify();
    }

    fn all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.ready(cx) {
            return;
        }
        self.resume = None;
        self.grid.selection = self.grid.all();
        self.fill(window, cx);
    }

    fn choose(
        &mut self,
        cell: Cell,
        extend: bool,
        reveal: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.grid.all().contains(cell) || !self.ready(cx) {
            return;
        }
        self.resume = None;
        self.grid.select(cell, extend);
        if reveal {
            self.first_column = cell.1;
            self.vertical.scroll_to_item(cell.0, ScrollStrategy::Center);
        }
        self.fill(window, cx);
    }

    fn inspect(&mut self, cell: Cell, window: &mut Window, cx: &mut Context<Self>) {
        if !self.ready(cx) {
            return;
        }
        let prior = self.resume.unwrap_or(self.grid.selection);
        self.choose(cell, false, true, window, cx);
        self.resume = Some(prior);
        self.notice = format!("请核对 {}，可修改或保留原文", cell.label());
    }

    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let label = self.grid.selection.label();
        match self
            .grid
            .confirm_cell(self.field.read(cx).value().to_string())
        {
            Ok(()) => {
                if let Some(prior) = self.resume.take() {
                    self.grid.selection = prior;
                }
                self.fill(window, cx);
                self.notice = format!("已确认 {label}，仅本窗口有效");
            }
            Err(message) => self.notice = message.into(),
        }
        cx.notify();
    }

    fn copy(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.ready(cx) {
            return;
        }
        match self.grid.copy_text() {
            Err(cell) => self.inspect(cell, window, cx),
            Ok(text) => {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
                self.notice = format!("已复制 {}", self.grid.selection.label());
                cx.notify();
            }
        }
    }

    // Uniform rows and a viewport-sized group of columns keep a large table
    // from allocating controls for every cell on each pointer/keyboard event.
    fn sheet(
        &mut self,
        width: f32,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let columns = self.grid.rows[0].len();
        let count = (((width - GUTTER) / CELL).floor() as usize).clamp(1, columns);
        self.first_column = self.first_column.min(columns - count);
        let start = self.first_column;
        let end = start + count;
        let cell_width = ((width - GUTTER) / count as f32).max(1.);
        let rows = cx.processor(
            move |this: &mut Self, range: std::ops::Range<usize>, _, cx| {
                range
                    .map(|r| {
                        let mut row = div().h(px(34.)).w_full().flex().items_center().child(
                            div()
                                .flex_none()
                                .w(px(GUTTER))
                                .text_color(p.muted)
                                .child((r + 1).to_string()),
                        );
                        for c in start..end {
                            let at = Cell(r, c);
                            let pending = this.grid.pending.contains(&at);
                            let active = this.grid.selection.end == at;
                            let selected = this.grid.selection.contains(at);
                            row = row.child(
                                div()
                                    .id(("review-cell", r * columns + c))
                                    .flex_none()
                                    .w(px(cell_width))
                                    .h_full()
                                    .px(px(7.))
                                    .border_1()
                                    .border_color(if active { p.accent } else { p.hairline })
                                    .bg(if selected {
                                        p.accent_wash
                                    } else if r == 0 {
                                        p.selected
                                    } else {
                                        p.raised
                                    })
                                    .flex()
                                    .items_center()
                                    .cursor_pointer()
                                    .when(r == 0, |el| el.font_weight(FontWeight::MEDIUM))
                                    .when(pending, |el| el.text_color(p.accent).underline())
                                    .hover(move |s| s.border_color(p.accent))
                                    .child(div().truncate().child(this.grid.rows[r][c].clone()))
                                    .on_click(cx.listener(
                                        move |this, event: &ClickEvent, window, cx| {
                                            this.choose(
                                                at,
                                                event.modifiers().shift,
                                                false,
                                                window,
                                                cx,
                                            );
                                        },
                                    )),
                            );
                        }
                        row
                    })
                    .collect::<Vec<_>>()
            },
        );
        let mut labels = div().flex().items_center().pl(px(GUTTER)).flex_none();
        for c in start..end {
            let mut label = Cell(0, c).label();
            label.pop();
            labels = labels.child(
                div()
                    .flex_none()
                    .w(px(cell_width))
                    .pl(px(8.))
                    .text_color(p.muted)
                    .child(label),
            );
        }
        div()
            .flex_1()
            .min_w(px(0.))
            .min_h(px(0.))
            .flex()
            .flex_col()
            .gap(px(4.))
            .when(count < columns, |el| {
                el.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .flex_none()
                        .child(
                            media_button("prev-columns", "前几列", p).on_click(cx.listener(
                                move |this, _, _, cx| {
                                    this.first_column = start.saturating_sub(count);
                                    cx.notify();
                                },
                            )),
                        )
                        .child(div().flex_1().truncate().child(format!(
                            "{}–{} / {columns}",
                            start + 1,
                            end
                        )))
                        .child(
                            media_button("next-columns", "后几列", p).on_click(cx.listener(
                                move |this, _, _, cx| {
                                    this.first_column = end.min(columns - count);
                                    cx.notify();
                                },
                            )),
                        ),
                )
            })
            .child(labels)
            .child(
                gpui_kit::uniform_list("review-rows", self.grid.rows.len(), rows)
                    .track_scroll(&self.vertical)
                    .flex_1()
                    .h_full(),
            )
    }

    fn original(
        &self,
        image: &MediaImage,
        index: usize,
        total: usize,
        width: f32,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let (w, h) = image.dimensions();
        let x = if self.zoom {
            (w as f32).max(width * 2.)
        } else {
            width
        };
        let y = x * h as f32 / (w.max(1) as f32);
        div()
            .w(px(width))
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(5.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .flex_none()
                    .child(div().flex_1().min_w(px(0.)).truncate().child(format!(
                        "本次原图 {}/{}",
                        index + 1,
                        total
                    )))
                    .child(
                        media_button(
                            "zoom-source",
                            if self.zoom { "适应宽度" } else { "放大" },
                            p,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.zoom = !this.zoom;
                            cx.notify();
                        })),
                    )
                    .when(total > 1, |el| {
                        el.child(media_button("next-source", "换图", p).on_click(cx.listener(
                            move |this, _, _, cx| {
                                this.preview = (index + 1) % total;
                                this.zoom = false;
                                cx.notify();
                            },
                        )))
                    }),
            )
            .child(
                div()
                    .id(("review-source", index * 2 + self.zoom as usize))
                    .flex_1()
                    .min_h(px(0.))
                    .overflow_x_scroll()
                    .overflow_y_scroll()
                    .child(img(image.gpui.clone()).w(px(x)).h(px(y)).flex_none()),
            )
    }
}

impl Render for Review {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = theme::palette(gpui_kit::component::theme::Theme::global(cx).is_dark());
        let images = self
            .source
            .as_ref()
            .map(|s| s.images(cx))
            .unwrap_or_default();
        let index = self.preview.min(images.len().saturating_sub(1));
        let width = f32::from(window.viewport_size().width) - 28.;
        let image_width = if images.is_empty() {
            0.
        } else {
            (width * 0.4).min(520.)
        };
        let mut body = div().flex().flex_1().min_h(px(0.)).gap(px(12.));
        if let Some(image) = images.get(index) {
            body = body.child(self.original(image, index, images.len(), image_width, p, cx));
        }
        body = body.child(self.sheet(
            width - image_width - if images.is_empty() { 0. } else { 12. },
            p,
            cx,
        ));
        let pending = self.grid.pending.len();
        let next = self
            .grid
            .unresolved()
            .or_else(|| self.grid.pending.first().copied());
        let status = if self.notice.is_empty() {
            "修改仅限此窗口，关闭即丢弃".to_string()
        } else {
            self.notice.clone()
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .p(px(14.))
            .gap(px(8.))
            .bg(p.surface)
            .font(theme::sans())
            .text_size(px(13.))
            .text_color(p.ink)
            .child(
                div()
                    .flex()
                    .items_center()
                    .flex_none()
                    .gap(px(6.))
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .font_weight(FontWeight::MEDIUM)
                            .child(format!("选区 {}", self.grid.selection.label())),
                    )
                    .when_some(next, |el, cell| {
                        el.child(
                            div()
                                .text_color(p.accent)
                                .child(format!("{pending} 处待核对")),
                        )
                        .child(
                            media_button("check-next", "查看疑点", p).on_click(cx.listener(
                                move |this, _, window, cx| this.inspect(cell, window, cx),
                            )),
                        )
                    })
                    .child(
                        media_button("all-cells", "全选含表头", p)
                            .on_click(cx.listener(|this, _, window, cx| this.all(window, cx))),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .text_size(px(12.))
                    .text_color(p.muted)
                    .child("单击选格，按住 Shift 再选另一角可框选。首行是表头。"),
            )
            .child(body)
            .when(self.single(), |el| {
                el.child(
                    div()
                        .flex()
                        .items_center()
                        .flex_none()
                        .gap(px(5.))
                        .child(self.grid.selection.end.label())
                        .child(div().flex_1().min_w(px(0.)).child(Input::new(&self.field)))
                        .child(
                            media_button("reset-cell", "还原", p)
                                .on_click(cx.listener(|this, _, window, cx| this.fill(window, cx))),
                        )
                        .child(
                            media_button("check-cell", "确认本格", p)
                                .text_color(p.accent)
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.confirm(window, cx)),
                                ),
                        ),
                )
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .flex_none()
                    .gap(px(6.))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .text_size(px(12.))
                            .text_color(p.muted)
                            .child(status),
                    )
                    .child(
                        media_button("copy-range", "确认并复制所选 TSV", p)
                            .bg(p.primary)
                            .text_color(p.primary_ink)
                            .hover(move |s| s.bg(p.primary).underline())
                            .on_click(cx.listener(|this, _, window, cx| this.copy(window, cx))),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> TableData {
        TableData {
            headers: vec!["地区".into(), "数量".into(), "代号".into()],
            rows: vec![
                vec!["沪".into(), "".into(), "A|B".into()],
                vec!["京".into(), " 01 ".into(), "甲乙".into()],
            ],
            ..Default::default()
        }
    }

    #[test]
    fn copy_exact_rect_in_either_direction_and_keep_header_only_when_selected() {
        let mut grid = Grid::new(&sample()).unwrap();
        assert_eq!(
            grid.copy_text().unwrap(),
            "地区\t数量\t代号\r\n沪\t\tA|B\r\n京\t 01 \t甲乙"
        );
        grid.select(Cell(2, 2), false);
        assert_eq!(grid.copy_text().unwrap(), "甲乙");
        grid.select(Cell(1, 1), true);
        assert_eq!(grid.selection.label(), "B2:C3");
        assert_eq!(grid.copy_text().unwrap(), "\tA|B\r\n 01 \t甲乙");
        grid.select(Cell(1, 1), false);
        grid.select(Cell(2, 2), true);
        assert_eq!(grid.copy_text().unwrap(), "\tA|B\r\n 01 \t甲乙");
        assert_eq!(Cell(11, 26).label(), "AA12");
    }

    #[test]
    fn unresolved_ocr_only_blocks_its_own_range_and_confirmation_edits_a_local_snapshot() {
        let mut data = sample();
        data.rows[0][0] = "[?]".into();
        data.rows[1][1] = "0［？］".into();
        let mut grid = Grid::new(&data).unwrap();
        assert_eq!(grid.copy_text(), Err(Cell(1, 0)));
        grid.select(Cell(2, 2), false);
        assert_eq!(grid.copy_text().unwrap(), "甲乙");
        grid.select(Cell(1, 0), false);
        for invalid in ["\t", "\n", "\r", "\0"] {
            assert!(grid.confirm_cell(invalid.into()).is_err());
            assert_eq!(grid.copy_text(), Err(Cell(1, 0)));
        }
        grid.confirm_cell("沪".into()).unwrap();
        grid.selection = grid.all();
        assert_eq!(grid.copy_text(), Err(Cell(2, 1)));
        grid.select(Cell(2, 1), false);
        grid.confirm_cell("0［？］".into()).unwrap();
        grid.selection = grid.all();
        assert_eq!(
            grid.copy_text().unwrap(),
            "地区\t数量\t代号\r\n沪\t\tA|B\r\n京\t0［？］\t甲乙"
        );
        assert_eq!(data.rows[0][0], "[?]");
    }

    #[test]
    fn malformed_tables_do_not_enter_review() {
        assert!(Grid::new(&TableData::default()).is_none());
        let mut data = sample();
        data.rows[0][1] = "x\ty".into();
        assert!(Grid::new(&data).is_none());
        data.rows[0].pop();
        data.rows[0][1].clear();
        assert!(Grid::new(&data).is_none());
    }
}
