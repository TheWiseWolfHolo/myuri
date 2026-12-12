//! Only the writer owns the persisted revision. Pending snapshots from one
//! editor can be coalesced, never across an explicit delete or drain barrier.
use super::*;
use std::collections::VecDeque;
use std::io;
use std::sync::{LazyLock, Mutex, mpsc};

#[derive(Clone)]
pub(super) struct Archive(Arc<Mutex<Position>>, async_channel::Sender<()>);

#[derive(Default)]
struct Position {
    id: String,
    revision: u64,
    pending: VecDeque<(u64, Conversation)>,
    notice: Option<String>,
}

impl Position {
    /// True if this snapshot needs a new queue entry.
    fn push(&mut self, epoch: u64, snapshot: Conversation) -> bool {
        if let Some((last, conversation)) = self.pending.back_mut()
            && *last == epoch
        {
            *conversation = snapshot;
            return false;
        }
        self.pending.push_back((epoch, snapshot));
        true
    }
}

enum Command {
    Save(Archive),
    Delete(PathBuf, String, async_channel::Sender<io::Result<()>>),
    Drain(mpsc::Sender<()>),
}

struct Writer {
    queue: mpsc::Sender<Command>,
    epoch: u64,
}

impl Writer {
    fn barrier(&mut self, command: Command) -> bool {
        self.epoch = self.epoch.wrapping_add(1);
        self.queue.send(command).is_ok()
    }
}

static WRITER: LazyLock<Mutex<Writer>> = LazyLock::new(|| {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for command in rx {
            match command {
                Command::Save(archive) => archive.write(),
                Command::Delete(dir, id, response) => {
                    let _ = response.send_blocking(history::delete(&dir, &id));
                }
                Command::Drain(response) => {
                    let _ = response.send(());
                }
            }
        }
    });
    Mutex::new(Writer {
        queue: tx,
        epoch: 0,
    })
});

fn writer() -> std::sync::MutexGuard<'static, Writer> {
    WRITER.lock().unwrap_or_else(|e| e.into_inner())
}

impl Archive {
    pub(super) fn new(id: String, revision: u64, cx: &mut Context<ChatView>) -> Self {
        let (signal, rx) = async_channel::bounded(1);
        cx.spawn(async move |this, cx| {
            while rx.recv().await.is_ok() {
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        })
        .detach();
        Self(
            Arc::new(Mutex::new(Position {
                id,
                revision,
                ..Default::default()
            })),
            signal,
        )
    }

    fn position(&self) -> std::sync::MutexGuard<'_, Position> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn notice(&self) -> Option<String> {
        self.position().notice.clone()
    }

    pub(super) fn id(&self) -> String {
        self.position().id.clone()
    }

    pub(super) fn enqueue(&self, snapshot: Conversation) {
        let sender = writer();
        let mut position = self.position();
        if position.push(sender.epoch, snapshot)
            && sender.queue.send(Command::Save(self.clone())).is_err()
        {
            position.pending.pop_back();
            position.notice = Some("未能保存会话".to_string());
            info!("history: writer unavailable");
        }
    }

    fn write(&self) {
        let mut snapshot = {
            let mut position = self.position();
            let Some((_, mut snapshot)) = position.pending.pop_front() else {
                return;
            };
            snapshot.id.clone_from(&position.id);
            snapshot.revision = position.revision;
            snapshot
        };
        let dir = crate::config_dir();
        let result = history::commit(&dir, &mut snapshot);
        // A failed index update may follow a successful body replacement.
        // Keep the committed revision so the next edit does not fork itself.
        let body_saved =
            result.is_err() && history::load(&dir, &snapshot.id).as_ref() == Some(&snapshot);
        let mut position = self.position();
        let previous = position.notice.clone();
        match result {
            Ok(()) => {
                position.notice = (snapshot.id != position.id)
                    .then(|| "这段对话在其他窗口已修改，这里另存了一份".to_string());
                position.id = snapshot.id;
                position.revision = snapshot.revision;
            }
            Err(error) => {
                info!("history: failed to save ({:?})", error.kind());
                if body_saved {
                    position.id = snapshot.id;
                    position.revision = snapshot.revision;
                    position.notice = Some("已保存对话，历史列表将在下次打开时重建".into());
                } else {
                    position.notice = Some(format!("未能保存会话：{error}"));
                }
            }
        }
        if previous != position.notice {
            let _ = self.1.try_send(());
        }
    }
}

pub(crate) fn delete_history(dir: PathBuf, id: String) -> async_channel::Receiver<io::Result<()>> {
    let (tx, rx) = async_channel::bounded(1);
    writer().barrier(Command::Delete(dir, id, tx));
    rx
}

pub(crate) fn flush_history() {
    let (tx, rx) = mpsc::channel();
    let queued = writer().barrier(Command::Drain(tx));
    if queued {
        let _ = rx.recv();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queued_snapshots_never_cross_a_drain_or_delete_barrier() {
        let (queue, _rx) = mpsc::channel();
        let mut writer = Writer { queue, epoch: 0 };
        let mut p = Position::default();
        let snapshot = |updated| Conversation {
            updated,
            ..Default::default()
        };
        assert!(p.push(writer.epoch, snapshot(1)));
        assert!(!p.push(writer.epoch, snapshot(2)));
        assert!(writer.barrier(Command::Drain(mpsc::channel().0)));
        assert!(p.push(writer.epoch, snapshot(3)));
        assert!(writer.barrier(Command::Delete(
            PathBuf::new(),
            "test".into(),
            async_channel::bounded(1).0
        )));
        assert!(p.push(writer.epoch, snapshot(4)));
        assert_eq!(
            p.pending.iter().map(|(_, c)| c.updated).collect::<Vec<_>>(),
            vec![2, 3, 4]
        );
    }
}
