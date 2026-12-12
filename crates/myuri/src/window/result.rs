//! A short result is another view of the same run. No request is started here.
use super::*;
use crate::events::{self, QuickResult, Temporary, UiMsg};
use similar::{Algorithm, DiffTag, capture_diff_slices_deadline};
use unicode_segmentation::UnicodeSegmentation;
use windows::Win32::UI::WindowsAndMessaging::{SW_HIDE, ShowWindow};

struct Segment {
    before: String,
    after: String,
    accepted: bool,
}

pub(super) struct Proposal {
    parts: Vec<Segment>,
    undo: Vec<usize>,
    caution: bool,
    reviewed: bool,
    preview: bool,
}

fn changed_facts(before: &str, after: &str) -> bool {
    static FACT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"\{\{?[A-Za-z0-9_.-]+\}\}?|%(?:\d+\$)?[sdif]|\\[nrt]|",
            r"https?://[^\s)\]>]+|\x60[^\x60\n]+\x60|\x60{3}|[A-Za-z0-9_]+_[A-Za-z0-9_]+|",
            r"[-+]?\d+(?:[.,]\d+)*(?:%|％)?|[€£¥￥$]|[≤≥≠<>]=?|==|!=|",
            r"(?i)\b(?:ms|s|sec|kg|mg|ml|kb|mb|gb|kib|mib|gib|usd|cny|not|never|unless|only|may|must|shall|should|cannot|won't)\b|",
            r"毫秒|秒|分钟|小时|千克|毫升|元|不|未|仅|允许|禁止|考虑|必须|或许|若|除非|保证|承诺|不得"
        ))
            .expect("constant fact matcher")
    });
    !FACT
        .find_iter(before)
        .map(|m| m.as_str())
        .eq(FACT.find_iter(after).map(|m| m.as_str()))
}

fn visible_part(value: &str) -> String {
    if value.is_empty() {
        return "∅".into();
    }
    value
        .replace('\n', "↵")
        .replace('\r', "␍")
        .replace('\t', "⇥")
        .replace(' ', "·")
}

impl Proposal {
    fn new(original: &str, candidate: &str) -> Self {
        let mut parts = Vec::new();
        // Bound diff work on the UI thread. Large edits compare whole lines.
        let split = |text: &str| {
            if original.len() + candidate.len() <= 8192 {
                UnicodeSegmentation::graphemes(text, true)
                    .map(String::from)
                    .collect::<Vec<_>>()
            } else {
                text.split_inclusive('\n').map(String::from).collect()
            }
        };
        let left = split(original);
        let right = split(candidate);
        if left.len() + right.len() > 8192 {
            parts.push(Segment {
                before: original.into(),
                after: candidate.into(),
                accepted: true,
            });
        } else {
            for op in capture_diff_slices_deadline(
                Algorithm::Myers,
                &left,
                &right,
                Some(Instant::now() + Duration::from_millis(8)),
            ) {
                let before = left[op.old_range()].concat();
                let after = right[op.new_range()].concat();
                parts.push(Segment {
                    before,
                    after,
                    accepted: op.tag() != DiffTag::Equal,
                });
            }
        }
        Self {
            parts,
            undo: Vec::new(),
            caution: changed_facts(original, candidate),
            reviewed: false,
            preview: false,
        }
    }

    fn candidate(&self) -> String {
        self.parts
            .iter()
            .map(|part| {
                if part.accepted {
                    part.after.as_str()
                } else {
                    part.before.as_str()
                }
            })
            .collect()
    }

    fn changed(&self) -> bool {
        self.parts.iter().any(|part| part.accepted && part.before != part.after)
    }

    fn toggle(&mut self, index: usize) {
        if let Some(part) = self.parts.get_mut(index) {
            part.accepted = !part.accepted;
            self.undo.push(index);
            self.recheck();
        }
    }

    fn recheck(&mut self) {
        let before: String = self.parts.iter().map(|p| p.before.as_str()).collect();
        self.caution = changed_facts(&before, &self.candidate());
        self.reviewed = false;
    }
}

impl ChatView {
    pub(super) fn receipt_row(
        &self,
        index: usize,
        message: &Message,
        streaming: bool,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        if streaming || message.receipt.model.is_empty() {
            return None;
        }
        let receipt = &message.receipt;
        let mut label = receipt.model.clone();
        if let Some(usage) = &receipt.usage {
            if let Some(actual) = &usage.model
                && receipt.model.split_once('/').map(|(_, model)| model) != Some(actual.as_str())
            {
                label.push_str(&format!(" → {actual}"));
            }
            if let Some(input) = usage.input {
                label.push_str(&format!(" · 输入 {input}"));
            }
            if let Some(output) = usage.output {
                label.push_str(&format!(" · 输出 {output}"));
            }
            if let Some(cached) = usage.cached {
                label.push_str(&format!(" · 缓存读取 {cached}"));
            }
            if let Some(write) = usage.cache_write {
                label.push_str(&format!(" · 缓存写入 {write}"));
            }
            if let Some(thinking) = usage.thinking {
                label.push_str(&format!(" · 思考 {thinking}"));
            }
        }
        if receipt.status != Status::Complete {
            label.push_str(&format!(" · {}", receipt.status.label()));
        }
        if receipt.edited {
            label.push_str(" · 已编辑");
        }
        if receipt.excluded {
            label.push_str(" · 不随追问发送");
        }
        if self.preview_receipt == Some(index) {
            label.push_str(&format!(
                "\n{} · {}\n{} 段输入 · {} 张图 · {} 个工具",
                receipt.source, receipt.parameters, receipt.input_count, receipt.picture_count, receipt.tool_count
            ));
            if let Some(tokens) = receipt.estimated_tokens {
                label.push_str(&format!(" · 文本约 {tokens} tokens"));
            }
            let time = &receipt.timings;
            if let Some(done) = time.finished_ms {
                label.push_str(&format!("\n整轮 {done} ms"));
                if let Some(sent) = time.dispatched_ms {
                    label.push_str(&format!(" · 提交后 {sent} ms 交给网络线程"));
                }
                if let Some(first) = time.first_text_ms {
                    label.push_str(&format!(" · 提交后 {first} ms 收到正文"));
                }
            }
            if let Some(rates) = receipt.usage.as_ref().and_then(|usage| usage.rates.as_ref()) {
                label.push_str(&format!(
                    "\n当时目录单价 US$ {} 输入 / {} 输出，每百万 tokens",
                    rates.input, rates.output
                ));
            }
            label.push_str(&receipt.estimated_usd().map_or_else(
                || "\n费用未知".into(),
                |c| format!("\n本次请求估算约 US${c:.6}，以渠道账单为准"),
            ));
        }
        Some(
            div()
                .id(("receipt", index))
                .cursor_pointer()
                .text_size(px(11.5))
                .text_color(self.palette.muted)
                .child(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.preview_receipt = (this.preview_receipt != Some(index)).then_some(index);
                    cx.notify();
                })),
        )
    }

    pub fn register_quick(&mut self, ticket: Temporary, origin: isize) -> Option<QuickResult> {
        self.quick_result = self.quick.then_some(QuickResult {
            ticket,
            hwnd: self.hwnd,
            origin,
        });
        self.quick_result
    }

    pub(super) fn release_quick(&mut self) {
        if let Some(result) = self.quick_result.take() {
            events::post(UiMsg::ResultReleased(result));
        }
    }

    fn close_quick(&mut self, cx: &mut Context<Self>) -> bool {
        let waiting = self.busy() || self.run.is_some();
        if waiting {
            self.stop(cx);
        }
        self.release_quick();
        waiting
    }

    pub fn retire_quick(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !self.quick || self.quick_result.is_none() {
            return false;
        }
        // This view has no editor. A pending material is the original capture,
        // not a user draft. Expanded windows relinquish the ticket immediately.
        let waiting = self.close_quick(cx);
        window.remove_window();
        waiting
    }

    pub fn replaced_wait(&mut self, cx: &mut Context<Self>) {
        self.show_notice("已停止等待上一条，已发出的请求仍可能计费", cx);
    }

    pub fn recall(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(result) = self.quick_result else { return };
        if result.ticket.revoked() {
            self.retire_quick(window, cx);
            return;
        }
        self.release_quick();
        self.hidden = false;
        self.history_after = self.operation;
        self.quick = false;
        self.keep_open = true;
        self.place(self.anchor);
        window.activate_window();
        self.input.update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    pub fn hide_quick(&mut self) {
        if self.quick_result.is_some() && !self.hidden {
            self.hidden = true;
            unsafe {
                let _ = ShowWindow(HWND(self.hwnd as _), SW_HIDE);
            }
        }
    }

    pub(super) fn ask_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.may_close(cx) {
            window.remove_window();
        }
    }

    pub(super) fn may_close(&mut self, cx: &mut Context<Self>) -> bool {
        if self.quick {
            self.close_quick(cx);
            return true;
        }
        if self.applying || self.saving_local {
            self.show_notice(
                if self.applying {
                    "正在等待编辑器确认"
                } else {
                    "正在保存到本机"
                },
                cx,
            );
            return false;
        }
        if !self.close_requested && (self.has_draft(cx) || self.busy() || self.archive.notice().is_some()) {
            self.close_requested = true;
            cx.notify();
            return false;
        }
        true
    }

    pub(super) fn make_proposal(&mut self) {
        let Some(reply) = self.messages.last() else {
            return;
        };
        if self.assistant.task() != "polish"
            || reply.role != Role::Assistant
            || reply.receipt.status != Status::Complete
            || reply.receipt.edited
            || reply.text.is_empty()
        {
            return;
        }
        let Some(source) = self
            .messages
            .iter()
            .find(|m| m.role == Role::User && m.receipt.operation == reply.receipt.operation)
        else {
            return;
        };
        if !source.text.is_empty() {
            self.proposal = Some(Proposal::new(&source.text, &reply.text));
        }
    }

    fn apply_proposal(&mut self, cx: &mut Context<Self>) {
        if self.busy() || self.applying {
            return;
        }
        let Some(proposal) = self.proposal.as_ref().filter(|p| p.changed()) else {
            return;
        };
        if proposal.caution && !proposal.reviewed {
            return;
        }
        let Some(target) = self.edit_target.take() else {
            return;
        };
        let candidate = proposal.candidate();
        self.applying = true;
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { target.apply(&candidate) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.applying = false;
                match result {
                    Ok(()) => this.show_notice("已应用，可在编辑器撤销", cx),
                    Err(reason) => this.error = Some(format!("原稿未确认更新，改稿已保留。{reason}")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn quick_result(&self, _width: f32, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let p = self.palette;
        let reply = self
            .messages
            .last()
            .filter(|m| m.role == Role::Assistant && !m.text.is_empty());
        let index = self.messages.len().saturating_sub(1);
        let generation = self.generation;
        let mut content = div()
            .id("quick-text")
            .overflow_y_scroll()
            .flex_1()
            .min_h(px(0.0))
            .font(theme::serif())
            .text_size(px(15.0))
            .line_height(relative(1.6));
        if let Some(view) = reply.and_then(|m| m.view.as_ref()) {
            content = content.child(answer_view(view));
        } else if self.busy() {
            content = content.child(waiting_dots(p));
        }
        div()
            .size_full()
            .bg(p.surface)
            .text_color(p.ink)
            .p(px(12.0))
            .flex()
            .flex_col()
            .gap(px(6.0))
            .font(theme::sans())
            .text_size(px(12.5))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .window_control_area(WindowControlArea::Drag)
                    .child(self.glyph.render(17.0, p.accent))
                    .child(self.assistant.name.clone())
                    .child(div().flex_1().truncate().text_color(p.muted).child(self.source.clone()))
                    .child(
                        icon_button("quick-close", "icons/x.svg", p.muted, p.selected)
                            .occlude()
                            .on_click(cx.listener(|this, _, window, cx| this.ask_close(window, cx))),
                    ),
            )
            .child(content)
            .children(self.notice.clone().map(|text| div().text_color(p.muted).child(text)))
            .children(self.recovery(cx))
            .child(
                div()
                    .flex()
                    .gap(px(6.0))
                    .items_center()
                    .when(reply.is_some(), |row| {
                        row.child(
                            media_button(
                                "quick-copy",
                                if self.copied == Some(index) {
                                    "已复制"
                                } else {
                                    "复制"
                                },
                                p,
                            )
                            .on_click(cx.listener(move |this, _, _, cx| this.copy(index, cx))),
                        )
                    })
                    .when(self.busy(), |row| {
                        row.child(
                            media_button("quick-stop", "停止", p).on_click(cx.listener(move |this, _, _, cx| {
                                if this.generation == generation && this.busy() {
                                    this.stop(cx);
                                }
                            })),
                        )
                    })
                    .child(
                        media_button("quick-open", "展开追问", p)
                            .on_click(cx.listener(|this, _, window, cx| this.recall(window, cx))),
                    ),
            )
    }

    pub(super) fn recovery(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let p = self.palette;
        let reason = if self.close_requested {
            "再次关闭将停止等待并放弃未保存内容".to_string()
        } else {
            self.error.clone().or_else(|| self.archive.notice())?
        };
        let mut row = div()
            .flex()
            .items_center()
            .flex_wrap()
            .gap(px(6.0))
            .p(px(8.0))
            .rounded(px(8.0))
            .bg(p.accent_wash)
            .text_size(px(12.5))
            .child(div().flex_1().min_w(px(0.0)).child(reason));
        if self.close_requested {
            row = row.child(
                media_button("keep-open", "留下", p).on_click(cx.listener(|this, _, _, cx| {
                    this.close_requested = false;
                    cx.notify();
                })),
            );
        } else if self.unsaved_images.is_some() {
            row = row.child(
                media_button("save-images", "重新保存图片", p)
                    .on_click(cx.listener(|this, _, _, cx| this.save_pending_images(cx))),
            );
        } else if self.unsaved_audio.is_some() {
            row = row.child(
                media_button("save-audio", "重新保存音频", p)
                    .on_click(cx.listener(|this, _, _, cx| this.save_pending_audio(cx))),
            );
        } else if let Some(index) = self.retry_playback {
            row = row.child(
                media_button("retry-play", "重新播放", p).on_click(cx.listener(move |this, _, _, cx| {
                    this.retry_playback = None;
                    this.error = None;
                    this.play_clip(index, cx);
                })),
            );
        } else if let Some((index, save)) = self.retry_speech {
            row = row.child(
                media_button("retry-speech", "重新合成（可能计费）", p).on_click(cx.listener(move |this, _, _, cx| {
                    this.retry_speech = None;
                    this.error = None;
                    this.speak(index, save, cx);
                })),
            );
        }
        Some(row)
    }

    pub(super) fn result_actions(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let p = self.palette;
        let mut row = div()
            .flex()
            .gap(px(4.0))
            .items_center()
            .flex_wrap()
            .px(px(14.0))
            .text_size(px(12.0))
            .text_color(p.muted);
        if let Some(run) = &self.run {
            row = row.child(
                div()
                    .truncate()
                    .child(format!("本次 {} · 下方设置用于下一次", run.label())),
            );
        }
        if self.original().is_some_and(|item| item.image.is_some())
            && self.image_spec().is_some_and(|spec| spec.supports_edit)
        {
            row = row.child(
                media_button("use-image", "使用刚才的图片", p).on_click(cx.listener(|this, _, _, cx| {
                    this.attach_original();
                    cx.notify();
                })),
            );
        }
        if self.delayed_dictation.is_some() {
            row = row.child(
                media_button("insert-dictation", "插入刚才的听写", p).on_click(cx.listener(|this, _, window, cx| {
                    if let Some(text) = this.delayed_dictation.take() {
                        this.insert_dictation(text, window, cx);
                    }
                    cx.notify();
                })),
            );
        }
        if !self.scroll.is_following_tail() && !self.messages.is_empty() {
            row = row.child(
                media_button("scroll-to-end", "回到底部", p).on_click(cx.listener(|this, _, _, cx| {
                    this.scroll.set_follow_mode(FollowMode::Tail);
                    cx.notify();
                })),
            );
        }
        if self.alternate.is_some() && !self.busy() && !self.waiting_material {
            row = row.child(media_button("alternate-version", "切换版本", p).on_click(cx.listener(
                |this, _, _, cx| {
                    if let Some(other) = this.alternate.take() {
                        this.stop_playing();
                        this.alternate = Some(std::mem::replace(&mut this.messages, other));
                        this.scope = this
                            .messages
                            .iter()
                            .rev()
                            .find(|m| m.receipt.purpose == Some(Purpose::Chat))
                            .map_or(0, |m| m.receipt.scope);
                        this.trusted.clear();
                        this.retry_confirmation = None;
                        this.retry_playback = None;
                        this.retry_speech = None;
                        this.scroll.reset(this.messages.len());
                        this.error = None;
                        this.proposal = None;
                        this.make_proposal();
                        this.remember();
                        cx.notify();
                    }
                },
            )));
        }
        if let Some(document) = self.original().and_then(|item| item.document.as_ref()) {
            for reference in document.references() {
                row = row.child(
                    div()
                        .id(format!("reference-{reference}"))
                        .cursor_pointer()
                        .text_color(p.accent)
                        .child(reference.clone())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(document) = this.original().and_then(|item| item.document.as_ref()) {
                                document.open(&reference, cx);
                            }
                        })),
                );
            }
        }
        if self.assistant.task() == "translate" && matches!(self.mode, Mode::Chat) {
            row = row.child(
                media_button(
                    "temporary-terms",
                    if self.term_editor.is_some() {
                        "收起术语"
                    } else {
                        "临时术语"
                    },
                    p,
                )
                .on_click(cx.listener(|this, _, window, cx| this.edit_terms(window, cx))),
            );
        }
        row = row.children(self.revision_actions(cx));
        let mut panel = div()
            .flex_none()
            .flex()
            .flex_col()
            .child(row)
            .children(self.terms_form(cx))
            .children(self.context_actions(cx));
        if let Some(proposal) = &self.proposal {
            let mut list = div()
                .id("change-list")
                .max_h(px(112.0))
                .overflow_y_scroll()
                .px(px(14.0))
                .flex()
                .flex_col()
                .gap(px(3.0))
                .text_size(px(12.5));
            if proposal.preview {
                list = list.child(div().w_full().line_height(relative(1.6)).child(proposal.candidate()));
            }
            for (i, change) in proposal.parts.iter().enumerate() {
                if proposal.preview {
                    break;
                }
                if change.before == change.after {
                    continue;
                }
                let mark = if change.accepted { "已采用" } else { "留原文" };
                list = list.child(
                    div()
                        .id(("change", i))
                        .flex_none()
                        .cursor_pointer()
                        .rounded(px(6.0))
                        .p(px(4.0))
                        .hover(move |style| style.bg(p.selected))
                        .child(format!(
                            "{mark}　{} → {}",
                            visible_part(&change.before),
                            visible_part(&change.after)
                        ))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this.applying {
                                return;
                            }
                            if let Some(edit) = this.proposal.as_mut() {
                                edit.toggle(i);
                            }
                            cx.notify();
                        })),
                );
            }
            if proposal.caution && !proposal.reviewed {
                panel = panel.child(
                    div()
                        .px(px(14.0))
                        .flex()
                        .items_center()
                        .text_size(px(12.0))
                        .child(div().flex_1().child("数值、条件或受保护内容有变化，请核对"))
                        .when(self.edit_target.is_some(), |row| {
                            row.child(media_button("review-changes", "已核对", p).on_click(cx.listener(
                                |this, _, _, cx| {
                                    if let Some(edit) = this.proposal.as_mut() {
                                        edit.reviewed = true;
                                    }
                                    cx.notify();
                                },
                            )))
                        }),
                );
            }
            panel = panel.child(list).child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(5.0))
                    .px(px(14.0))
                    .child(
                        media_button(
                            "preview-current",
                            if proposal.preview { "看差异" } else { "看当前稿" },
                            p,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(edit) = this.proposal.as_mut() {
                                edit.preview = !edit.preview;
                            }
                            cx.notify();
                        })),
                    )
                    .when(!self.applying && !proposal.undo.is_empty(), |row| {
                        row.child(media_button("undo-change", "撤回上一步", p).on_click(cx.listener(
                            |this, _, _, cx| {
                                if !this.applying
                                    && let Some(edit) = this.proposal.as_mut()
                                    && let Some(i) = edit.undo.pop()
                                {
                                    edit.parts[i].accepted = !edit.parts[i].accepted;
                                    edit.recheck();
                                    cx.notify();
                                }
                            },
                        )))
                    })
                    .child(
                        media_button("copy-changes", "复制当前稿", p).on_click(cx.listener(|this, _, _, cx| {
                            if let Some(edit) = &this.proposal {
                                cx.write_to_clipboard(ClipboardItem::new_string(edit.candidate()));
                                this.show_notice("已复制当前稿", cx);
                            }
                        })),
                    )
                    .when(
                        proposal.changed() && self.edit_target.is_some() && (!proposal.caution || proposal.reviewed),
                        |row| {
                            row.child(
                                media_button("apply-edit", "应用到原文", p)
                                    .on_click(cx.listener(|this, _, _, cx| this.apply_proposal(cx))),
                            )
                        },
                    )
                    .when(!proposal.changed(), |row| row.child("保留原文")),
            );
        }
        panel
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_changes_to_quantities_qualifiers_and_placeholders() {
        assert!(changed_facts("仅考虑 5%", "扩大到 5%"));
        assert!(changed_facts("p95 < 180", "p95 <= 180"));
        assert!(changed_facts("Hi {name}", "Hi {first}"));
        assert!(changed_facts("180 ms", "180 s"));
        assert!(changed_facts("10 毫秒", "10 秒"));
        assert!(changed_facts(
            "访问 https://one.invalid/x",
            "访问 https://two.invalid/x"
        ));
        assert!(changed_facts("运行 `git status`", "运行 `git pull`"));
        assert!(!changed_facts("试着将 5% 改成 8%", "请将 5% 改成 8%"));
    }

    #[test]
    fn partial_changes_preserve_graphemes_and_line_breaks() {
        let mut change = Proposal::new("  A👩‍💻\r\nB", "  X👩‍💻\r\nY");
        assert_eq!(change.candidate(), "  X👩‍💻\r\nY");
        let first = change.parts.iter().position(|p| p.before != p.after).unwrap();
        change.toggle(first);
        assert_eq!(change.candidate(), "  A👩‍💻\r\nY");
    }
}
