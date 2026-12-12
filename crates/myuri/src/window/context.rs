//! Material scope, preflight and user-visible request accounting.
use super::*;
use myuri_core::llm::Tool;

#[derive(Default)]
pub(super) struct Estimate {
    text: u64,
    inputs: usize,
    images: usize,
    tools: usize,
}

// A conservative estimate, not a tokenizer. Binary and image tokens depend on
// the destination and are deliberately reported separately.
fn units(text: &str) -> u64 {
    let (mut ascii, mut other) = (0u64, 0u64);
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii += 1;
        } else {
            other += 1;
        }
    }
    ascii.div_ceil(4) + other
}

pub(super) fn estimate(system: &str, turns: &[Turn], tools: &[Tool]) -> Estimate {
    let mut count = Estimate {
        text: units(system),
        tools: tools.len(),
        ..Default::default()
    };
    for tool in tools {
        count.text += units(&tool.name) + units(&tool.description) + units(&tool.schema.to_string());
    }
    for turn in turns {
        count.inputs += usize::from(turn.role == Role::User && turn.results.is_empty());
        count.text += units(&turn.text) + 4;
        count.images += turn.pictures.len();
        for call in &turn.calls {
            count.text += units(&call.name) + units(&call.arguments);
            if let Some(echo) = &call.echo {
                count.text += units(echo);
            }
        }
        for result in &turn.results {
            count.text += units(&result.text);
        }
    }
    count
}

impl Estimate {
    pub(super) fn check(
        &self,
        info: Option<&catalog::ModelInfo>,
        capabilities: (Option<bool>, Option<bool>),
    ) -> Result<(), String> {
        let (vision, tools) = capabilities;
        if vision == Some(false) && self.images > 0 {
            return Err("当前目录未标明此模型能读图片。请选视觉模型或移除图片".into());
        }
        if tools == Some(false) && self.tools > 0 {
            return Err("当前目录未标明此模型支持工具。请选支持工具的模型".into());
        }
        let Some(info) = info else { return Ok(()) };
        if let Some(limit) = info.context.filter(|v| *v > 0) {
            let reserve = info.output.unwrap_or(1024).min(1024).min(limit / 4);
            if self.text > u64::from(limit - reserve) {
                return Err(format!(
                    "文本估计约 {} tokens，模型上限 {limit}，需预留 {reserve} 给回答。请减少材料或更换模型",
                    self.text
                ));
            }
        }
        Ok(())
    }

    pub(super) fn note(&self, receipt: &mut Receipt) {
        receipt.estimated_tokens = Some(self.text);
        receipt.input_count = self.inputs;
        receipt.picture_count = self.images;
        receipt.tool_count = self.tools;
    }
}

impl ChatView {
    pub(super) fn context_actions(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let p = self.palette;
        if let Some((index, id)) = self.retry_confirmation
            && let Some(user) = self.messages.get(index).filter(|m| m.receipt.operation == id)
        {
            let label = format!("用 {} 重发本轮，可能计费", user.receipt.model);
            return Some(
                div()
                    .px(px(14.0))
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .text_size(px(12.0))
                    .child(div().flex_1().truncate().child(label))
                    .child(
                        media_button("confirm-retry", "重发", p).on_click(cx.listener(move |this, _, _, cx| {
                            if this.retry_confirmation == Some((index, id)) {
                                this.confirm_retry(index, id, cx);
                            }
                        })),
                    )
                    .child(
                        media_button("dismiss-retry", "取消", p).on_click(cx.listener(|this, _, _, cx| {
                            this.retry_confirmation = None;
                            cx.notify();
                        })),
                    )
                    .into_any_element(),
            );
        }
        if self.busy() || !matches!(self.mode, Mode::Chat) {
            return None;
        }
        let destination = self.route.as_ref().ok()?.destination_id();
        let mut row = div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .px(px(14.0))
            .text_size(px(12.0));
        if !self.waiting_material && !self.messages.is_empty() {
            row = row.child(
                media_button(
                    "new-material",
                    if self.next_material {
                        "新材料 · 不带历史"
                    } else {
                        "追问同一份"
                    },
                    p,
                )
                .on_click(cx.listener(|this, _, window, cx| {
                    this.next_material = !this.next_material;
                    this.trusted.clear();
                    let label = if this.next_material {
                        "输入新的材料，沿用已选助手和偏好"
                    } else {
                        "继续问"
                    };
                    this.input
                        .update(cx, |input, cx| input.set_placeholder(label, window, cx));
                    cx.notify();
                })),
            );
        }
        let mut messages = 0;
        let mut pictures = self.attachments.len();
        let mut calls = 0;
        let mut withheld = false;
        for m in self.messages.iter().rev() {
            if self.waiting_material && m.receipt.purpose.is_none() {
                pictures += m.pictures.len();
                continue;
            }
            if self.next_material || self.quoting {
                break;
            }
            if m.receipt.purpose != Some(Purpose::Chat)
                || m.receipt.scope != self.scope
                || m.receipt.excluded
                || m.receipt.destination != destination
                || m.receipt.status != Status::Complete
            {
                withheld = true;
            } else {
                messages += usize::from(m.role == Role::User);
                pictures += m.pictures.len();
                calls += m.calls.len();
            }
            if m.receipt.new_material && m.role == Role::User {
                break;
            }
        }
        let caption = if self.waiting_material {
            format!("{} · 发送范围", self.source)
        } else if self.messages.is_empty() {
            "发送范围".to_string()
        } else if withheld {
            format!("带 {messages} 轮 · 其余隔离")
        } else {
            format!("带 {messages} 轮")
        };
        row = row.child(
            div()
                .id("context")
                .cursor_pointer()
                .text_color(p.muted)
                .truncate()
                .child(caption)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.show_context = !this.show_context;
                    cx.notify();
                })),
        );
        let route = self.route.as_ref().ok()?;
        let mut panel = div().flex().flex_col().child(row);
        if self.show_context {
            let mut details = format!(
                "接收方 {}/{} · {}\n系统提示与本次输入 · 历史 {messages} 轮 · {pictures} 张图 · {calls} 个工具结果",
                route.provider_id,
                route.effective_model(),
                route.origin()
            );
            if !self.assistant.tools.is_empty() || !self.assistant.skills.is_empty() {
                details.push_str(&format!(
                    "\n已选 {} 个工具服务 · {} 项技能",
                    self.assistant.tools.len(),
                    self.assistant.skills.len()
                ));
            }
            let (vision, tools) = route.capabilities(&self.catalog);
            let describe = |value| match value {
                Some(true) => "支持",
                Some(false) => "不支持",
                None => "未知",
            };
            details.push_str(&format!(
                "\n图片{} · 工具{} · {}",
                describe(vision),
                describe(tools),
                if self.history_after != 0 && self.operation <= self.history_after {
                    "仅展开不存历史，继续发送后整段对话存入本机"
                } else {
                    "发送后完整对话存入本机历史"
                }
            ));
            if let Some(info) = route.model_info(&self.catalog) {
                if let Some(limit) = info.context.filter(|n| *n > 0) {
                    let reserve = info.output.unwrap_or(1024).min(1024).min(limit / 4);
                    details.push_str(&format!("\n上下文 {limit} · 发出前至少预留 {reserve} tokens"));
                }
                if let Some(rates) = myuri_core::history::ReferenceRates::from_info(&info) {
                    details.push_str(&format!(
                        "\n参考 US$ {} 输入 / {} 输出，每百万 tokens",
                        rates.input, rates.output
                    ));
                }
            }
            panel = panel.child(
                div()
                    .px(px(14.0))
                    .text_size(px(12.0))
                    .text_color(p.muted)
                    .child(details),
            );
        }
        Some(panel.into_any_element())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preflight_counts_tool_results_and_images_without_sending_them() {
        let mut turn = Turn::user("abc测试");
        turn.pictures.push(Picture {
            mime: "image/png".into(),
            base64: "local".into(),
        });
        let count = estimate("title", &[turn], &[]);
        assert_eq!(count.images, 1);
        assert_eq!(count.inputs, 1);
        assert_eq!(count.text, 9);
        assert!(
            count
                .check(Some(&catalog::ModelInfo::default()), (Some(false), None))
                .is_err()
        );
        assert!(count.check(None, (None, None)).is_ok());
        let model = catalog::ModelInfo {
            vision: true,
            context: Some(8),
            ..Default::default()
        };
        assert!(count.check(Some(&model), (Some(true), None)).is_err());
    }
}
