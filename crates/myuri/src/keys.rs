//! Synthetic copy keystrokes for programs whose selection cannot be read
//! directly.

use std::time::{Duration, Instant};

use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, MAPVK_VK_TO_VSC, MapVirtualKeyW, SendInput, VIRTUAL_KEY, VK_C, VK_CONTROL,
    VK_INSERT, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
};

/// Same tag as the mouse input injected by the hook thread.
const INJECT_TAG: usize = 0x4D59_5552;
/// Brief hold between key-down and key-up so apps processing input across
/// threads/processes (Chromium, Electron, Qt, Java) reliably observe Ctrl.
/// Only runs on the capture worker thread, never on the low-level mouse hook.
const KEY_HOLD: Duration = Duration::from_millis(12);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Chord {
    /// The oldest copy shortcut on Windows. Unlike Ctrl+C it never interrupts
    /// a running command in a terminal.
    CtrlInsert,
    /// Standard Ctrl+C. Only ever sent to programs that are not terminals or
    /// editors with an embedded terminal pane.
    CtrlC,
    /// Two-stage strategy: try Ctrl+Insert first, and only fall back to Ctrl+C
    /// if the clipboard did not change.
    CtrlInsertThenC,
    /// Copy in terminals that leave Ctrl+C to the shell.
    CtrlShiftC,
}

/// Send a single copy chord. Even if injection partially fails, release
/// exactly the keys that were pressed down.
pub fn send(chord: Chord) -> bool {
    let (down, up) = stroke_keys(chord);
    let downs: Vec<INPUT> = down.iter().map(|&key| key_input(key, true)).collect();
    let ups: Vec<INPUT> = up.iter().map(|&key| key_input(key, false)).collect();
    let pressed = unsafe { SendInput(&downs, size_of::<INPUT>() as i32) } as usize;
    if pressed == 0 || pressed > up.len() {
        return false;
    }
    std::thread::sleep(KEY_HOLD);
    let releases = &ups[ups.len() - pressed..];
    let released = unsafe { SendInput(releases, size_of::<INPUT>() as i32) } as usize;
    pressed == down.len() && released == pressed
}

fn stroke_keys(chord: Chord) -> (&'static [VIRTUAL_KEY], &'static [VIRTUAL_KEY]) {
    match chord {
        Chord::CtrlInsert | Chord::CtrlInsertThenC => {
            (&[VK_CONTROL, VK_INSERT], &[VK_INSERT, VK_CONTROL])
        }
        Chord::CtrlC => (&[VK_CONTROL, VK_C], &[VK_C, VK_CONTROL]),
        Chord::CtrlShiftC => (&[VK_CONTROL, VK_SHIFT, VK_C], &[VK_C, VK_SHIFT, VK_CONTROL]),
    }
}

fn key_input(key: VIRTUAL_KEY, down: bool) -> INPUT {
    let mut flags = if down { Default::default() } else { KEYEVENTF_KEYUP };
    // Without the extended flag, Insert is the numeric keypad's 0.
    if key == VK_INSERT {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: key,
                wScan: unsafe { MapVirtualKeyW(u32::from(key.0), MAPVK_VK_TO_VSC) } as u16,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: INJECT_TAG,
            },
        },
    }
}

/// Wait until no modifier key is physically down. A held Alt or Shift (from
/// the hotkey that opened the panel) would turn the copy shortcut into
/// something else.
pub fn modifiers_released(timeout: Duration, current: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if !current() {
            return false;
        }
        let held = [VK_CONTROL, VK_SHIFT, VK_MENU, VK_LWIN, VK_RWIN]
            .iter()
            .any(|key| unsafe { GetAsyncKeyState(i32::from(key.0)) } < 0);
        if !held {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chords_release_keys_in_reverse_order() {
        for chord in [Chord::CtrlInsert, Chord::CtrlC, Chord::CtrlShiftC] {
            let (down, up) = stroke_keys(chord);
            let reversed: Vec<_> = down.iter().copied().rev().collect();
            assert_eq!(up, reversed.as_slice());
        }
    }
}
