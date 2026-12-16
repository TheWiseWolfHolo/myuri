//! Low-level mouse hook and global hotkey on a dedicated thread.
//!
//! Windows removes a low-level hook whose callback is slow, so the callback
//! only runs the gesture state machine, injects input and posts messages. The
//! hold timer is the timeout of the thread's own wait, which needs no timer
//! objects and cannot leak.

use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};

use windows::Win32::Foundation::{HINSTANCE, HMODULE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::System::Threading::{GetCurrentProcessId, GetCurrentThreadId};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, INPUT, INPUT_0, INPUT_MOUSE, MOD_NOREPEAT, MOUSE_EVENT_FLAGS,
    MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN,
    MOUSEEVENTF_XUP, MOUSEINPUT, RegisterHotKey, SendInput, UnregisterHotKey,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, EVENT_SYSTEM_FOREGROUND, WINEVENT_OUTOFCONTEXT, GetForegroundWindow, GetSystemMetrics, HHOOK,
    LLMHF_INJECTED, LLMHF_LOWER_IL_INJECTED, MSG, MSLLHOOKSTRUCT, MWMO_INPUTAVAILABLE,
    MsgWaitForMultipleObjectsEx, PM_NOREMOVE, PM_REMOVE, PeekMessageW, PostThreadMessageW,
    QS_ALLINPUT, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_SWAPBUTTON, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN, SetWindowsHookExW, UnhookWindowsHookEx, WH_MOUSE_LL, WM_APP, WM_HOTKEY,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE,
    WM_MOUSEWHEEL, WM_QUIT, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_XBUTTONDOWN, WM_XBUTTONUP,
};

use myuri_core::gesture::{Effect, Gesture, Outcome, Pos};
use myuri_core::hotkey::Hotkey;

use crate::applog::debug;
use crate::capture::{CaptureHandle, Captured};
use crate::events::{QuickResult, Temporary, UiMsg, UiSender};
use crate::win::{self, WindowInfo};

/// Tag on the input this thread injects, for anyone inspecting the stream.
const INJECT_TAG: usize = 0x4D59_5552;
const WM_WAKE: u32 = WM_APP + 1;
/// How often an idle thread checks that the hook is still installed.
const WATCHDOG_MS: u32 = 5000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shortcut {
    Mouse { held: bool },
    Panel,
    Blank,
    Clipboard,
    ClipboardOcr,
    Translate,
    Explain,
    Repeat,
    Recall,
}

#[derive(Clone, Debug, PartialEq)]
pub struct HookSettings {
    pub allow_capture: bool,
    pub shortcuts: Vec<(Shortcut, String)>,
    pub enabled: bool,
    pub hold_ms: u64,
    /// At 100% scaling.
    pub tolerance: i32,
    pub skip_fullscreen: bool,
    pub exclude: Vec<String>,
    /// The binding as written, for messages.
    pub hotkey_text: String,
    pub hotkey: Option<Hotkey>,
}

enum Command {
    Settings(HookSettings),
    Panel(isize),
    Result(Option<QuickResult>),
    RefreshRules,
    Quit,
}

pub struct HookHandle {
    thread_id: u32,
    tx: Sender<Command>,
}

impl HookHandle {
    pub fn apply(&self, settings: HookSettings) {
        self.send(Command::Settings(settings));
    }

    pub fn set_panel(&self, hwnd: isize) {
        self.send(Command::Panel(hwnd));
    }

    pub fn refresh_rules(&self) {
        self.send(Command::RefreshRules);
    }

    pub fn set_result(&self, result: Option<QuickResult>) {
        self.send(Command::Result(result));
    }

    pub fn quit(&self) {
        self.send(Command::Quit);
    }

    fn send(&self, command: Command) {
        if self.tx.send(command).is_ok() {
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_WAKE, WPARAM(0), LPARAM(0));
            }
        }
    }
}

struct State {
    gesture: Gesture,
    settings: HookSettings,
    paused: Arc<AtomicBool>,
    /// Native HWND of Myuri's own panel window, so the hotkey toggles it
    /// without swallowing presses aimed at settings or chat windows.
    panel_hwnd: isize,
    result: Option<QuickResult>,
    result_visible: bool,
    result_focused: bool,
    /// A physical press only owns its target. It gets an invocation ID once
    /// the gesture has fired, independent of any keyboard invocation.
    target: Option<WindowInfo>,
    press_id: u64,
    sweep: Option<u64>,
    active_entry: Option<(u64, Shortcut, isize)>,
    events: u64,
    ui: UiSender,
    capture: CaptureHandle,
}

/// What the watchdog saw at its last check.
struct Watch {
    at: u64,
    cursor: Pos,
    events: u64,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

/// Run `f` against this thread's state. Returns `None` when the state is busy,
/// which callers treat as "leave the event alone".
fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    STATE.with(|cell| cell.try_borrow_mut().ok().and_then(|mut state| state.as_mut().map(f)))
}

pub fn spawn(
    settings: HookSettings,
    paused: Arc<AtomicBool>,
    ui: UiSender,
    capture: CaptureHandle,
) -> HookHandle {
    let (tx, rx) = mpsc::channel();
    let (ready_tx, ready_rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("myuri-hook".into())
        .spawn(move || {
            // Create the message queue before announcing the thread id.
            let mut msg = MSG::default();
            unsafe {
                let _ = PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_NOREMOVE);
                let _ = ready_tx.send(GetCurrentThreadId());
            }
            run(settings, paused, ui, capture, rx);
        })
        .expect("spawn hook thread");
    let thread_id = ready_rx.recv().expect("hook thread start");
    HookHandle { thread_id, tx }
}

fn install() -> Option<HHOOK> {
    unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), HINSTANCE::default(), 0).ok() }
}

fn run(
    settings: HookSettings,
    paused: Arc<AtomicBool>,
    ui: UiSender,
    capture: CaptureHandle,
    rx: Receiver<Command>,
) {
    let mut hook = settings.enabled.then(install).flatten();
    if settings.enabled && hook.is_none() {
        ui.send(UiMsg::InputNotice("无法启用右键手势，仍可使用快捷键或托盘".into()));
    }
    capture.allow(settings.allow_capture);
    let mut bindings = Vec::new();
    bind(&mut bindings, &settings, &ui);
    STATE.with(|cell| {
        *cell.borrow_mut() = Some(State {
            gesture: Gesture::new(),
            settings,
            paused,
            panel_hwnd: 0,
            result: None,
            result_visible: false,
            result_focused: false,
            target: None,
            press_id: 0,
            sweep: None,
            active_entry: None,
            events: 0,
            ui,
            capture,
        });
    });
    let foreground_watch = unsafe {
        SetWinEventHook(EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND, HMODULE::default(),
            Some(foreground_changed), 0, 0, WINEVENT_OUTOFCONTEXT)
    };
    with_state(|st| st.capture.prepare(unsafe { GetForegroundWindow() }));
    let mut watch = Watch { at: win::now_ms(), cursor: win::cursor_pos(), events: 0 };
    'thread: loop {
        let deadline = with_state(|st| st.gesture.deadline()).flatten();
        let timeout = match deadline {
            Some(deadline) => deadline.saturating_sub(win::now_ms()) as u32,
            None if hook.is_none() => u32::MAX,
            None => WATCHDOG_MS,
        };
        unsafe {
            MsgWaitForMultipleObjectsEx(None, timeout, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
            // The hook callback runs inside PeekMessageW, so no state borrow
            // may be held across it.
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE).as_bool() {
                match msg.message {
                    WM_QUIT => break 'thread,
                    WM_HOTKEY => {
                        if let Some(binding) = bindings.iter().find(|hot| hot.id as usize == msg.wParam.0) {
                            with_state(|st| st.on_hotkey(binding.entry));
                        }
                    }
                    WM_WAKE => {}
                    _ => {
                        DispatchMessageW(&msg);
                    }
                }
            }
        }
        while let Ok(command) = rx.try_recv() {
            match command {
                Command::Quit => break 'thread,
                Command::Panel(hwnd) => {
                    with_state(|st| st.panel_hwnd = hwnd);
                }
                Command::RefreshRules => {
                    with_state(|st| st.capture.refresh_rules());
                }
                Command::Result(result) => {
                    let visible = with_state(|st| {
                        st.result = result;
                        st.result_visible = result.is_some();
                        st.result_focused = false;
                        st.result_foreground(unsafe { GetForegroundWindow() });
                        st.result_visible
                    }).unwrap_or(false);
                    if visible && hook.is_none() { hook = install(); }
                }
                Command::Settings(new) => {
                    let enable = new.enabled;
                    with_state(|st| {
                        if !new.allow_capture || st.settings.exclude != new.exclude || st.settings.skip_fullscreen != new.skip_fullscreen {
                            st.capture.finish_session();
                            st.cancel();
                        }
                        st.capture.allow(new.allow_capture);
                        bind(&mut bindings, &new, &st.ui);
                        st.settings = new;
                    });
                    if enable && hook.is_none() {
                        hook = install();
                        if hook.is_none() {
                            with_state(|st| st.ui.send(UiMsg::InputNotice("无法启用右键手势".into())));
                        }
                    }
                }
            }
        }
        with_state(|st| {
            let now = win::now_ms();
            if st.gesture.deadline().is_some_and(|deadline| now >= deadline) {
                let outcome = st.gesture.tick(win::cursor_pos(), now);
                st.apply(outcome, None);
            }
        });

        // Windows drops a low-level hook without telling anyone when a
        // callback overruns its time limit. If the cursor moved over a whole
        // interval and the callback saw nothing, install a fresh hook.
        if hook.is_some() && with_state(|st| !st.settings.enabled && st.gesture.is_idle()
            && !st.result_visible).unwrap_or(false)
        {
            if let Some(old) = hook.take() {
                unsafe { let _ = UnhookWindowsHookEx(old); }
            }
        }
        let now = win::now_ms();
        if hook.is_some() && now.saturating_sub(watch.at) >= u64::from(WATCHDOG_MS) {
            let cursor = win::cursor_pos();
            let events = with_state(|st| st.events).unwrap_or(watch.events);
            if cursor != watch.cursor && events == watch.events {
                if let Some(fresh) = install() {
                    if let Some(old) = hook.replace(fresh) {
                        unsafe { let _ = UnhookWindowsHookEx(old); }
                    }
                    with_state(|st| {
                        st.cancel();
                        st.gesture = Gesture::new();
                    });
                    debug!("hook: reinstalled after a silent interval");
                }
            }
            watch = Watch { at: now, cursor, events };
        }
    }

    unsafe {
        if !foreground_watch.0.is_null() {
            let _ = UnhookWinEvent(foreground_watch);
        }
        if let Some(hook) = hook {
            let _ = UnhookWindowsHookEx(hook);
        }
        for binding in bindings {
            let _ = UnregisterHotKey(HWND::default(), binding.id);
        }
    }
    STATE.with(|cell| cell.borrow_mut().take());
}

unsafe extern "system" fn foreground_changed(
    _: HWINEVENTHOOK, _: u32, hwnd: HWND, _: i32, _: i32, _: u32, _: u32,
) {
    with_state(|st| {
        if hwnd != unsafe { GetForegroundWindow() } {
            return;
        }
        st.result_foreground(hwnd);
        st.capture.prepare(hwnd);
        if hwnd.0 as isize != st.panel_hwnd
            && win::window_pid(hwnd) != unsafe { GetCurrentProcessId() }
            && let Some((id, _, source)) = st.active_entry
            && st.capture.active() == id
            && hwnd.0 as isize != source
            && win::window_pid(hwnd) != win::window_pid(HWND(source as _))
        {
            st.cancel();
        }
    });
}

struct Binding {
    id: i32,
    entry: Shortcut,
    key: Hotkey,
    text: String,
}

/// Keep a working binding until its replacement has actually registered.
/// Equivalent spellings of one combination do not require re-registration.
fn bind(bindings: &mut Vec<Binding>, settings: &HookSettings, ui: &UiSender) {
    let mut desired = vec![(Shortcut::Panel, settings.hotkey_text.clone(), settings.hotkey)];
    for (entry, text) in &settings.shortcuts {
        match myuri_core::hotkey::parse(text) {
            Ok(parsed) => desired.push((*entry, text.clone(), parsed)),
            Err(message) => ui.send(UiMsg::InputNotice(message)),
        }
    }
    // Disabling a binding is explicit. Leave all other working bindings
    // installed while trying new ones.
    bindings.retain(|old| {
        if desired.iter().any(|(entry, _, key)| *entry == old.entry && key.is_none()) {
            unsafe { let _ = UnregisterHotKey(HWND::default(), old.id); }
            false
        } else {
            true
        }
    });
    for (entry, text, key) in desired {
        let Some(key) = key else { continue };
        let previous = bindings.iter().position(|old| old.entry == entry);
        if previous.is_some_and(|i| bindings[i].key == key) {
            continue;
        }
        let Some(id) = (1..=32).find(|id| bindings.iter().all(|binding| binding.id != *id)) else {
            ui.send(UiMsg::InputNotice("全局快捷键数量过多".into()));
            continue;
        };
        let modifiers = HOT_KEY_MODIFIERS(key.modifiers) | MOD_NOREPEAT;
        if unsafe { RegisterHotKey(HWND::default(), id, modifiers, key.vk) }.is_err() {
            let current = previous.map(|i| format!("仍使用 {}", bindings[i].text))
                .unwrap_or_else(|| "此动作尚未绑定".into());
            ui.send(UiMsg::InputNotice(format!("无法注册 {text}，{current}。请在设置中改键")));
            continue;
        }
        if let Some(i) = previous {
            let old = bindings.swap_remove(i);
            unsafe { let _ = UnregisterHotKey(HWND::default(), old.id); }
        }
        bindings.push(Binding { id, entry, key, text });
    }
}

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
        if with_state(|st| st.on_mouse(wparam.0 as u32, info)) == Some(true) {
            return LRESULT(1);
        }
    }
    unsafe { CallNextHookEx(HHOOK::default(), code, wparam, lparam) }
}

impl State {
    fn hide_result(&mut self) {
        if self.result_visible && let Some(result) = self.result {
            self.result_visible = false;
            self.ui.send(UiMsg::HideResult(result));
        }
    }

    fn result_foreground(&mut self, hwnd: HWND) {
        let Some(result) = self.result.filter(|_| self.result_visible) else { return };
        if hwnd.0 as isize == result.hwnd {
            self.result_focused = true;
        } else if !hwnd.0.is_null() && win::window_pid(hwnd) != unsafe { GetCurrentProcessId() }
            && (self.result_focused || hwnd.0 as isize != result.origin)
        {
            // Closing the panel initially restores its source. Once the user
            // clicks the result, returning to that same source also hides it.
            self.hide_result();
        }
    }

    /// Returns whether to swallow the event.
    fn on_mouse(&mut self, message: u32, info: &MSLLHOOKSTRUCT) -> bool {
        self.events = self.events.wrapping_add(1);
        // Input injected by this or any other program is never part of the
        // gesture.
        if info.flags & (LLMHF_INJECTED | LLMHF_LOWER_IL_INJECTED) != 0 {
            return false;
        }
        let pos = Pos::new(info.pt.x, info.pt.y);
        if matches!(message, WM_MOUSEWHEEL | WM_MOUSEHWHEEL) {
            if self.sweep.is_some() {
                self.capture.disarm();
            }
            if self.result_visible && self.result.is_some_and(|r| win::root_window_at(pos).0 as isize != r.hwnd) {
                self.hide_result();
            }
        }
        if matches!(message, WM_LBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN | WM_RBUTTONDOWN)
            && self.capture.active() != 0 && win::root_window_at(pos).0 as isize != self.panel_hwnd
        {
            self.cancel();
        }
        let outcome = match message {
            WM_MOUSEMOVE => {
                if self.gesture.is_idle() {
                    return false;
                }
                if self.sweep.is_some() { self.capture.moved(); }
                self.gesture.motion(pos)
            }
            WM_RBUTTONDOWN => {
                let mut tolerance = 0;
                let mut hold = self.settings.hold_ms;
                if self.gesture.is_idle() {
                    let Some(target) = self.admit(pos) else { return false };
                    hold = target.rule.hold_ms.unwrap_or(hold);
                    let movement = target.rule.move_tolerance.unwrap_or(self.settings.tolerance);
                    tolerance = (movement as f32 * win::scale_at(pos)).round() as i32;
                    let press_id = Temporary::new().0;
                    self.press_id = press_id;
                    self.capture.press(press_id, target.clone(), pos);
                    self.target = Some(target);
                }
                self.gesture.down(pos, win::now_ms(), hold, tolerance)
            }
            WM_RBUTTONUP => self.gesture.up(pos, win::now_ms()),
            // Releasing another button (e.g. finishing a left-drag text
            // selection milliseconds after right-button down) is not a chord;
            // let it reach the app so the selection settles cleanly.
            WM_LBUTTONUP | WM_MBUTTONUP | WM_XBUTTONUP => return false,
            _ => {
                if self.gesture.is_idle() {
                    return false;
                }
                self.gesture.other(pos)
            }
        };
        self.apply(outcome, Some((message, info)));
        outcome.swallow
    }

    /// Decide whether a right-button press may be withheld, and if so which
    /// window the selection will be read from.
    fn admit(&self, pos: Pos) -> Option<WindowInfo> {
        if !self.settings.enabled || !self.settings.allow_capture
            || self.paused.load(Ordering::Relaxed) || win::cursor_hidden()
        {
            return None;
        }
        let under = win::root_window_at(pos);
        if under.0.is_null() || under != unsafe { GetForegroundWindow() }
            || win::window_pid(under) == unsafe { GetCurrentProcessId() }
        {
            return None;
        }
        self.allowed_target(under).filter(|target| !target.rule.disable_gesture)
    }

    fn allowed_target(&self, hwnd: HWND) -> Option<WindowInfo> {
        let Some(target) = self.capture.target(hwnd) else {
            // Foreground metadata may not have arrived yet. Let this click
            // pass through without doing process/token I/O inside the hook.
            self.capture.prepare(hwnd);
            return None;
        };
        if !self.settings.allow_capture || target.rule.deny_read || self.settings.exclude.contains(&target.exe)
            || (self.settings.skip_fullscreen && target.exe != "explorer.exe" && win::is_fullscreen(&target))
        {
            return None;
        }
        Some(target)
    }

    fn cancel(&mut self) {
        self.gesture.take_over();
        if self.press_id != 0 {
            self.capture.cancel_press(self.press_id);
            self.press_id = 0;
        }
        self.target = None;
        self.sweep = None;
        self.active_entry = None;
        let active = self.capture.active();
        if active != 0 && self.capture.end(active) {
            self.ui.send(UiMsg::Dismiss);
        }
    }

    fn on_hotkey(&mut self, entry: Shortcut) {
        let foreground = unsafe { GetForegroundWindow() };
        let active = self.capture.active();
        if active == 0 && entry == Shortcut::Panel && self.panel_hwnd != 0
            && foreground.0 as isize == self.panel_hwnd {
            self.ui.send(UiMsg::Dismiss);
            return;
        }
        if active != 0 && (entry == Shortcut::Panel ||
            self.active_entry.is_some_and(|(id, current, _)| id == active && current == entry))
        {
            self.cancel();
            return;
        }
        self.gesture.take_over();
        self.sweep = None;
        self.target = None;
        if entry == Shortcut::Recall {
            self.cancel();
            if let Some(result) = self.result.filter(|r| !r.ticket.revoked()) {
                self.ui.send(UiMsg::Recall { result });
            } else {
                self.ui.send(UiMsg::InputNotice("没有可召回的即时结果".into()));
            }
            return;
        }
        let pos = win::keyboard_anchor(foreground);
        let (target, fallback_hwnd) = match entry {
            Shortcut::Blank | Shortcut::Clipboard | Shortcut::ClipboardOcr => (None, 0),
            _ => match self.allowed_target(foreground) {
                Some(target) => (Some(target), 0),
                None => {
                    let fallback = if !foreground.0.is_null()
                        && foreground.0 as isize != self.panel_hwnd
                        && win::window_pid(foreground) != unsafe { GetCurrentProcessId() }
                    {
                        foreground.0 as isize
                    } else {
                        0
                    };
                    (None, fallback)
                }
            },
        };
        self.begin(entry, pos, target, fallback_hwnd, None);
    }

    fn begin(
        &mut self,
        entry: Shortcut,
        pos: Pos,
        target: Option<WindowInfo>,
        fallback_hwnd: isize,
        press_id: Option<u64>,
    ) {
        let id = match press_id {
            Some(id) if id != 0 => self.capture.begin_id(id),
            _ => self.capture.begin(),
        };
        self.active_entry = Some((id, entry, unsafe { GetForegroundWindow() }.0 as isize));
        if matches!(entry, Shortcut::Mouse { held: true }) {
            self.sweep = Some(id);
        }
        self.ui.send(UiMsg::Trigger { press: id, pos, entry });
        if entry == Shortcut::Blank {
            return;
        }
        if !self.settings.allow_capture {
            self.ui.send(UiMsg::Captured {
                press: id, capture: Captured::failed("配置无效，已暂停读取"),
            });
        } else if matches!(entry, Shortcut::Clipboard | Shortcut::ClipboardOcr) {
            self.capture.clipboard(id);
        } else {
            let point = matches!(entry, Shortcut::Mouse { .. }).then_some(pos);
            self.capture.resolve(id, target, fallback_hwnd, point);
        }
    }

    fn apply(&mut self, outcome: Outcome, current: Option<(u32, &MSLLHOOKSTRUCT)>) {
        match outcome.effect {
            Effect::None => {}
            Effect::Click { down, up } => {
                if self.press_id != 0 {
                    self.capture.cancel_press(self.press_id);
                    self.press_id = 0;
                }
                self.target = None;
                self.inject(&[button(down, true), button(up, false)]);
            }
            Effect::Flush { at, now } => {
                if self.press_id != 0 {
                    self.capture.cancel_press(self.press_id);
                    self.press_id = 0;
                }
                self.target = None;
                let mut inputs = vec![button(at, true), mouse(now, MOUSE_EVENT_FLAGS(0), 0)];
                if outcome.swallow {
                    inputs.extend(current.and_then(|(message, info)| repeat(message, info)));
                }
                self.inject(&inputs);
            }
            Effect::Trigger { pos, held } => {
                let press_id = std::mem::take(&mut self.press_id);
                let Some(target) = self.target.take() else { return };
                let valid = !self.paused.load(Ordering::Relaxed)
                    && self.settings.enabled && self.settings.allow_capture
                    && !self.settings.exclude.contains(&target.exe)
                    && unsafe { GetForegroundWindow() } == target.handle();
                if valid {
                    self.begin(Shortcut::Mouse { held }, pos, Some(target), 0, Some(press_id));
                } else if press_id != 0 {
                    self.capture.cancel_press(press_id);
                }
            }
            Effect::Release { pos } => {
                if let Some(press) = self.sweep.take() && self.capture.active() == press {
                    self.ui.send(UiMsg::Released { press, pos });
                }
            }
        }
    }

    fn inject(&self, inputs: &[INPUT]) {
        if unsafe { SendInput(inputs, size_of::<INPUT>() as i32) } as usize != inputs.len() {
            self.ui.send(UiMsg::InputNotice("未能完整交还鼠标操作，已停止补发".into()));
        }
    }
}

/// `SendInput` takes physical buttons, which Windows swaps afterwards for
/// left-handed setups, while the hook reports buttons after the swap.
fn swapped() -> bool {
    unsafe { GetSystemMetrics(SM_SWAPBUTTON) != 0 }
}

/// The right button going down or up at `pos`.
fn button(pos: Pos, down: bool) -> INPUT {
    let flags = match (down, swapped()) {
        (true, false) => MOUSEEVENTF_RIGHTDOWN,
        (false, false) => MOUSEEVENTF_RIGHTUP,
        (true, true) => MOUSEEVENTF_LEFTDOWN,
        (false, true) => MOUSEEVENTF_LEFTUP,
    };
    mouse(pos, flags, 0)
}

/// The event the hook just swallowed, as input to send again.
fn repeat(message: u32, info: &MSLLHOOKSTRUCT) -> Option<INPUT> {
    let high = (info.mouseData >> 16) as u16;
    let swap = swapped();
    let (flags, data) = match message {
        WM_LBUTTONDOWN if swap => (MOUSEEVENTF_RIGHTDOWN, 0),
        WM_LBUTTONDOWN => (MOUSEEVENTF_LEFTDOWN, 0),
        WM_LBUTTONUP if swap => (MOUSEEVENTF_RIGHTUP, 0),
        WM_LBUTTONUP => (MOUSEEVENTF_LEFTUP, 0),
        WM_MBUTTONDOWN => (MOUSEEVENTF_MIDDLEDOWN, 0),
        WM_MBUTTONUP => (MOUSEEVENTF_MIDDLEUP, 0),
        WM_XBUTTONDOWN => (MOUSEEVENTF_XDOWN, u32::from(high)),
        WM_XBUTTONUP => (MOUSEEVENTF_XUP, u32::from(high)),
        // The wheel delta is signed; keep the sign when widening.
        WM_MOUSEWHEEL => (MOUSEEVENTF_WHEEL, high as i16 as i32 as u32),
        WM_MOUSEHWHEEL => (MOUSEEVENTF_HWHEEL, high as i16 as i32 as u32),
        _ => return None,
    };
    Some(mouse(Pos::new(info.pt.x, info.pt.y), flags, data))
}

/// Mouse input at an absolute position on the virtual desktop.
fn mouse(pos: Pos, flags: MOUSE_EVENT_FLAGS, data: u32) -> INPUT {
    let (left, top, width, height) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN) as i64,
            GetSystemMetrics(SM_YVIRTUALSCREEN) as i64,
            GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1) as i64,
            GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1) as i64,
        )
    };
    // Windows maps the 0..65535 range back with a truncating multiply, so
    // round up to land on the exact pixel.
    let normalize = |value: i64, origin: i64, extent: i64| {
        (((value - origin) * 65536 + extent - 1) / extent).clamp(0, 65535) as i32
    };
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: normalize(pos.x as i64, left, width),
                dy: normalize(pos.y as i64, top, height),
                mouseData: data,
                dwFlags: flags | MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                time: 0,
                dwExtraInfo: INJECT_TAG,
            },
        },
    }
}
