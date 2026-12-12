//! Explicitly reuse one input without replaying old replies or tool messages.
use super::*;

const DEFECT: &str = "只依据这次选中的代码、报错或材料，整理成可复制的缺陷草稿。用一句话拟标题，列出已知环境、触发步骤、预期与实际结果、直接证据和下一项检查。证据沿用所给编号或原文短句，推测与事实分开，缺失的信息标为待确认。隐去凭据与个人路径，不访问项目、不调用工具、不提交工单。";

pub(super) fn original_in_scope(messages: &[Message], scope: u64) -> Option<&Message> {
    messages.iter().find(|message| {
        let receipt = &message.receipt;
        message.role == Role::User
            && receipt.purpose == Some(Purpose::Chat)
            && receipt.scope == scope
            && !receipt.excluded
            && receipt.status == Status::Complete
            && (message.original.is_some() || receipt.new_material)
            && (!message.text.trim().is_empty() || !message.pictures.is_empty())
    })
}

impl ChatView {
    pub(super) fn revision_actions(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        if !matches!(self.mode, Mode::Chat)
            || self.busy()
            || self.applying
            || self.editing.is_some()
            || self.pending_save()
            || self.recorder.is_some()
            || self.transcribing
            || !self.attachments.is_empty()
        {
            return None;
        }
        let task = self.assistant.task();
        let revise = !self.waiting_material
            && matches!(
                task,
                "translate" | "polish" | "explain" | "summarize" | "ocr" | "document"
            )
            && original_in_scope(&self.messages, self.scope).is_some();
        let report = matches!(task, "explain" | "document")
            && self.assistant.tools.is_empty()
            && self.assistant.skills.is_empty()
            && (revise || (self.waiting_material && self.messages.last().is_some_and(|m| !m.text.is_empty())));
        if !revise && !report {
            return None;
        }
        let p = self.palette;
        Some(
            div()
                .flex()
                .gap(px(5.))
                .when(revise, |row| {
                    row.child(
                        media_button("revise-requirement", "改要求", p)
                            .on_click(cx.listener(|this, _, window, cx| this.prepare_revision(false, window, cx))),
                    )
                })
                .when(report, |row| {
                    row.child(
                        media_button("defect-note", "缺陷草稿", p)
                            .on_click(cx.listener(|this, _, window, cx| this.prepare_revision(true, window, cx))),
                    )
                }),
        )
    }

    fn prepare_revision(&mut self, report: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy() || self.applying || self.editing.is_some() || !self.attachments.is_empty() {
            return;
        }
        if !self.input.read(cx).value().is_empty() {
            return self.show_notice("输入框中有草稿，已保留。请先处理草稿", cx);
        }
        if report && (!self.assistant.tools.is_empty() || !self.assistant.skills.is_empty()) {
            return;
        }
        let mut instruction = String::new();
        if !self.waiting_material {
            let Some(source) = original_in_scope(&self.messages, self.scope) else {
                return;
            };
            if source
                .original
                .as_ref()
                .and_then(|o| o.document.as_ref())
                .is_some_and(|doc| !doc.allowed())
            {
                return self.show_notice("这份材料已撤权，请重新选择", cx);
            }
            instruction = source.receipt.instruction.clone();
            let mut draft = source.clone();
            draft.plan = None;
            draft.receipt = Receipt::default();
            draft.expanded = true;
            self.source = format!("{} · 仅此材料", source.receipt.source.trim_end_matches(" · 仅此材料"));
            self.messages.push(draft);
            self.waiting_material = true;
            self.quoting = true;
            self.next_material = false;
            self.trusted.clear();
            self.proposal = None;
            self.scroll.set_follow_mode(FollowMode::Tail);
        }
        self.retry_confirmation = None;
        self.show_context = true;
        if report {
            instruction = DEFECT.to_owned();
        }
        self.input.update(cx, |input, cx| {
            input.set_value(instruction, window, cx);
            input.set_placeholder("只改处理要求，原材料保持不变", window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }
}
