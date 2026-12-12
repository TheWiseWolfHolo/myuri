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

pub fn last_input() -> Option<u32> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
    let mut info = LASTINPUTINFO { cbSize: size_of::<LASTINPUTINFO>() as u32, ..Default::default() };
    unsafe { GetLastInputInfo(&mut info) }.as_bool().then_some(info.dwTime)
}

fn uninterrupted(first: Option<u32>, last: Option<u32>) -> bool {
    first.is_some() && first == last
}

/// Sample the input timestamp on both sides of the deliberate hold. Releasing
/// modifiers also advances the clock, so checking only after release would
/// erase evidence of an intervening input. This is a veto, not proof of origin.
pub fn send(chord: Chord, baseline: u32, current: impl Fn() -> bool) -> Result<u32, &'static str> {
    let (down, up) = stroke_keys(chord);
    let downs: Vec<INPUT> = down.iter().map(|&key| key_input(key, true)).collect();
    let ups: Vec<INPUT> = up.iter().map(|&key| key_input(key, false)).collect();
    if !current() || last_input() != Some(baseline) {
        return Err("输入已变化，未发送复制指令");
    }
    let pressed = unsafe { SendInput(&downs, size_of::<INPUT>() as i32) } as usize;
    if pressed == 0 || pressed > up.len() {
        return Err("无法发送复制按键，请手动复制");
    }
    let after_press = last_input();
    std::thread::sleep(KEY_HOLD);
    let quiet = current() && uninterrupted(after_press, last_input());
    // Even on cancellation, release exactly the keys that were injected.
    let releases = &ups[ups.len()-pressed..];
    let released = unsafe { SendInput(releases, size_of::<INPUT>() as i32) } as usize;
    if pressed != down.len() || released != pressed {
        return Err("未能完整发送复制按键，请手动复制");
    }
    if !quiet {
        return Err("复制期间检测到其他输入或焦点变化，未读取或覆盖剪贴板");
    }
    last_input().ok_or("无法核对输入状态，未读取或覆盖剪贴板")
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
    fn hold_detects_interference_before_modifier_release() {
        assert!(uninterrupted(Some(10),Some(10)));
        assert!(!uninterrupted(Some(10),Some(11)));
        assert!(!uninterrupted(Some(u32::MAX),Some(0)));
        assert!(!uninterrupted(None,None));
        assert!(!uninterrupted(Some(10),None));
    }

    #[test]
    fn chords_release_keys_in_reverse_order() {
        for chord in [Chord::CtrlInsert, Chord::CtrlC, Chord::CtrlShiftC] {
            let (down, up) = stroke_keys(chord);
            let reversed: Vec<_> = down.iter().copied().rev().collect();
            assert_eq!(up, reversed.as_slice());
        }
    }
}
