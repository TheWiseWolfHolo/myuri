//! Messages from the worker threads to the UI thread.

use myuri_core::config::ContentKind;
use myuri_core::gesture::Pos;

use crate::capture::Captured;
use crate::hook::Shortcut;
use myuri_core::config::Assistant;

/// Order foreground observations against choices on the UI thread. Processing
/// an observation can be delayed by a busy capture worker. HWNDs can be reused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Temporary(pub u64);

static REVOKED_THROUGH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl Temporary {
    pub fn new() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }

    pub fn revoke_through(self) {
        REVOKED_THROUGH.fetch_max(self.0, std::sync::atomic::Ordering::AcqRel);
    }

    pub fn revoked(self) -> bool {
        self.0 <= REVOKED_THROUGH.load(std::sync::atomic::Ordering::Acquire)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QuickResult {
    pub ticket: Temporary,
    pub hwnd: isize,
    pub origin: isize,
}

pub enum UiMsg {
    /// The panel was asked for at `pos`. The matching `Captured` follows.
    Trigger { press: u64, pos: Pos, entry: Shortcut },
    Captured { press: u64, capture: Captured },
    /// The right button came up while the panel for `press` was open.
    Released { press: u64, pos: Pos },
    /// An assistant was picked in the panel for the captured content.
    Chosen {
        assistant: Assistant, capture: Captured, anchor: Pos, quick: bool,
        ticket: Temporary, origin: isize,
    },
    /// Close the panel if it is open.
    Dismiss,
    ManualDocument { assistant: Assistant, anchor: Pos },
    Document { assistant: Assistant, anchor: Pos, document: crate::document::Selection },
    InputNotice(String),
    Recall { result: QuickResult, foreground: isize },
    HideResult(QuickResult),
    ResultReleased(QuickResult),
    Restricted,
    SessionLocked,
    /// A configuration file changed on disk.
    ConfigChanged,
    /// Show the panel with stand-in content, without reading anything
    /// (`myuri preview`).
    Preview(Option<ContentKind>),
    /// The tray icon was clicked with the pointer at this position.
    TrayMenu(Pos),
    /// Open the settings window, or bring it to the front.
    Settings,
    /// Open the settings window on one of its pages, by name.
    Page(&'static str),
    /// Continue the saved conversation with this id in a new window.
    Resume(String),
    Quit,
}

static UI: std::sync::OnceLock<UiSender> = std::sync::OnceLock::new();

/// Let windows reach the main loop with [`post`].
pub fn install(ui: UiSender) {
    let _ = UI.set(ui);
}

/// Send a message to the main loop from anywhere in the UI.
pub fn post(message: UiMsg) {
    if let Some(ui) = UI.get() {
        ui.send(message);
    }
}

#[derive(Clone)]
pub struct UiSender(pub async_channel::Sender<UiMsg>);

impl UiSender {
    /// Never blocks: the channel is unbounded.
    pub fn send(&self, message: UiMsg) {
        // Invalidate queued choices before the UI thread catches up with the lock.
        if matches!(message, UiMsg::SessionLocked) {
            Temporary::new().revoke_through();
        }
        let _ = self.0.try_send(message);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_events_cannot_clear_a_new_result_reusing_the_same_hwnd() {
        let old = QuickResult { ticket: Temporary::new(), hwnd: 42, origin: 9 };
        let restricted = Temporary::new();
        let latest = QuickResult { ticket: Temporary::new(), ..old };
        restricted.revoke_through();
        assert!(old.ticket.revoked());
        assert!(!latest.ticket.revoked());
        assert_ne!(old, latest);

        let (tx, rx) = async_channel::unbounded();
        UiSender(tx).send(UiMsg::SessionLocked);
        assert!(latest.ticket.revoked());
        let after_lock = Temporary::new();
        restricted.revoke_through();
        assert!(latest.ticket.revoked());
        assert!(!after_lock.revoked());
        assert!(matches!(rx.try_recv(), Ok(UiMsg::SessionLocked)));
    }
}
