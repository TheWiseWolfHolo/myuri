//! Reading the selection through UI Automation: no keystrokes, no clipboard.
//!
//! Only used for programs where asking is free. Browsers and Electron apps
//! switch their whole accessibility machinery on when a client like this
//! shows up, so the capture worker never calls in here for them.

use windows::Win32::Foundation::POINT;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, CUIAutomation8, IUIAutomation, IUIAutomation2, IUIAutomationElement,
    IUIAutomationTextPattern, SupportedTextSelection_None, UIA_TextPatternId,
};

use myuri_core::gesture::Pos;

/// A hung program must not stall the capture.
const TIMEOUT_MS: u32 = 250;
/// Selections longer than this are cut; nobody sends a novel to an assistant.
const MAX_CHARS: i32 = 200_000;
/// Some programs put the text pattern on a container of the focused element.
const ANCESTORS: usize = 3;

pub enum Selection {
    Text(String),
    /// The focused control exposes its text and nothing is selected.
    Empty,
    /// The focused control does not expose text this way.
    Unsupported,
}

pub struct Uia {
    automation: IUIAutomation,
}

impl Uia {
    /// Requires COM to be initialized on the calling thread.
    pub fn new() -> Option<Self> {
        unsafe {
            if let Ok(automation) =
                CoCreateInstance::<_, IUIAutomation2>(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)
            {
                let _ = automation.SetConnectionTimeout(TIMEOUT_MS);
                let _ = automation.SetTransactionTimeout(TIMEOUT_MS);
                return Some(Self { automation: automation.into() });
            }
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
                .ok()
                .map(|automation| Self { automation })
        }
    }

    /// Read the selection from the focused control, and when triggered by the
    /// mouse (`pos`), also check the element under the pointer.
    ///
    /// If keyboard focus is sitting in an empty input box while the pointer is
    /// over a different control that does not expose `TextPattern` (for example
    /// a custom-drawn chat pane or file view), this reports `Unsupported` so
    /// the capture worker can still fall back to shell or copy-shortcut capture.
    pub fn selection(&self, pos: Option<Pos>) -> Selection {
        unsafe {
            let focused_match = self
                .automation
                .GetFocusedElement()
                .ok()
                .and_then(|element| self.find_selection(&element));
            if let Some((_, Selection::Text(text))) = focused_match {
                return Selection::Text(text);
            }
            if let Some(pos) = pos
                && let Ok(pointed) = self.automation.ElementFromPoint(POINT { x: pos.x, y: pos.y })
            {
                let pointed_match = self.find_selection(&pointed);
                return match (&focused_match, pointed_match) {
                    (_, Some((_, Selection::Text(text)))) => Selection::Text(text),
                    (Some((_, Selection::Empty)), Some((_, Selection::Empty))) => {
                        Selection::Empty
                    }
                    (Some((focused_el, Selection::Empty)), None) => {
                        if self.same_or_descendant(&pointed, focused_el) {
                            Selection::Empty
                        } else {
                            Selection::Unsupported
                        }
                    }
                    _ => Selection::Unsupported,
                };
            }
            match focused_match {
                Some((_, Selection::Empty)) => Selection::Empty,
                _ => Selection::Unsupported,
            }
        }
    }

    unsafe fn find_selection(
        &self,
        start: &IUIAutomationElement,
    ) -> Option<(IUIAutomationElement, Selection)> {
        unsafe {
            let mut element = start.clone();
            let walker = self.automation.ControlViewWalker().ok();
            for _ in 0..=ANCESTORS {
                if let Some(pattern) = text_pattern(&element) {
                    let result = read(&pattern);
                    if !matches!(result, Selection::Unsupported) {
                        return Some((element, result));
                    }
                }
                let parent = walker.as_ref().and_then(|w| w.GetParentElement(&element).ok());
                match parent {
                    Some(parent) => element = parent,
                    None => break,
                }
            }
            None
        }
    }

    unsafe fn same_or_descendant(
        &self,
        child: &IUIAutomationElement,
        target: &IUIAutomationElement,
    ) -> bool {
        unsafe {
            let mut current = child.clone();
            let walker = self.automation.ControlViewWalker().ok();
            for _ in 0..=ANCESTORS {
                if self
                    .automation
                    .CompareElements(&current, target)
                    .is_ok_and(|same| same.as_bool())
                {
                    return true;
                }
                let parent = walker.as_ref().and_then(|w| w.GetParentElement(&current).ok());
                match parent {
                    Some(parent) => current = parent,
                    None => break,
                }
            }
            false
        }
    }
}

unsafe fn text_pattern(element: &IUIAutomationElement) -> Option<IUIAutomationTextPattern> {
    unsafe { element.GetCurrentPatternAs(UIA_TextPatternId).ok() }
}

unsafe fn read(pattern: &IUIAutomationTextPattern) -> Selection {
    unsafe {
        if pattern.SupportedTextSelection().ok() == Some(SupportedTextSelection_None) {
            return Selection::Unsupported;
        }
        let Ok(ranges) = pattern.GetSelection() else { return Selection::Unsupported };
        let mut text = String::new();
        for index in 0..ranges.Length().unwrap_or(0) {
            let Ok(part) = ranges.GetElement(index).and_then(|range| range.GetText(MAX_CHARS))
            else {
                continue;
            };
            if !text.is_empty() && !part.is_empty() {
                text.push('\n');
            }
            text.push_str(&part.to_string());
        }
        if text.trim().is_empty() { Selection::Empty } else { Selection::Text(text) }
    }
}
