//! Decouple expensive output generation from local persistence. A save error
//! leaves the original bytes available, without access to the network route.
use super::*;

pub(super) struct PendingImages {
    report: images::Generated,
    pending: Vec<(usize, Vec<u8>)>,
}

pub(super) struct SavedImages {
    pub shots: Vec<Shot>,
    pub pending: Option<PendingImages>,
    pub warning: Option<String>,
}

impl PendingImages {
    pub(super) fn new(mut report: images::Generated) -> Self {
        let pending = std::mem::take(&mut report.pictures)
            .into_iter()
            .enumerate()
            .collect();
        Self { report, pending }
    }

    pub(super) fn persist(mut self, abort: Option<&Abort>) -> SavedImages {
        let mut shots = Vec::new();
        let mut warning = self.report.warning.clone();
        let folder = images::folder();
        for (index, bytes) in std::mem::take(&mut self.pending) {
            if abort.is_some_and(Abort::is_stopped) {
                self.pending.push((index, bytes));
                continue;
            }
            match images::save(&folder, &bytes, index) {
                Ok(path) => shots.push(Shot {
                    media: MediaImage::from_saved_bytes(bytes, path.clone()),
                    path,
                }),
                Err(reason) => {
                    warning = Some(format!("图片已生成，保存失败。{reason}"));
                    self.pending.push((index, bytes));
                }
            }
        }
        if self.pending.is_empty()
            && let Err(reason) = self.report.accept_saved()
        {
            warning = Some(reason);
        }
        SavedImages {
            shots,
            pending: (!self.pending.is_empty()).then_some(self),
            warning,
        }
    }
}

impl ChatView {
    pub(super) fn save_pending_images(&mut self, cx: &mut Context<Self>) {
        let Some(pending) = self.unsaved_images.take() else {
            return;
        };
        self.saving_local = true;
        let operation = self.operation;
        cx.spawn(async move |this, cx| {
            let saved = cx
                .background_executor()
                .spawn(async move { pending.persist(None) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.saving_local = false;
                this.unsaved_images = saved.pending;
                this.error = saved.warning;
                if let Some(reply) = this
                    .messages
                    .iter_mut()
                    .find(|m| m.role == Role::Assistant && m.receipt.operation == operation)
                {
                    reply.shots.extend(saved.shots);
                    if this.error.is_none() {
                        reply.receipt.status = Status::Complete;
                    }
                    this.remember();
                } else if let Some(shot) = saved.shots.last() {
                    win::shell_select(&shot.path);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn save_pending_audio(&mut self, cx: &mut Context<Self>) {
        let Some(clip) = self.unsaved_audio.take() else {
            return;
        };
        self.saving_local = true;
        cx.spawn(async move |this, cx| {
            let (clip, result) = cx
                .background_executor()
                .spawn(async move {
                    let result = speech::save(&speech::folder(), &clip.bytes, clip.ext);
                    (clip, result)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.saving_local = false;
                match result {
                    Ok(path) => {
                        this.error = None;
                        win::shell_select(&path);
                    }
                    Err(reason) => {
                        this.unsaved_audio = Some(clip);
                        this.error = Some(reason);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn pending_save(&self) -> bool {
        self.saving_local || self.unsaved_images.is_some() || self.unsaved_audio.is_some()
    }
}
