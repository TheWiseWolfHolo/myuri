use super::*;
use sha2::{Digest, Sha256};

/// A draft fingerprint only lives with its form. Credentials are never displayed or logged.
impl SettingsView {
    pub(super) fn fingerprint(&self, cx: &App) -> Option<[u8; 32]> {
        let mut hash = Sha256::new();
        match self.tab {
            Tab::Assistants if self.assistants.get(self.assistant).is_some() => {
                for input in [
                    &self.name,
                    &self.model,
                    &self.icon,
                    &self.pattern,
                    &self.temperature,
                    &self.window_width,
                    &self.window_height,
                ] {
                    hash.update(input.read(cx).value().as_bytes());
                    hash.update([0]);
                }
                hash.update(self.prompt.read(cx).value().as_bytes());
                hash.update([self.start_topmost as u8, self.dismiss_on_blur as u8]);
                hash.update(format!(
                    "{:?}",
                    (
                        &self.input,
                        &self.auto_send,
                        &self.tools,
                        &self.skills,
                        self.enabled,
                        self.reasoning
                    )
                ));
            }
            Tab::Chat | Tab::Speech | Tab::Images if self.channel_row().is_some() => {
                let (secret, notes) = self.draft_keys(cx);
                hash.update(Self::read_input(&self.provider_id, cx));
                hash.update(secret.as_deref().unwrap_or_default());
                hash.update([self.set_chat_default as u8]);
                hash.update(format!("{:?}", self.provider_changes(cx, &notes)));
            }
            Tab::General => {
                for input in [
                    &self.hotkey,
                    &self.hold,
                    &self.default_model,
                    &self.target_language,
                    &self.style,
                ] {
                    hash.update(input.read(cx).value().as_bytes());
                    hash.update([0]);
                }
                for (_, _, input) in &self.extra_keys {
                    hash.update(input.read(cx).value().as_bytes());
                    hash.update([0]);
                }
                hash.update(self.glossary.read(cx).value().as_bytes());
                hash.update(format!("{:?}", (&self.speech_asr, &self.speech_tts, self.theme)));
            }
            _ => return None,
        }
        Some(hash.finalize().into())
    }

    pub(super) fn loaded_form(&mut self, cx: &App) {
        self.form_snapshot = self.fingerprint(cx);
        self.discard = None;
    }

    pub(super) fn may_leave(&mut self, target: String, cx: &mut Context<Self>) -> bool {
        let current = self.fingerprint(cx);
        if self.form_snapshot == current || current.is_none() {
            return true;
        }
        if self.discard.as_ref() == Some(&(target.clone(), current)) {
            self.discard = None;
            return true;
        }
        self.discard = Some((target, current));
        self.status = Some((
            false,
            "此页尚有未保存的修改。请先保存，或再次选择同一目标放弃修改。".into(),
        ));
        cx.notify();
        false
    }

    pub(super) fn save_pair(
        &self,
        assistant: &Assistant,
        changes: &[(&'static str, Field)],
        prompt: &str,
        cx: &App,
    ) -> Result<(), String> {
        let source = fs::read_to_string(self.dir.join(config::ASSISTANTS_FILE)).map_err(|e| e.to_string())?;
        let current = config::parse_assistants(source.trim_start_matches('\u{feff}'))?;
        if !current.contains(assistant) {
            return Err("该助手已在别处修改，请先重新打开".into());
        }
        let prefs = config::WindowPrefs {
            width: Self::read_input(&self.window_width, cx)
                .parse()
                .map_err(|_| "窗口宽度应为整数")?,
            height: Self::read_input(&self.window_height, cx)
                .parse()
                .map_err(|_| "窗口高度应为整数")?,
            pinned: self.start_topmost,
            close_on_blur: self.dismiss_on_blur,
        };
        if (prefs.width != assistant.window.width && !(320..=16384).contains(&prefs.width))
            || (prefs.height != assistant.window.height && !(180..=16384).contains(&prefs.height))
        {
            return Err("初始尺寸最小为 320 × 180，单边不超过 16384 DIP".into());
        }
        let resized = edit::set_window(&source, &assistant.name, &assistant.window, &prefs)?;
        let next = edit::set_entry(&resized, "assistant", "name", &assistant.name, changes)?;
        config::parse_assistants(&next)?;
        let path = assistant.prompt_path();
        let mut files = vec![edit::Change {
            name: config::ASSISTANTS_FILE,
            before: Some(source.as_bytes()),
            after: next.as_bytes(),
        }];
        if self.original_prompt.as_deref() != Some(prompt) {
            if current.iter().any(|a| {
                a != assistant
                    && a.prompt_path().to_lowercase().replace('\\', "/") == path.to_lowercase().replace('\\', "/")
            }) {
                return Err("多个助手共用这份提示，请先在配置中为它们指定不同文件".into());
            }
            let previous = self.original_prompt.as_ref().map(String::as_bytes);
            files.insert(
                0,
                edit::Change {
                    name: &path,
                    before: previous,
                    after: prompt.as_bytes(),
                },
            );
        }
        edit::publish(&self.dir, &files)
    }

    pub(super) fn extra_assistant(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let palette = self.palette;
        let mut items = Vec::new();
        let Some(assistant) = self.assistants.get(self.assistant) else {
            return items;
        };
        let rows = [
            (ContentKind::Text, "文字"),
            (ContentKind::Image, "图片"),
            (ContentKind::Files, "文件"),
        ];
        let auto = self
            .auto_send
            .iter()
            .map(|v| match v {
                ContentKind::Text => "文字",
                ContentKind::Image => "图片",
                ContentKind::Files => "文件",
            })
            .collect::<Vec<_>>();
        let send = if matches!(assistant.task(), "ask" | "document") || auto.is_empty() {
            "等你输入问题".to_owned()
        } else {
            format!("确认来源后直接处理{}", auto.join("、"))
        };
        let effective = self
            .settings
            .resolve_assistant_model(
                &assistant.name,
                Some(Self::read_input(&self.model, cx))
                    .filter(|s| !s.is_empty())
                    .as_deref(),
            )
            .map(|m| format!("{}/{}", m.provider, m.model))
            .unwrap_or_else(|_| "尚未配置模型".into());
        items.push(
            div()
                .text_size(px(13.))
                .text_color(palette.muted)
                .child(format!("{send} · {effective}"))
                .into_any_element(),
        );
        if !matches!(assistant.task(), "ask" | "document") {
            let choices = rows
                .into_iter()
                .enumerate()
                .filter(|(_, (kind, _))| {
                    *kind != ContentKind::Files && (self.input.is_empty() || self.input.contains(kind))
                })
                .map(|(i, (kind, label))| {
                    choice(("auto-send", i), label, self.auto_send.contains(&kind), palette).on_click(cx.listener(
                        move |this, _, _, cx| {
                            if this.auto_send.contains(&kind) {
                                this.auto_send.retain(|v| *v != kind)
                            } else {
                                this.auto_send.push(kind)
                            }
                            cx.notify();
                        },
                    ))
                });
            items.push(field(
                "选择动作后直接处理",
                div().flex().gap(px(6.)).children(choices),
                palette,
            ));
        }
        items.push(field(
            "优先匹配（正则）",
            boxed(Input::new(&self.pattern).appearance(false), palette),
            palette,
        ));
        items.push(field(
            "温度",
            boxed(Input::new(&self.temperature).appearance(false), palette),
            palette,
        ));
        items.push(
            button(
                "window-options",
                if self.window_options {
                    "收起窗口设置"
                } else {
                    "窗口设置"
                },
                false,
                palette,
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.window_options = !this.window_options;
                cx.notify();
            }))
            .into_any_element(),
        );
        if self.window_options {
            items.push(field(
                "对话初始宽度 × 高度（DIP）",
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(boxed(Input::new(&self.window_width).appearance(false), palette).flex_1())
                    .child("×")
                    .child(boxed(Input::new(&self.window_height).appearance(false), palette).flex_1()),
                palette,
            ));
            items.push(field(
                "窗口行为",
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(6.))
                    .child(
                        choice("start-topmost", "打开时置顶", self.start_topmost, palette).on_click(cx.listener(
                            |this, _, _, cx| {
                                this.start_topmost = !this.start_topmost;
                                cx.notify();
                            },
                        )),
                    )
                    .child(
                        choice(
                            "dismiss-on-blur",
                            "空闲且无草稿时失焦关闭",
                            self.dismiss_on_blur,
                            palette,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.dismiss_on_blur = !this.dismiss_on_blur;
                            cx.notify();
                        })),
                    ),
                palette,
            ));
        }
        if let Some((_, stock)) = config::DEFAULT_PROMPTS.iter().find(|(name, _)| *name == assistant.name) {
            items.push(
                button(
                    "prompt-compare",
                    if self.preview_stock {
                        "收起出厂提示"
                    } else {
                        "对照出厂提示"
                    },
                    false,
                    palette,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.preview_stock = !this.preview_stock;
                    cx.notify();
                }))
                .into_any_element(),
            );
            if self.preview_stock {
                let draft = self.prompt.read(cx).value().to_string();
                let diff = similar::TextDiff::from_lines(draft.as_str(), *stock);
                let shown = diff
                    .unified_diff()
                    .context_radius(2)
                    .header("当前草稿", "出厂版本")
                    .to_string();
                items.push(
                    div()
                        .p(px(10.))
                        .font(theme::mono())
                        .text_size(px(12.))
                        .bg(palette.raised)
                        .child(if shown.is_empty() {
                            "内容一致".to_owned()
                        } else {
                            shown
                        })
                        .into_any_element(),
                );
                let stock = *stock;
                items.push(
                    button("restore-stock", "将出厂版本放入草稿", false, palette)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.prompt
                                .update(cx, |p, cx| p.set_value(stock.to_string(), window, cx));
                            cx.notify();
                        }))
                        .into_any_element(),
                );
            }
        }
        items
    }
}

pub(super) fn terms(input: &str) -> Result<Field, String> {
    let mut values = std::collections::BTreeMap::new();
    for line in input.lines().filter(|l| !l.trim().is_empty()) {
        let Some((from, to)) = line.split_once('\t').or_else(|| line.split_once('=')) else {
            return Err("术语请按每行 原词=译法 填写".into());
        };
        let (from, to) = (from.trim(), to.trim());
        if from.is_empty() || to.is_empty() || values.insert(from.to_string(), to.to_string()).is_some() {
            return Err("术语不能留空或重复".into());
        }
    }
    Ok(Field::Map(values.into_iter().collect()))
}

impl SettingsView {
    pub(super) fn replace_references(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.fingerprint(cx) != self.form_snapshot {
            self.status = Some((false, "请先保存当前表单，再预览模型引用迁移".into()));
            cx.notify();
            return;
        }
        let outcome = (|| -> Result<(String, bool), String> {
            let old = Self::read_input(&self.old_model, cx);
            let new = Self::read_input(&self.new_model, cx);
            let file = self.tab.provider_file();
            let purpose = match self.tab {
                Tab::Chat => Purpose::Chat,
                Tab::Images => Purpose::Images,
                Tab::Speech => Purpose::Speech,
                _ => return Err("请选择用途".into()),
            };
            let read = |name: &str| fs::read_to_string(self.dir.join(name)).map_err(|e| e.to_string());
            let (settings, providers, assistants) = (
                read(config::SETTINGS_FILE)?,
                read(file)?,
                read(config::ASSISTANTS_FILE)?,
            );
            let proposal = edit::references::plan(purpose, &settings, &providers, &assistants, &old, &new)?;
            let digest = format!(
                "{:x}",
                Sha256::digest(format!(
                    "{purpose:?}\0{old}\0{new}\0{settings}\0{providers}\0{assistants}"
                ))
            );
            if self.replacement.as_deref() != Some(&digest) {
                self.replacement = Some(digest);
                return Ok((
                    format!(
                        "将 {old} 切至 {new}。影响 {}，历史不变。再次点击确认",
                        proposal.affected.join("、")
                    ),
                    false,
                ));
            }
            let mut edits = vec![
                edit::Change {
                    name: config::SETTINGS_FILE,
                    before: Some(settings.as_bytes()),
                    after: proposal.settings.as_bytes(),
                },
                edit::Change {
                    name: file,
                    before: Some(providers.as_bytes()),
                    after: proposal.providers.as_bytes(),
                },
            ];
            if purpose == Purpose::Chat {
                edits.push(edit::Change {
                    name: config::ASSISTANTS_FILE,
                    before: Some(assistants.as_bytes()),
                    after: proposal.assistants.as_bytes(),
                });
            }
            edit::publish(&self.dir, &edits)?;
            Ok((format!("已迁移 {} 个引用", proposal.affected.len()), true))
        })();
        match outcome {
            Ok((msg, done)) => {
                if done {
                    self.replacement = None;
                    self.reload(window, cx);
                }
                self.status = Some((true, msg));
            }
            Err(msg) => {
                self.replacement = None;
                self.status = Some((false, msg));
            }
        }
        cx.notify();
    }

    pub(super) fn reference_form(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = self.palette;
        field(
            "批量迁移模型引用",
            div()
                .flex()
                .flex_wrap()
                .gap(px(6.0))
                .child(
                    boxed(Input::new(&self.old_model).appearance(false), palette)
                        .flex_1()
                        .min_w(px(150.0)),
                )
                .child(
                    boxed(Input::new(&self.new_model).appearance(false), palette)
                        .flex_1()
                        .min_w(px(150.0)),
                )
                .child(
                    button(
                        "plan-move",
                        if self.replacement.is_some() {
                            "核对并应用"
                        } else {
                            "预览影响"
                        },
                        false,
                        palette,
                    )
                    .on_click(cx.listener(|this, _, window, cx| this.replace_references(window, cx))),
                ),
            palette,
        )
    }
}
