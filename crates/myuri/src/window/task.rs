use super::*;

#[derive(Default)]
pub(super) struct Draft {
    text: String,
    attachments: Vec<Attachment>,
    material: Option<Message>,
}

impl Mode {
    pub(super) fn purpose(&self) -> Purpose {
        match self {
            Mode::Chat => Purpose::Chat,
            Mode::Image { .. } => Purpose::Images,
            Mode::Speech { .. } => Purpose::Speech,
        }
    }
}

pub(super) enum Plan {
    Chat(Route),
    Image(ImageProvider, String, ImageOptions, Vec<ReferenceImage>),
    Speech(SpeechProvider, String, speech::TtsOptions, String),
}

pub(super) struct Run {
    pub receipt: Receipt,
    pub plan: Arc<Plan>,
    pub system: String,
    pub started: Instant,
}

impl Run {
    pub(super) fn elapsed_ms(&self) -> u64 {
        self.started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
    }

    pub(super) fn label(&self) -> &str {
        &self.receipt.model
    }
}

pub(super) fn original_in<'a>(messages: &'a [Message], drafts: &'a [Draft; 3]) -> Option<&'a Original> {
    messages
        .iter()
        .find_map(|message| message.original.as_ref())
        .or_else(|| drafts[Purpose::Chat as usize].material.as_ref()?.original.as_ref())
}

impl ChatView {
    pub(super) fn original(&self) -> Option<&Original> {
        original_in(&self.messages, &self.drafts)
    }

    pub(super) fn attach_original(&mut self) {
        if !self.image_spec().is_some_and(|spec| spec.supports_edit) {
            return;
        }
        let Some(original) = self
            .messages
            .iter_mut()
            .find_map(|m| m.original.as_mut())
            .or_else(|| self.drafts[Purpose::Chat as usize].material.as_mut()?.original.as_mut())
        else {
            return;
        };
        if let Some(image) = original.image.take() {
            let previous = self.attachments.len();
            self.attach(Arc::unwrap_or_clone(image));
            if let Some(attachment) = self.attachments.get_mut(previous) {
                attachment.from_original = true;
            }
        }
    }

    pub(super) fn release_original_attachments(&mut self) {
        self.attachments.retain(|a| !a.from_original);
        for draft in &mut self.drafts {
            draft.attachments.retain(|a| !a.from_original);
        }
    }

    pub(super) fn assistant_revision(&self) -> String {
        use sha2::{Digest, Sha256};
        // Keep the fingerprint stable across renames and presentation changes.
        let rules = serde_json::json!([
            self.assistant.stable_id(),
            self.assistant.task(),
            self.system,
            self.assistant.preferences.target_language,
            self.assistant.preferences.style,
            self.assistant.preferences.glossary,
            self.assistant.tools,
            self.assistant.skills,
        ]);
        format!("{:x}", Sha256::digest(rules.to_string()))
    }

    pub(super) fn permission(&self, kit: &Kit, call: &ToolCall) -> Option<String> {
        use sha2::{Digest, Sha256};
        let receipt = &self.run.as_ref()?.receipt;
        Some(format!(
            "{}:{}:{}:{:x}",
            receipt.destination,
            receipt.scope,
            kit.authorization_key(&call.name)?,
            Sha256::digest(call.arguments.as_bytes())
        ))
    }

    pub(super) fn swap_draft(&mut self, to: Purpose, window: &mut Window, cx: &mut Context<Self>) {
        let from = self.mode.purpose();
        if from == to {
            return;
        }
        self.cancel_dictation();
        let material = if std::mem::take(&mut self.waiting_material) {
            self.messages.pop()
        } else {
            None
        };
        self.drafts[from as usize] = Draft {
            text: self.input.read(cx).value().to_string(),
            attachments: std::mem::take(&mut self.attachments),
            material,
        };
        let draft = std::mem::take(&mut self.drafts[to as usize]);
        self.attachments = draft.attachments;
        if let Some(material) = draft.material {
            self.messages.push(material);
            self.waiting_material = true;
        }
        self.input
            .update(cx, |input, cx| input.set_value(draft.text, window, cx));
    }

    pub(super) fn has_draft(&self, cx: &App) -> bool {
        !self.input.read(cx).value().is_empty()
            || !self.attachments.is_empty()
            || self.waiting_material
            || self.editing.is_some()
            || self.term_editor.is_some()
            || self.recorder.is_some()
            || self.transcribing
            || self.delayed_dictation.is_some()
            || self.pending_save()
            || self
                .drafts
                .iter()
                .any(|d| !d.text.is_empty() || !d.attachments.is_empty() || d.material.is_some())
    }

    pub(super) fn cancel_dictation(&mut self) {
        self.dictation_id += 1;
        if let Some(abort) = self.transcription.take() {
            abort.abort();
        }
        if let Some(recorder) = self.recorder.take() {
            let _ = recorder.stop();
        }
        self.transcribing = false;
        self.delayed_dictation = None;
    }

    pub(super) fn insert_dictation(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| {
            let mut value = input.value().to_string();
            value.push_str(&text);
            input.set_value(value, window, cx);
        });
    }

    /// Check exactly the material this operation can resend. An old, isolated
    /// document must not disable unrelated requests in a different scope.
    fn check_document(&self, destination: &str, scope: u64, draft: bool) -> Result<(), String> {
        let blocked = self.messages.iter().enumerate().any(|(index, message)| {
            let Some(document) = message.original.as_ref().and_then(|item| item.document.as_ref()) else {
                return false;
            };
            let pending = draft && self.waiting_material && index + 1 == self.messages.len();
            let included = message.receipt.purpose == Some(Purpose::Chat)
                && !message.receipt.excluded
                && message.receipt.scope == scope
                && message.receipt.destination == destination;
            (pending || included) && !document.allowed()
        });
        if blocked {
            return Err("文档读取权限已变化，未发送。请移除原材料或重新选择。".into());
        }
        Ok(())
    }

    pub(super) fn check_run_documents(&self) -> Result<(), String> {
        let Some(run) = &self.run else {
            return Err("本次任务已结束".into());
        };
        if run.receipt.purpose == Some(Purpose::Chat) {
            self.check_document(&run.receipt.destination, run.receipt.scope, false)?;
        }
        Ok(())
    }

    fn plan(&self) -> Result<Arc<Plan>, String> {
        Ok(Arc::new(match self.mode {
            Mode::Chat => {
                let route = self.route.clone()?.for_request()?;
                let scope = if self.next_material || self.quoting {
                    self.operation.saturating_add(1)
                } else {
                    self.scope
                };
                self.check_document(&route.destination_id(), scope, true)?;
                Plan::Chat(route)
            }
            Mode::Image { .. } => {
                let (provider, model) = self.image_route().ok_or("选择生图模型")?;
                crate::privacy::check(&provider.base_url)?;
                let spec = self.image_spec().ok_or("没有生图参数")?;
                if !self.attachments.is_empty() && !spec.supports_edit {
                    return Err("当前模型不支持参考图，请移除附件或更换模型".into());
                }
                if let Some(limit) = spec.max_references
                    && self.attachments.len() > limit
                {
                    return Err(format!("最多支持 {limit} 张参考图，请先移除多余图片"));
                }
                Plan::Image(
                    provider.clone(),
                    model.into(),
                    self.image_options.clone(),
                    self.attachments.iter().map(|a| a.image.clone()).collect(),
                )
            }
            Mode::Speech { .. } => {
                let (provider, model) = self.direct_speech_route().ok_or("选择语音模型")?;
                crate::privacy::check(&provider.base_url)?;
                Plan::Speech(
                    provider.clone(),
                    model.into(),
                    self.tts_options.clone(),
                    self.voice_label(),
                )
            }
        }))
    }

    pub(super) fn ready(&self, cx: &App) -> bool {
        !self.input.read(cx).value().trim().is_empty()
            || (matches!(self.mode, Mode::Chat)
                && (!self.attachments.is_empty()
                    || self.waiting_material
                        && !self.quoting
                        && self.assistant.task() != "ask"
                        && self.assistant.task() != "document"))
    }

    pub(super) fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy() || self.editing.is_some() || !self.ready(cx) {
            return;
        }
        if self.applying || self.pending_save() {
            return self.show_notice("请先处理待保存内容", cx);
        }
        if self.transcribing || self.recorder.is_some() {
            return self.show_notice("请先结束听写", cx);
        }
        let plan = match self.plan() {
            Ok(plan) => plan,
            Err(reason) => {
                self.error = Some(reason);
                return cx.notify();
            }
        };
        let Some((purpose, reference)) = self.model_reference() else {
            return;
        };
        if !self.waiting_material || purpose != Purpose::Chat {
            self.edit_target = None;
        }
        let text = self.input.read(cx).value().to_string();
        let mut instruction = String::new();
        let source = if self.waiting_material {
            self.source.clone()
        } else {
            "输入".to_string()
        };
        if !self.waiting_material {
            self.push(Turn::user(text), Vec::new(), cx);
        } else {
            self.waiting_material = false;
            instruction = text;
        }
        let independent = purpose == Purpose::Chat && (self.next_material || self.quoting);
        if independent && self.quoting && self.messages.last().is_some_and(|m| m.original.is_some()) {
            // Keep the previous candidate available even if the new operation fails.
            self.alternate = Some(self.messages[..self.messages.len() - 1].to_vec());
        }
        if independent {
            self.scope = self.operation.saturating_add(1);
            self.trusted.clear();
            if self.quoting {
                self.quoting = false;
                self.next_material = false;
                self.input
                    .update(cx, |input, cx| input.set_placeholder("继续问", window, cx));
            }
        }
        let assistant_revision = self.assistant_revision();
        let Some(user) = self.messages.last_mut() else {
            return;
        };
        if purpose == Purpose::Chat {
            for attachment in self.attachments.drain(..) {
                user.pictures.push(Picture {
                    mime: attachment.image.mime,
                    base64: win::base64(&attachment.image.bytes),
                });
                user.thumbs.push(attachment.media);
            }
        } else {
            self.attachments.clear();
        }
        let (destination, reasoning) = match plan.as_ref() {
            Plan::Chat(route) => {
                let fitted = route.requested_level(self.reasoning, route.model_info(&self.catalog).as_ref());
                (route.destination_id(), fitted)
            }
            _ => (String::new(), None),
        };
        let parameters = match plan.as_ref() {
            Plan::Chat(_) => format!(
                "思考 {} · 请求温度 {}",
                reasoning_label(reasoning, false),
                self.assistant
                    .temperature
                    .map_or_else(|| "默认".into(), |t| t.to_string())
            ),
            Plan::Image(_, _, options, references) => format!(
                "{} · {} · {} · {} · {} 张参考图",
                options.size.as_deref().unwrap_or("默认尺寸"),
                options.resolution.as_deref().unwrap_or("默认分辨率"),
                options.quality.as_deref().unwrap_or("默认质量"),
                options.format.as_deref().unwrap_or("默认格式"),
                references.len()
            ),
            Plan::Speech(provider, _, options, voice) => {
                voice_summary(voice, voice_features(provider.api, provider.plugin.as_deref()), options)
            }
        };
        user.receipt = Receipt {
            purpose: Some(purpose),
            source,
            destination,
            reasoning,
            instruction,
            parameters,
            new_material: independent,
            scope: self.scope,
            assistant_revision,
            model: format!("{}/{}", reference.provider, reference.model),
            ..Default::default()
        };
        user.plan = Some(plan);
        self.input.update(cx, |input, cx| input.set_value("", window, cx));
        self.start_run(cx);
    }

    pub(super) fn start_run(&mut self, cx: &mut Context<Self>) {
        let started = Instant::now();
        let Some(message) = self.messages.last_mut() else {
            return;
        };
        let Some(plan) = message.plan.clone() else {
            return;
        };
        self.operation = self.operation.saturating_add(1);
        message.receipt.operation = self.operation;
        message.receipt.timings = Default::default();
        if message.receipt.purpose == Some(Purpose::Chat) {
            self.scope = message.receipt.scope;
        }
        message.receipt.status = Status::Unconfirmed;
        message.receipt.excluded = false;
        let mut receipt = message.receipt.clone();
        receipt.instruction.clear();
        receipt.edited = false;
        let system = match plan.as_ref() {
            Plan::Chat(route) => {
                let user = self.messages.last().expect("current input");
                self.prompt_for(route, &user.text, &user.receipt.instruction)
            }
            _ => String::new(),
        };
        self.run = Some(Run {
            started,
            receipt,
            plan,
            system,
        });
        self.proposal = None;
        self.rounds = 0;
        self.error = None;
        self.kit = None;
        self.retry_speech = None;
        self.retry_playback = None;
        self.retry_confirmation = None;
        self.preview_receipt = None;
        self.close_requested = false;
        self.scroll.set_follow_mode(FollowMode::Tail);
        self.request(cx);
    }

    pub(super) fn finish(&mut self, status: Status) {
        let Some(run) = self.run.take() else { return };
        let elapsed = run.elapsed_ms();
        crate::applog::debug!(
            "task: finished {:?}, {} ms, {} tool rounds",
            status,
            elapsed,
            self.rounds
        );
        for m in self
            .messages
            .iter_mut()
            .rev()
            .take_while(|m| m.receipt.operation == run.receipt.operation)
        {
            m.receipt.status = status;
            m.receipt.timings.finished_ms = Some(elapsed);
            if status != Status::Complete {
                m.receipt.excluded = true;
            }
        }
        self.abort = None;
        self.kit_loading = false;
        if status == Status::Complete {
            self.make_proposal();
        }
        self.remember();
    }

    pub(super) fn interrupt_calls(&mut self) {
        for state in self.messages.last_mut().into_iter().flat_map(|m| &mut m.calls) {
            if state.settled() {
                continue;
            }
            if let Some(abort) = state.abort.take() {
                abort.abort();
            }
            if state.status == CallStatus::Review {
                state.status = CallStatus::Done;
                state.review = None;
                state.result = "工具已运行，结果未发送".into();
            } else if state.status == CallStatus::Running {
                state.status = CallStatus::Unknown;
                state.result = "已停止等待，外部操作可能已执行".into();
            } else {
                state.status = CallStatus::Denied;
                state.result = "没有运行".into();
            }
        }
    }
}
