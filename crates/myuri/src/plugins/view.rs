//! Installed adapters. Reading this page only inspects local manifests.
use crate::settings::{button, heading};
use crate::theme::Palette;
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    Context, InteractiveElement, IntoElement, ParentElement, Render, StatefulInteractiveElement, Styled, Window, div,
    px,
};
use myuri_core::plugins::{self, PluginInfo, Source};

pub struct PluginsView {
    palette: Palette,
    installed: Vec<PluginInfo>,
    bindings: std::collections::BTreeMap<String, Vec<String>>,
    incomplete: bool,
    selected: usize,
    preview: Option<Source>,
    notice: Option<String>,
    pending: Vec<crate::images::Receipt>,
    recovering: Option<crate::net::Abort>,
    forget: Option<u128>,
}

impl PluginsView {
    pub fn new(palette: Palette, _cx: &mut Context<Self>) -> Self {
        Self {
            palette,
            installed: Vec::new(),
            bindings: Default::default(),
            incomplete: false,
            selected: 0,
            preview: None,
            notice: None,
            pending: Vec::new(),
            recovering: None,
            forget: None,
        }
    }
    pub fn set_palette(&mut self, palette: Palette, cx: &mut Context<Self>) {
        self.palette = palette;
        cx.notify();
    }
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.reload();
        self.notice = None;
        cx.notify();
    }
    fn reload(&mut self) {
        let id = self.installed.get(self.selected).map(|p| p.id.clone());
        self.installed = plugins::list();
        self.read_bindings();
        self.pending = crate::images::pending();
        self.forget = None;
        self.selected = self
            .installed
            .iter()
            .position(|p| Some(&p.id) == id.as_ref())
            .unwrap_or_default();
    }
    // Resolve implicit legacy adapter names exactly as the three transports
    // do. Displaying dependencies does not require credentials or discovery.
    fn read_bindings(&mut self) {
        use myuri_core::config;
        self.bindings.clear();
        let dir = crate::config_dir();
        let chat = config::load_providers(&dir);
        let images = config::load_image_providers(&dir);
        let speech = config::load_speech_providers(&dir);
        self.incomplete = chat.is_err() || images.is_err() || speech.is_err();
        let mut add = |id: &str, kind: &str, name: &str, enabled: bool| {
            let status = if enabled { "" } else { "（停用）" };
            self.bindings
                .entry(id.to_owned())
                .or_default()
                .push(format!("{kind} / {name}{status}"));
        };
        for p in chat.into_iter().flatten() {
            if let Some(id) = p.plugin.as_deref().or(p.vertex.then_some("vertex")) {
                add(id, "对话", &p.id, p.enabled);
            }
        }
        for p in images.into_iter().flatten() {
            add(super::image_adapter_id(&p), "生图", &p.id, p.enabled);
        }
        for p in speech.into_iter().flatten() {
            add(p.plugin.as_deref().unwrap_or(p.api.as_str()), "语音", &p.id, p.enabled);
        }
    }

    fn resume(&mut self, item: crate::images::Receipt, cx: &mut Context<Self>) {
        if self.recovering.is_some() {
            return;
        }
        let abort = crate::net::Abort::new();
        self.recovering = Some(abort.clone());
        self.notice = Some("正在查询原任务，未重新提交。".into());
        let (tx, rx) = async_channel::bounded(1);
        std::thread::spawn(move || {
            let _ = tx.send_blocking(crate::images::recover(item, &abort));
        });
        cx.spawn(async move |this, cx| {
            let state = rx.recv().await.unwrap_or_else(|_| Err("查询线程提前退出".into()));
            let _ = this.update(cx, |this, cx| {
                this.recovering = None;
                this.notice = Some(state.unwrap_or_else(|e| e));
                this.reload();
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
    fn notify(&mut self, result: Result<(), String>, success: &str, cx: &mut Context<Self>) {
        self.notice = Some(match result {
            Ok(()) => success.to_string(),
            Err(reason) => reason,
        });
        self.reload();
        cx.notify();
    }
}
impl Render for PluginsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.installed.is_empty() {
            self.reload();
        }
        let palette = self.palette;
        let list = self.installed.iter().enumerate().map(|(index, plugin)| {
            let selected = index == self.selected;
            div()
                .id(("adapter", index))
                .flex_none()
                .py(px(6.0))
                .px(px(9.0))
                .rounded(px(7.0))
                .cursor_pointer()
                .when(selected, |row| row.bg(palette.selected))
                .hover(move |style| style.bg(palette.selected))
                .child(div().truncate().child(plugin.name.clone()))
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(if plugin.error.is_some() {
                            palette.accent
                        } else {
                            palette.muted
                        })
                        .child(if plugin.error.is_some() {
                            "需确认".into()
                        } else if !plugin.enabled {
                            "已停用".into()
                        } else {
                            format!("{}  {}", plugin.source.label(), plugin.version)
                        }),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.selected = index;
                    this.preview = None;
                    this.notice = None;
                    cx.notify();
                }))
        });
        let sidebar = div()
            .id("adapters")
            .w(px(168.0))
            .flex_none()
            .h_full()
            .overflow_y_scroll()
            .border_l_1()
            .border_r_1()
            .border_color(palette.hairline)
            .p(px(6.0))
            .flex()
            .flex_col()
            .gap(px(3.0))
            .children(list);
        let mut body = div()
            .id("adapter-details")
            .flex_1()
            .min_w(px(0.0))
            .h_full()
            .overflow_y_scroll()
            .px(px(22.0))
            .pt(px(6.0))
            .pb(px(26.0))
            .flex()
            .flex_col()
            .gap(px(14.0))
            .child(heading("本地适配".into(), palette));
        let mut actions = div()
            .flex()
            .flex_wrap()
            .gap(px(6.0))
            .child(
                button("plugin-refresh", "刷新", false, palette)
                    .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
            )
            .child(
                button("plugin-folder", "适配目录", false, palette).on_click(cx.listener(|this, _, _, cx| {
                    let root = crate::config_dir().join("plugins");
                    let result = std::fs::create_dir_all(root.join("local"))
                        .and_then(|()| std::fs::create_dir_all(root.join("versions")));
                    match result {
                        Ok(()) => crate::win::shell_open(&root),
                        Err(error) => {
                            this.notice = Some(error.to_string());
                            cx.notify();
                        }
                    }
                })),
            );
        if let Some(plugin) = self.installed.get(self.selected) {
            let id = plugin.id.clone();
            let key = id.clone();
            actions = actions.child(button("plugin-edit", "本地编辑", false, palette).on_click(cx.listener(
                move |this, _, _, cx| match plugins::edit_local(&key) {
                    Ok(path) => {
                        crate::win::shell_select(&path);
                        this.preview = Some(Source::Local);
                        this.notify(Ok(()), "保存后刷新预览。首次使用本地副本需要确认启用。", cx);
                    }
                    Err(reason) => this.notify(Err(reason), "", cx),
                },
            )));
            if plugin.enabled {
                let key = id.clone();
                actions = actions.child(button("plugin-disable", "停用", false, palette).on_click(cx.listener(
                    move |this, _, _, cx| {
                        this.notify(plugins::disable(&key), "已停用，保留渠道、凭据和本地副本。", cx);
                    },
                )));
            }
            let info = format!(
                "{} · {}{}",
                plugin.name,
                plugin.id,
                if plugin.modified { " · 已修改" } else { "" }
            );
            let affected = self
                .bindings
                .get(&id)
                .map(|list| list.join("、"))
                .unwrap_or_else(|| "无".into());
            let warning = if self.incomplete {
                "（部分配置无法读取）"
            } else {
                ""
            };
            body = body
                .child(div().child(info))
                .child(
                    div()
                        .text_size(px(12.5))
                        .child(format!("使用此适配的渠道 · {affected}{warning}")),
                )
                .child(actions);
            if let Some(error) = &plugin.error {
                body = body.child(div().text_color(palette.accent).child(error.clone()));
            }
            if let Some(stop) = self.recovering.clone() {
                body = body.child(
                    div().child(
                        button("cancel-query", "停止查询", false, palette)
                            .on_click(cx.listener(move |_, _, _, _| stop.abort())),
                    ),
                );
            } else {
                for (index, task) in self.pending.iter().filter(|task| task.plugin == id).enumerate() {
                    let age = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_micros()
                        .saturating_sub(task.stamp)
                        / 60_000_000;
                    let info = format!("{} · {} 分钟前 · 未取回的图片", task.provider, age);
                    let item = task.clone();
                    let discard = task.clone();
                    let confirm = self.forget == Some(task.stamp);
                    body = body.child(
                        div().flex_none().child(info).child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap(px(8.0))
                                .child(
                                    div()
                                        .id(("lookup-job", index))
                                        .cursor_pointer()
                                        .text_color(palette.accent)
                                        .py(px(6.0))
                                        .child("查询并保存图片")
                                        .on_click(cx.listener(move |this, _, _, cx| this.resume(item.clone(), cx))),
                                )
                                .child(
                                    div()
                                        .id(("forget-job", index))
                                        .cursor_pointer()
                                        .text_color(palette.muted)
                                        .py(px(6.0))
                                        .child(if confirm {
                                            "确认只移除本地回执"
                                        } else {
                                            "移除回执"
                                        })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if this.forget == Some(discard.stamp) {
                                                this.notify(discard.forget(), "已移除本地回执，云端任务不受影响。", cx);
                                            } else {
                                                this.forget = Some(discard.stamp);
                                                cx.notify();
                                            }
                                        })),
                                ),
                        ),
                    );
                }
            }
            let sources = plugins::sources(&id);
            let selected = self
                .preview
                .as_ref()
                .filter(|s| sources.contains(s))
                .or_else(|| sources.iter().find(|s| **s == plugin.source))
                .or_else(|| sources.first())
                .cloned();
            let tabs = sources.into_iter().enumerate().map(|(index, source)| {
                let active = selected.as_ref() == Some(&source);
                let label = match &source {
                    Source::Pinned { version } => format!("固定 {version}"),
                    other => other.label().to_owned(),
                };
                div()
                    .id(("plugin-source", index))
                    .py(px(5.0))
                    .px(px(8.0))
                    .cursor_pointer()
                    .rounded(px(6.0))
                    .when(active, |row| row.bg(palette.selected))
                    .hover(move |s| s.bg(palette.selected))
                    .child(label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.preview = Some(source.clone());
                        this.notice = None;
                        cx.notify();
                    }))
            });
            body = body.child(div().flex().flex_wrap().gap(px(6.0)).children(tabs));
            if let Some(source) = selected {
                match plugins::preview(&id, &source) {
                    Ok(adapter) => {
                        let sha = adapter.sha256.clone();
                        let title = format!("{} {} · SHA-256 {}", source.label(), adapter.version, &sha[..12]);
                        body = body
                            .child(div().text_color(palette.muted).child(title))
                            .child(div().text_size(px(12.5)).child(adapter.permissions()));
                        if adapter.models.values().any(|m| !m.by_effort.is_empty()) {
                            body = body.child(div().text_size(px(12.5)).text_color(palette.muted)
                                .child(format!("含 {} 个型号的请求映射。请在渠道页用「从适配选择型号」查看，未列出的型号不会自动发送。",adapter.models.len())));
                        }
                        if plugin.source != source || !plugin.enabled || plugin.modified {
                            let label = if source == Source::Bundled && plugin.source != source {
                                "恢复随包版本"
                            } else {
                                "确认并启用"
                            };
                            body = body.child(div().child(button("plugin-activate", label, true, palette).on_click(
                                cx.listener(move |this, _, _, cx| {
                                    this.notify(
                                        plugins::activate(&id, source.clone(), &sha),
                                        "已启用。正在运行的请求不会切换实现。",
                                        cx,
                                    );
                                }),
                            )));
                        }
                        body = body
                            .child(
                                div()
                                    .text_color(palette.muted)
                                    .text_size(px(12.0))
                                    .child("离线预览 · 示例数据，不读取密钥或发送请求"),
                            )
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .font(crate::theme::mono())
                                    .child(adapter.example().unwrap_or_else(|e| e)),
                            );
                    }
                    Err(reason) => body = body.child(div().text_color(palette.accent).child(reason)),
                }
            }
        } else {
            body = body.child(actions).child("未发现适配。");
        }
        if let Some(note) = self.notice.clone() {
            body = body.child(div().text_color(palette.muted).child(note));
        }
        div().size_full().flex().child(sidebar).child(body)
    }
}
impl Drop for PluginsView {
    fn drop(&mut self) {
        if let Some(stop) = self.recovering.take() {
            stop.abort();
        }
    }
}
