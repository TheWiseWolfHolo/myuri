//! Local document review. Only the checked immutable excerpts become model
//! input. File names, paths, hashes and preview images stay in this window.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use gpui_kit::component::input::{Input, InputState, Textarea, TextareaState};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    App, AppContext, Bounds, Context, Div, Entity, InteractiveElement, IntoElement, ParentElement,
    PathPromptOptions, Render, StatefulInteractiveElement, Styled, TitlebarOptions, Window,
    WindowBounds, WindowOptions, div, img, px, size,
};
use myuri_core::config::Assistant;
use myuri_core::documents::{self, Excerpt};
use myuri_core::gesture::Pos;
use sha2::{Digest, Sha256};

use crate::events::{self, UiMsg};
use crate::imageview::MediaImage;
use crate::settings::{boxed, button};
use crate::theme::{self, Palette};
use crate::win;

mod ocr;

#[derive(Clone)]
enum Piece {
    Local(Excerpt),
    Manual {
        id: String,
        text: String,
        original: Option<Arc<Excerpt>>,
    },
}

impl Piece {
    fn id(&self) -> &str {
        match self {
            Self::Local(item) => &item.id,
            Self::Manual { id, .. } => id,
        }
    }

    fn source(&self) -> &str {
        match self {
            Self::Local(item) => &item.source,
            Self::Manual {
                original: Some(item),
                ..
            } => &item.source,
            Self::Manual { original: None, .. } => "手动片段",
        }
    }

    fn text(&self) -> &str {
        match self {
            Self::Local(item) => &item.text,
            Self::Manual { text, .. } => text,
        }
    }

    fn original(&self) -> Option<&Excerpt> {
        match self {
            Self::Local(item) => Some(item),
            Self::Manual { original, .. } => original.as_deref(),
        }
    }

    fn label(&self) -> String {
        let corrected = matches!(
            self,
            Self::Manual {
                original: Some(_),
                ..
            }
        );
        let mark = if corrected { " · 人工校正" } else { "" };
        format!("[{}] {}{mark}", self.id(), self.source())
    }
}

#[derive(Clone)]
pub struct Source {
    pub name: String,
    pub issue: Option<&'static str>,
    pub allowed: Arc<AtomicBool>,
}

impl Source {
    fn active(&self) -> bool {
        self.allowed.load(Ordering::Acquire)
    }
}

const INVALIDATED: &str = "助手或读取权限已变化，材料仍在本机，未继续读取或发送";

#[derive(Clone)]
pub struct Selection {
    source: Source,
    pieces: Arc<[Piece]>,
    dark: bool,
}

impl Selection {
    pub fn references(&self) -> Vec<String> {
        self.pieces
            .iter()
            .map(|part| part.id().to_string())
            .collect()
    }

    pub(crate) fn allowed(&self) -> bool { self.source.active() }

    pub fn source(&self) -> String {
        format!("已选材料 · {}", self.source.name)
    }

    pub fn issue(&self) -> Option<&'static str> {
        self.source.issue
    }

    pub fn material(&self) -> Result<String, String> {
        if !self.source.active() {
            return Err(INVALIDATED.into());
        }
        let mut text = String::new();
        let mut ids = BTreeSet::new();
        let mut length = 0;
        for part in self.pieces.iter() {
            if !ids.insert(part.id()) {
                return Err(format!("引用编号 {} 重复，请重新选择", part.id()));
            }
            let label = part.label();
            length += label.chars().count() + part.text().chars().count() + 3;
            if length > documents::MAX_CHARS {
                return Err("材料总计超过 10 万字，请减少所选片段".into());
            }
            text.push_str(&label);
            text.push('\n');
            text.push_str(part.text());
            text.push_str("\n\n");
        }
        if text.is_empty() {
            return Err("请先勾选正文".into());
        }
        Ok(text)
    }

    pub fn open(&self, id: &str, cx: &mut App) {
        if let Some(part) = self.pieces.iter().find(|item| item.id() == id) {
            show_evidence(part.clone(), self.dark, self.source.clone(), cx);
        }
    }

    fn verify(&self, cancel: &AtomicBool) -> Result<(), String> {
        let mut versions = BTreeMap::new();
        for part in self.pieces.iter() {
            if !self.source.active() {
                return Err(INVALIDATED.into());
            }
            if cancel.load(Ordering::Acquire) {
                return Err("已取消核对".into());
            }
            if let Some(item) = part.original() {
                let same = match versions.get(&item.path) {
                    Some(digest) => digest == &item.digest,
                    None => {
                        versions.insert(&item.path, item.digest);
                        win::local_file(&item.path) && item.unchanged()
                    }
                };
                if !same {
                    return Err(format!("[{}] 原文件已变化或无法核对，请重新预览", item.id));
                }
            }
        }
        Ok(())
    }
}

fn is_pdf(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"))
}

fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || "无法识别的文件".into(),
        |name| name.to_string_lossy().into_owned(),
    )
}

fn options(title: &str, width: f32, height: f32, cx: &App) -> WindowOptions {
    WindowOptions {
        titlebar: Some(TitlebarOptions {
            title: Some(title.to_owned().into()),
            ..Default::default()
        }),
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(width), px(height)),
            cx,
        ))),
        window_min_size: Some(size(px(540.0), px(400.0))),
        ..Default::default()
    }
}

pub fn select(
    files: Vec<PathBuf>,
    assistant: Assistant,
    anchor: Pos,
    dark: bool,
    source: Source,
    cx: &mut App,
) {
    let opts = options("选择问答材料", 870.0, 650.0, cx);
    if gpui_kit::open_window(opts, cx, |window, cx| {
        cx.new(|cx| Review::new(files, assistant, anchor, dark, source, window, cx))
    })
    .is_err()
    {
        events::post(UiMsg::InputNotice("无法打开材料窗口，未发送文件".into()));
    }
}

struct Review {
    source: Source,
    files: Vec<PathBuf>,
    labels: BTreeMap<usize, char>,
    current: Option<usize>,
    assistant: Assistant,
    anchor: Pos,
    dark: bool,
    range: Entity<InputState>,
    manual: Entity<TextareaState>,
    language: Entity<InputState>,
    tabular: bool,
    manual_number: usize,
    correcting: Option<Arc<Excerpt>>,
    parts: Vec<Piece>,
    checked: BTreeSet<String>,
    job: Option<Arc<AtomicBool>>,
    note: String,
}

impl Drop for Review {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl Review {
    fn new(
        files: Vec<PathBuf>,
        assistant: Assistant,
        anchor: Pos,
        dark: bool,
        source: Source,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let range = cx.new(|cx| InputState::new(window, cx).placeholder("1-3,5 或 *"));
        let manual = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(4, 10)
                .placeholder("在这里输入或粘贴要引用的片段")
        });
        let language =
            cx.new(|cx| InputState::new(window, cx).placeholder("系统语言，或 zh-Hans、en-US"));
        let current = (!files.is_empty()).then_some(0);
        if current.is_none() {
            manual.update(cx, |entry, cx| entry.focus(window, cx));
        }
        Self {
            source,
            files,
            labels: BTreeMap::new(),
            current,
            assistant,
            anchor,
            dark,
            range,
            manual,
            manual_number: 0,
            correcting: None,
            language,
            tabular: false,
            parts: Vec::new(),
            checked: BTreeSet::new(),
            job: None,
            note: "尚未读取正文。预览只在本机处理，勾选后加入提问。".into(),
        }
    }

    fn cancel(&mut self) {
        if let Some(token) = self.job.take() {
            token.store(true, Ordering::Release);
        }
    }

    fn add_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.source.active() {
            self.note = INVALIDATED.into();
            return cx.notify();
        }
        if self.job.is_some() {
            return;
        }
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("添加问答材料".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = picker.await else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                if this.job.is_some() {
                    return;
                }
                let first = this.files.len();
                for path in paths {
                    if !this.files.contains(&path) {
                        this.files.push(path);
                    }
                }
                if this.files.len() > first {
                    this.current = Some(first);
                    this.range.update(cx, |field, cx| {
                        field.set_value("", window, cx);
                        field.focus(window, cx);
                    });
                    this.note = "已添加文件，指定范围后再预览".into();
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn preview(&mut self, recognize: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !self.source.active() {
            self.note = INVALIDATED.into();
            return cx.notify();
        }
        if self.job.is_some() {
            return;
        }
        if self.parts.len() >= 500
            || self.parts.iter().map(|p| p.text().len()).sum::<usize>() > 8 * 1024 * 1024
        {
            self.note = "预览内容较多，请先移除不需要的片段".into();
            return cx.notify();
        }
        let Some(index) = self.current else {
            let text = self.manual.read(cx).value().to_string();
            if text.trim().is_empty() || text.chars().count() > documents::MAX_CHARS {
                self.note = "请输入不超过 10 万字的正文".into();
                return cx.notify();
            }
            self.manual_number += 1;
            self.parts.push(Piece::Manual {
                id: format!("M{}", self.manual_number),
                original: self.correcting.take(),
                text,
            });
            self.manual
                .update(cx, |field, cx| field.set_value("", window, cx));
            self.note = "已添加手动片段，核对后请勾选".into();
            return cx.notify();
        };
        let spec = self.range.read(cx).value().trim().to_string();
        if spec.is_empty() {
            self.note = "请先指定页码或行号，* 表示全部".into();
            return cx.notify();
        }
        let Some(label) = self
            .labels
            .get(&index)
            .copied()
            .or_else(|| ('A'..='Z').filter(|ch| *ch != 'M').nth(self.labels.len()))
        else {
            self.note = "单次最多处理 25 份文件，请分批提问".into();
            return cx.notify();
        };
        let path = self.files[index].clone();
        let language = self.language.read(cx).value().trim().to_string();
        let tabular = self.tabular;
        let token = Arc::new(AtomicBool::new(false));
        self.job = Some(token.clone());
        self.note = if recognize {
            "正在用 Windows 本地 OCR 识别"
        } else {
            "正在提取选中的正文"
        }
        .into();
        let source = self.source.clone();
        cx.spawn(async move |this, cx| {
            let stop = token.clone();
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    if !source.active() {
                        return Err(INVALIDATED.into());
                    }
                    if !win::local_file(&path) {
                        return Err("仅预览本机普通文件。请先选择本地副本".into());
                    }
                    if stop.load(Ordering::Acquire) {
                        return Err("已取消".into());
                    }
                    if recognize {
                        ocr::extract(
                            &path,
                            label,
                            &spec,
                            || !source.active() || stop.load(Ordering::Acquire),
                            &language,
                            tabular,
                        )
                    } else {
                        documents::select(&path, label, &spec, || {
                            !source.active() || stop.load(Ordering::Acquire)
                        })
                    }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if token.load(Ordering::Acquire) {
                    return;
                }
                this.job = None;
                if !this.source.active() {
                    this.note = INVALIDATED.into();
                    return cx.notify();
                }
                match outcome {
                    Err(error) => this.note = error,
                    Ok(batch) => {
                        this.labels.insert(index, label);
                        let count = batch.items.len();
                        this.checked.retain(|id| !batch.requested.contains(id));
                        this.parts
                            .retain(|part| !batch.requested.contains(part.id()));
                        this.parts.extend(batch.items.into_iter().map(Piece::Local));
                        let help = if recognize && tabular {
                            "列间隔按字距推断，请核对原图和空单元格"
                        } else if recognize {
                            "本地 OCR 可能误识数字和标点，请核对原页"
                        } else {
                            "重新提取的片段需要重新勾选"
                        };
                        this.note = format!("预览 {count} 段，{help}");
                        if !batch.issues.is_empty() {
                            this.note.push_str("。未加入的部分为 ");
                            this.note.push_str(&batch.issues.join("、"));
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.job.is_some() {
            return;
        }
        let selected: Vec<_> = self
            .parts
            .iter()
            .filter(|part| self.checked.contains(part.id()))
            .cloned()
            .collect();
        let document = Selection {
            source: self.source.clone(),
            pieces: selected.into(),
            dark: self.dark,
        };
        if let Err(error) = document.material() {
            self.note = error;
            return cx.notify();
        }
        let token = Arc::new(AtomicBool::new(false));
        self.job = Some(token.clone());
        self.note = "正在核对文件版本".into();
        let verify = document.clone();
        let stop = token.clone();
        let work = cx
            .background_executor()
            .spawn(async move { verify.verify(&stop) });
        cx.spawn_in(window, async move |this, cx| {
            let result = work.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if token.load(Ordering::Acquire) {
                    return;
                }
                this.job = None;
                if let Err(error) = result {
                    this.note = error;
                    return cx.notify();
                }
                if !this.source.active() {
                    this.note = INVALIDATED.into();
                    return cx.notify();
                }
                events::post(UiMsg::Document {
                    assistant: this.assistant.clone(),
                    anchor: this.anchor,
                    document,
                });
                window.remove_window();
            });
        })
        .detach();
        cx.notify();
    }

    fn file_list(&self, p: Palette, cx: &mut Context<Self>) -> Div {
        let choices = self.files.iter().enumerate().map(|(index, path)| {
            let label = self
                .labels
                .get(&index)
                .map(|id| format!("{id}   "))
                .unwrap_or_default();
            div()
                .id(("doc-source", index))
                .h(px(32.0))
                .flex_none()
                .flex()
                .items_center()
                .rounded(px(6.0))
                .px(px(9.0))
                .cursor_pointer()
                .when(self.current == Some(index), |el| el.bg(p.selected))
                .hover(move |el| el.bg(p.accent_wash))
                .child(
                    div()
                        .truncate()
                        .child(format!("{label}{}", file_name(path))),
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    if this.current == Some(index) || this.job.is_some() {
                        return;
                    }
                    this.current = Some(index);
                    this.range
                        .update(cx, |field, cx| field.set_value("", window, cx));
                    cx.notify();
                }))
        });
        let pdf = self.current.is_some_and(|index| is_pdf(&self.files[index]));
        div()
            .w(px(240.0))
            .flex_none()
            .h_full()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .pr(px(14.0))
            .border_r_1()
            .border_color(p.hairline)
            .child(
                div()
                    .flex()
                    .justify_between()
                    .items_center()
                    .child(div().text_color(p.muted).child("材料来源"))
                    .child(
                        button("doc-add", "添加文件", false, p).on_click(
                            cx.listener(|this, _, window, cx| this.add_files(window, cx)),
                        ),
                    ),
            )
            .child(
                div()
                    .id("doc-files")
                    .overflow_y_scroll()
                    .flex_1()
                    .min_h(px(32.0))
                    .flex()
                    .flex_col()
                    .children(choices),
            )
            .child(
                button("doc-manual", "手动添加片段", false, p).on_click(cx.listener(
                    |this, _, window, cx| {
                        if this.job.is_some() {
                            return;
                        }
                        this.current = None;
                        this.manual.update(cx, |field, cx| field.focus(window, cx));
                        cx.notify();
                    },
                )),
            )
            .when(self.current.is_some(), |el| {
                el.child(div().text_color(p.muted).child(if pdf {
                    "PDF 页码 · 一次最多 20 页"
                } else {
                    "UTF-8 文本行号 · 支持代码、Markdown"
                }))
                .child(boxed(Input::new(&self.range).appearance(false), p))
            })
            .when(pdf, |el| {
                el.child(div().text_color(p.muted).child("本地 OCR 语言和排版"))
                    .child(boxed(Input::new(&self.language).appearance(false), p))
                    .child(
                        button(
                            "doc-table",
                            if self.tabular {
                                "表格草稿 · TSV"
                            } else {
                                "按原行识别"
                            },
                            false,
                            p,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            if this.job.is_none() {
                                this.tabular = !this.tabular;
                                cx.notify();
                            }
                        })),
                    )
            })
            .when(self.current.is_none(), |el| {
                el.children(self.correcting.as_ref().map(|item| {
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(format!("校正 [{}]", item.id))
                        .child(button("detach-source", "转为独立片段", false, p).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.correcting = None;
                                cx.notify();
                            }),
                        ))
                }))
                .child(boxed(Textarea::new(&self.manual).appearance(false), p))
            })
            .child(
                div()
                    .flex()
                    .gap(px(8.0))
                    .child(button("doc-preview", "预览", false, p).on_click(
                        cx.listener(|this, _, window, cx| this.preview(false, window, cx)),
                    ))
                    .when(pdf, |row| {
                        row.child(button("doc-ocr", "本地 OCR", false, p).on_click(
                            cx.listener(|this, _, window, cx| this.preview(true, window, cx)),
                        ))
                    }),
            )
    }

    fn excerpts(&self, p: Palette, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let rows = self.parts.iter().enumerate().map(|(index, piece)| {
            let id = piece.id().to_owned();
            let selected = self.checked.contains(&id);
            let label = piece.label();
            let text: String = piece.text().chars().take(600).collect();
            let clipped = text.len() < piece.text().len();
            div()
                .flex_none()
                .px(px(12.0))
                .py(px(10.0))
                .rounded(px(7.0))
                .border_1()
                .border_color(if selected { p.accent } else { p.hairline })
                .bg(p.raised)
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            div()
                                .id(("doc-check", index))
                                .flex_1()
                                .min_w(px(0.0))
                                .cursor_pointer()
                                .text_color(if selected { p.accent } else { p.ink })
                                .child(format!("{}   {label}", if selected { "☑" } else { "☐" }))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if this.job.is_some() {
                                        return;
                                    }
                                    if !this.checked.remove(&id) {
                                        this.checked.insert(id.clone());
                                    }
                                    cx.notify();
                                })),
                        )
                        .child(
                            div()
                                .id(("doc-view", index))
                                .text_color(p.accent)
                                .cursor_pointer()
                                .child("核对原文")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(part) = this.parts.get(index) {
                                        show_evidence(
                                            part.clone(),
                                            this.dark,
                                            this.source.clone(),
                                            cx,
                                        );
                                    }
                                })),
                        )
                        .child(
                            div()
                                .id(("doc-correct", index))
                                .text_color(p.muted)
                                .cursor_pointer()
                                .child("校正")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    if this.job.is_some() {
                                        return;
                                    }
                                    if !this.manual.read(cx).value().is_empty() {
                                        this.note = "手动输入框还有内容，请先预览或清空".into();
                                        return cx.notify();
                                    }
                                    let Some(part) = this.parts.get(index) else {
                                        return;
                                    };
                                    this.checked.remove(part.id());
                                    this.correcting = part.original().cloned().map(Arc::new);
                                    this.current = None;
                                    let text = part.text().to_owned();
                                    this.manual.update(cx, |field, cx| {
                                        field.set_value(text, window, cx);
                                        field.focus(window, cx);
                                    });
                                    this.note =
                                        "原片段已取消勾选。校正后点击预览，将以手动片段单独引用。"
                                            .into();
                                    cx.notify();
                                })),
                        )
                        .child(
                            div()
                                .id(("doc-remove", index))
                                .text_color(p.muted)
                                .cursor_pointer()
                                .child("移除")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if this.job.is_some() || index >= this.parts.len() {
                                        return;
                                    }
                                    let old = this.parts.remove(index);
                                    this.checked.remove(old.id());
                                    cx.notify();
                                })),
                        ),
                )
                .child(div().text_size(px(13.0)).line_height(px(21.0)).child(text))
                .when(clipped, |el| {
                    el.child(div().text_size(px(12.0)).text_color(p.muted).child(format!(
                        "仅预览前 600 字，勾选将包含本段全部 {} 字",
                        piece.text().chars().count()
                    )))
                })
        });
        div()
            .id("doc-parts")
            .flex_1()
            .min_h(px(0.0))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .when(self.parts.is_empty(), |el| {
                el.child(
                    div()
                        .px(px(14.0))
                        .py(px(20.0))
                        .text_color(p.muted)
                        .child("选择左侧文件并指定范围，或粘贴要对照的文字。扫描件请选本地 OCR。"),
                )
            })
            .children(rows)
    }
}

impl Render for Review {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = theme::palette(self.dark);
        let count = self.checked.len();
        let chars: usize = self
            .parts
            .iter()
            .filter(|part| self.checked.contains(part.id()))
            .map(|part| part.text().chars().count())
            .sum();
        div()
            .size_full()
            .flex()
            .flex_col()
            .p(px(16.0))
            .gap(px(12.0))
            .bg(p.surface)
            .text_size(px(13.0))
            .font(theme::sans())
            .text_color(p.ink)
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h(px(0.0))
                    .gap(px(14.0))
                    .child(self.file_list(p, cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .flex()
                            .flex_col()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .flex()
                                    .justify_between()
                                    .items_center()
                                    .child(format!("已选 {count} 段 · {chars} 字"))
                                    .child(
                                        button(
                                            "doc-check-all",
                                            if count != 0 && count == self.parts.len() {
                                                "取消全选"
                                            } else {
                                                "选中全部预览"
                                            },
                                            false,
                                            p,
                                        )
                                        .on_click(
                                            cx.listener(|this, _, _, cx| {
                                                if this.job.is_some() {
                                                    return;
                                                }
                                                if this.checked.len() == this.parts.len() {
                                                    this.checked.clear();
                                                } else {
                                                    this.checked = this
                                                        .parts
                                                        .iter()
                                                        .map(|part| part.id().to_owned())
                                                        .collect();
                                                }
                                                cx.notify();
                                            }),
                                        ),
                                    ),
                            )
                            .child(self.excerpts(p, cx)),
                    ),
            )
            .children(self.source.issue.map(|message| {
                div().flex_none().text_color(p.accent).child(format!(
                    "{} · {message}。请核对列表后勾选。",
                    self.source.name
                ))
            }))
            .child(div().text_color(p.muted).child(self.note.clone()))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .text_color(p.muted)
                            .child("只加入勾选的正文与编号。文件名和路径留在本机。"),
                    )
                    .child(button("doc-close", "关闭", false, p).on_click(cx.listener(
                        |this, _, window, _| {
                            this.cancel();
                            window.remove_window();
                        },
                    )))
                    .when(self.job.is_some(), |el| {
                        el.child(button("doc-cancel", "停止", false, p).on_click(cx.listener(
                            |this, _, _, cx| {
                                this.cancel();
                                this.note = "已停止接收结果，未发送内容".into();
                                cx.notify();
                            },
                        )))
                    })
                    .when(self.job.is_none(), |el| {
                        el.child(
                            button("doc-confirm", "加入提问", true, p).on_click(
                                cx.listener(|this, _, window, cx| this.confirm(window, cx)),
                            ),
                        )
                    }),
            )
    }
}

fn show_evidence(part: Piece, dark: bool, source: Source, cx: &mut App) {
    let opts = options(&part.label(), 750.0, 680.0, cx);
    if gpui_kit::open_window(opts, cx, |_, cx| {
        cx.new(|cx| {
            let mut view = Evidence {
                part,
                dark,
                notice: String::new(),
                image: None,
                zoom: false,
            };
            view.inspect(source, cx);
            view
        })
    })
    .is_err()
    {
        events::post(UiMsg::InputNotice("无法打开本地引用".into()));
    }
}

struct Evidence {
    part: Piece,
    dark: bool,
    notice: String,
    image: Option<MediaImage>,
    zoom: bool,
}

impl Evidence {
    fn inspect(&mut self, source: Source, cx: &mut Context<Self>) {
        let Some(item) = self.part.original() else {
            self.notice = "提问时加入的手动片段".into();
            return;
        };
        let item = item.clone();
        self.notice = "正在核对原文件版本".into();
        cx.spawn(async move |this, cx| {
            let grant = source.clone();
            let outcome: Result<Option<Vec<u8>>, String> = cx
                .background_executor()
                .spawn(async move {
                    if !grant.active() {
                        return Err(INVALIDATED.into());
                    }
                    if !win::local_file(&item.path) {
                        return Err("无法访问原文件，下面显示引用时的片段".into());
                    }
                    if !grant.active() {
                        return Err(INVALIDATED.into());
                    }
                    let bytes = documents::read_local(&item.path)?;
                    if <[u8; 32]>::from(Sha256::digest(&bytes)) != item.digest {
                        return Err("文件内容已变化。下面显示引用时的片段，未加载新版本。".into());
                    }
                    if is_pdf(&item.path) {
                        let page = item
                            .id
                            .get(1..)
                            .and_then(|s| s.parse::<u32>().ok())
                            .ok_or("引用页码无效")?;
                        ocr::page_image(&bytes, page).map(Some)
                    } else {
                        Ok(None)
                    }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if !source.active() {
                    this.notice = INVALIDATED.into();
                    return cx.notify();
                }
                match outcome {
                    Ok(bytes) => {
                        this.image = bytes.and_then(MediaImage::from_bytes);
                        this.notice = "原文件与引用版本一致".into();
                    }
                    Err(error) => this.notice = error,
                }
                cx.notify();
            });
        })
        .detach();
    }
}

impl Render for Evidence {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = theme::palette(self.dark);
        let name = self
            .part
            .original()
            .map(|item| file_name(&item.path))
            .unwrap_or_else(|| "手动片段".into());
        let width = (f32::from(window.viewport_size().width) - 54.0).max(1.0);
        let mut body = div()
            .id("evidence")
            .overflow_y_scroll()
            .overflow_x_scroll()
            .min_h(px(0.0))
            .flex_1()
            .flex()
            .flex_col()
            .gap(px(12.0));
        if let Some(image) = &self.image {
            let (w, h) = image.dimensions();
            let x = if self.zoom {
                w as f32
            } else {
                width.min(w as f32)
            };
            let y = x * h as f32 / (w.max(1) as f32);
            body = body.child(img(image.gpui.clone()).w(px(x)).h(px(y)).flex_none());
        }
        if let Piece::Manual {
            original: Some(original),
            ..
        } = &self.part
        {
            body = body
                .child(div().text_color(p.muted).child("原始提取内容"))
                .child(
                    div()
                        .flex_none()
                        .w(px(width))
                        .font(theme::mono())
                        .child(original.text.clone()),
                )
                .child(div().text_color(p.muted).child("用于提问的校正内容"));
        }
        div()
            .size_full()
            .flex()
            .flex_col()
            .p(px(16.0))
            .gap(px(10.0))
            .bg(p.surface)
            .text_color(p.ink)
            .font(theme::sans())
            .text_size(px(13.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(div().flex_1().min_w(px(0.0)).truncate().child(name))
                    .when(self.image.is_some(), |el| {
                        el.child(
                            button(
                                "zoom",
                                if self.zoom {
                                    "适应宽度"
                                } else {
                                    "原尺寸"
                                },
                                false,
                                p,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.zoom = !this.zoom;
                                cx.notify();
                            })),
                        )
                    })
                    .child(button("copy", "复制片段", false, p).on_click(cx.listener(
                        |this, _, _, cx| {
                            cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(
                                this.part.text().to_owned(),
                            ));
                        },
                    ))),
            )
            .child(div().text_color(p.muted).child(self.notice.clone()))
            .child(
                body.child(
                    div()
                        .flex_none()
                        .w(px(width))
                        .font(theme::mono())
                        .line_height(px(22.0))
                        .child(self.part.text().to_owned()),
                ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source() -> Source {
        Source {
            name: "选区".into(),
            issue: None,
            allowed: Arc::new(AtomicBool::new(true)),
        }
    }

    #[test]
    fn payload_has_only_reviewed_excerpts_and_no_file_names() {
        let local = Piece::Local(Excerpt {
            id: "A2".into(),
            path: "private-name.pdf".into(),
            digest: [0; 32],
            source: "A 第 2/5 页".into(),
            text: "15 个工作日".into(),
        });
        let manual = Piece::Manual {
            id: "M1".into(),
            text: "  15 天  ".into(),
            original: None,
        };
        let selected = Selection {
            source: source(),
            pieces: vec![local, manual].into(),
            dark: false,
        };
        assert_eq!(selected.references(), ["A2", "M1"]);
        let material = selected.material().unwrap();
        assert_eq!(
            material,
            "[A2] A 第 2/5 页\n15 个工作日\n\n[M1] 手动片段\n  15 天  \n\n"
        );
        assert!(!material.contains("private-name"));
    }

    #[test]
    fn corrected_material_does_not_send_the_original_or_a_path() {
        let original = Excerpt {
            id: "A5".into(),
            path: "local-path.pdf".into(),
            digest: [0; 32],
            source: "A 第 5/8 页 · OCR".into(),
            text: "O01".into(),
        };
        let checked = Piece::Manual {
            id: "M4".into(),
            original: Some(Arc::new(original)),
            text: "001".into(),
        };
        let review = Selection {
            source: source(),
            pieces: vec![checked].into(),
            dark: false,
        };
        assert_eq!(
            review.material().unwrap(),
            "[M4] A 第 5/8 页 · OCR · 人工校正\n001\n\n"
        );
    }

    #[test]
    fn revoked_capture_cannot_be_reused_as_a_confirmed_document() {
        let source = Source {
            name: "剪贴板".into(),
            issue: Some("只读到部分文件"),
            allowed: Arc::new(AtomicBool::new(true)),
        };
        let selected = Selection {
            source: source.clone(),
            pieces: vec![Piece::Manual {
                id: "M1".into(),
                text: "fixture".into(),
                original: None,
            }]
            .into(),
            dark: false,
        };
        assert_eq!(selected.issue(), Some("只读到部分文件"));
        assert!(selected.source().contains("剪贴板"));
        source.allowed.store(false, Ordering::Release);
        assert!(!selected.allowed());
        assert!(selected.material().is_err());
        assert!(selected.verify(&AtomicBool::new(false)).is_err());
    }

    #[test]
    fn duplicate_or_empty_selection_is_never_question_material() {
        let manual = Piece::Manual {
            id: "M1".into(),
            text: "source".into(),
            original: None,
        };
        let empty = Selection {
            source: source(),
            pieces: vec![].into(),
            dark: false,
        };
        assert!(empty.material().is_err());
        let duplicate = Selection {
            source: source(),
            pieces: vec![manual.clone(), manual].into(),
            dark: false,
        };
        assert!(duplicate.material().is_err());
    }
}
