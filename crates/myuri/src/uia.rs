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
/// Bound the entire selection and report incomplete ranges to the caller.
const MAX_CHARS: i32 = 200_000;
/// Some programs put the text pattern on a container of the focused element.
const ANCESTORS: usize = 3;

pub enum Selection {
    Text { text: String, ranges: Vec<std::ops::Range<usize>>, incomplete: bool },
    Protected,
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
            if matches!(
                focused_match.as_ref().map(|(_, s)| s),
                Some(Selection::Protected | Selection::Text { .. })
            ) {
                return focused_match.unwrap().1;
            }
            if let Some(pos) = pos
                && let Ok(pointed) = self.automation.ElementFromPoint(POINT { x: pos.x, y: pos.y })
            {
                let pointed_match = self.find_selection(&pointed);
                return match (&focused_match, pointed_match) {
                    (_, Some((_, Selection::Protected))) => Selection::Protected,
                    (_, Some((_, text @ Selection::Text { .. }))) => text,
                    (Some((_, Selection::Empty)), Some((_, Selection::Empty))) => Selection::Empty,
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
                if element.CurrentIsPassword().is_ok_and(|protected| protected.as_bool()) {
                    return Some((element, Selection::Protected));
                }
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
        let Ok(total) = ranges.Length() else { return Selection::Unsupported };
        let mut text = String::new();
        let mut parts = Vec::new();
        let mut incomplete = total > 1024;
        let mut left = MAX_CHARS;
        for index in 0..total.min(1024) {
            if left == 0 {
                incomplete = true;
                break;
            }
            let Ok(part) = ranges.GetElement(index).and_then(|range| range.GetText(left + 1))
            else {
                incomplete = true;
                continue;
            };
            let mut chars = part.as_wide();
            if chars.len() > left as usize {
                chars = &chars[..left as usize];
                if chars.last().is_some_and(|last| (0xD800..=0xDBFF).contains(last)) {
                    chars = &chars[..chars.len()-1];
                }
                incomplete = true;
            }
            let Ok(part) = String::from_utf16(chars) else {
                incomplete = true;
                continue;
            };
            if part.is_empty() {
                continue;
            }
            if !text.is_empty() {
                text.push('\n');
            }
            let start = text.len();
            text.push_str(&part);
            parts.push(start..text.len());
            left -= chars.len() as i32;
        }
        if text.trim().is_empty() {
            return if incomplete { Selection::Unsupported } else { Selection::Empty };
        }
        Selection::Text { text, ranges: parts, incomplete }
    }
}
