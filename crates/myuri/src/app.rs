//! Starts the worker threads and runs the UI loop that ties them together.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use gpui_kit::App;

use myuri_core::config::{self, Assistant, Problem, Purpose, Settings};
use myuri_core::gesture::Pos;
use myuri_core::hotkey;

use crate::applog::{self, info};
use crate::capture::{self, CaptureHandle, Content};
use crate::chat::Route;
use crate::config_dir;
use crate::events::{QuickResult, Temporary, UiMsg, UiSender};
use crate::hook::{self, HookHandle, HookSettings, Shortcut};
use crate::panel::Panel;
use crate::tray::{self, TrayHandle};
use crate::models;
use crate::watch;
use crate::window::{self, Opening};
use crate::theme;

pub fn migrate_providers(dir: &Path, replace_defaults: &[&str]) -> Result<(), String> {
    let _edit = myuri_core::edit::ProfileEdit::begin(dir)?;
    crate::secrets::pin_chat_locked(dir)?;
    config::migrate_split_providers_with(dir, replace_defaults, |namespace, id| {
        use crate::secrets;
        if secrets::has_record(namespace, id)? { return Ok(()); }
        let source = config::load_providers(dir).map_err(|e| e.to_string())?.into_iter()
            .find(|p| p.id == id).ok_or("原渠道已移除")?;
        if source.can_migrate_credential(namespace)
            && let Some(stored) = secrets::try_read_in(secrets::NS_CHAT, id)?
            && (source.vertex || !myuri_core::llm::is_service_account(&stored))
        {
            secrets::write_bound(namespace, id, &stored, secrets::destination(&source.base_url, source.vertex))?;
        }
        Ok(())
    })?;
    crate::secrets::pin_profile(dir)
}

/// Settings and assistant permissions gate capture. A broken assistant list
/// must never enable the factory actions, even at first launch.
fn input_policy(
    settings: Result<Settings, Problem>,
    assistants: Result<Vec<Assistant>, Problem>,
    previous: Option<&Settings>,
    problems: &mut Vec<Problem>,
) -> (Settings, Vec<Assistant>, bool) {
    let valid_settings = settings.is_ok();
    let settings = settings.unwrap_or_else(|problem| {
        problems.push(problem);
        previous.cloned().unwrap_or_else(|| {
            let mut safe = Settings::default();
            safe.gesture.enabled = false;
            safe.capture.ctrl_c_fallback = false;
            safe.capture.clipboard_recent_secs = 0;
            safe.hotkey.panel.clear();
            safe
        })
    });
    let assistants = assistants.unwrap_or_else(|problem| {
        problems.push(problem);
        Vec::new()
    });
    let allow = valid_settings && assistants.iter().any(|assistant| assistant.enabled);
    (settings, assistants, allow)
}

pub fn run() {
    let dir = config_dir();
    if let Err(error) = config::ensure_defaults(&dir) {
        info!("config: cannot write the defaults to {}: {error}", dir.display());
    }
    let mut problems = Vec::new();
    if let Err(message) = migrate_providers(&dir, &[]) {
        problems.push(Problem { file: "渠道迁移", message });
    }
    let (settings, assistants, allow_capture) = input_policy(
        config::load_settings(&dir), config::load_assistants(&dir), None, &mut problems,
    );
    applog::set_debug(settings.log.debug);

    let (tx, rx) = async_channel::unbounded();
    let ui = UiSender(tx);
    crate::events::install(ui.clone());
    let paused = Arc::new(AtomicBool::new(false));
    let tray = tray::spawn(paused.clone(), ui.clone());
    let capture = capture::spawn((&settings).into(), ui.clone());
    let hook = hook::spawn(hook_settings(&settings,allow_capture), paused, ui.clone(), capture.clone());
    watch::spawn(dir.clone(), ui.clone());
    info!(
        "started {}: hold {} ms, hotkey {:?}, {} assistants",
        env!("CARGO_PKG_VERSION"),
        settings.gesture.hold_ms,
        settings.hotkey.panel,
        assistants.iter().filter(|assistant| assistant.enabled).count()
    );

    gpui_kit::application().with_assets(gpui_kit::assets::AllAssets).run(move |cx| {
        gpui_kit::init(cx);
        theme::apply_to_components(theme::is_dark(settings.panel.theme, cx.window_appearance()), cx);
        let Some(panel) = Panel::open(cx, settings.panel.theme, &assistants, ui,capture.clone()) else {
            tray.notify("面板窗口创建不出来，Myuri 先退出了，详情见日志");
            hook.quit();
            capture.quit();
            tray.quit();
            cx.quit();
            return;
        };
        hook.set_panel(panel.hwnd());
        let mut running = Running {
            channels:Channels::load(&dir),
            allow_capture,
            document_grants: Vec::new(),
            last_result:None,
            dir,
            settings,
            assistants,
            reported: BTreeMap::new(),
            tray,
            capture,
            hook,
            panel,
            settings_window: None,
            chat_windows: Vec::new(),
        };
        for problem in problems {
            running.report(problem);
        }
        running.review_providers();
        cx.spawn(async move |cx| {
            while let Ok(message) = rx.recv().await {
                if cx.update(|cx| running.handle(message, cx)) {
                    break;
                }
            }
        })
        .detach();
    });
}

fn hook_settings(settings: &Settings, allow_capture:bool) -> HookSettings {
    let keys=&settings.hotkey;
    HookSettings {
        allow_capture,
        shortcuts:vec![
            (Shortcut::Blank,keys.blank.clone()),(Shortcut::Clipboard,keys.clipboard.clone()),
            (Shortcut::ClipboardOcr,keys.clipboard_ocr.clone()),(Shortcut::Translate,keys.translate.clone()),
            (Shortcut::Explain,keys.explain.clone()),(Shortcut::Recall,keys.recall.clone()),(Shortcut::Repeat,keys.repeat.clone()),
        ],
        enabled: allow_capture && settings.gesture.enabled,
        hold_ms: settings.gesture.hold_ms,
        tolerance: settings.gesture.move_tolerance,
        skip_fullscreen: settings.gesture.skip_fullscreen,
        exclude: settings.gesture.exclude.clone(),
        hotkey_text: settings.hotkey.panel.clone(),
        // Already validated when the settings were parsed.
        hotkey: hotkey::parse(&settings.hotkey.panel).ok().flatten(),
    }
}

struct Channels {
    chat: Result<Vec<config::Provider>,String>,
    image:Vec<config::ImageProvider>,
    speech:Vec<config::SpeechProvider>,
    favorites:Vec<config::ModelRef>,
    image_favorites:Vec<config::ModelRef>,
}

impl Channels {
    fn load(dir:&Path)->Self {
        Self { chat:config::load_providers(dir).map_err(|e|e.to_string()),
            image:config::load_image_providers(dir).unwrap_or_default(),
            speech:config::load_speech_providers(dir).unwrap_or_default(),
            favorites:config::load_favorites(dir),image_favorites:config::load_image_favorites(dir) }
    }
}

type ChatHandle=(gpui_kit::AnyWindowHandle, gpui_kit::WeakEntity<crate::window::ChatView>);

struct Running {
    channels:Channels,
    allow_capture:bool,
    document_grants: Vec<(Assistant, Option<String>, std::sync::Weak<AtomicBool>)>,
    last_result: Option<(QuickResult, ChatHandle)>,
    dir: PathBuf,
    settings: Settings,
    assistants: Vec<Assistant>,
    /// The last problem reported for each file, so one mistake is announced
    /// once however many times the file is saved.
    reported: BTreeMap<&'static str, String>,
    tray: TrayHandle,
    capture: CaptureHandle,
    hook: HookHandle,
    panel: Panel,
    /// The settings window, if it has been opened.
    settings_window: Option<(gpui_kit::AnyWindowHandle, gpui_kit::WeakEntity<crate::settings::SettingsView>)>,
    /// Open assistant chat windows, tracked for live theme propagation.
    chat_windows: Vec<(gpui_kit::AnyWindowHandle, gpui_kit::WeakEntity<crate::window::ChatView>)>,
}

impl Running {
    fn document_grant(&mut self, assistant: &Assistant, exe: Option<String>) -> Arc<AtomicBool> {
        let allowed = self.allow_capture && assistant.enabled && self.assistants.contains(assistant)
            && capture::host_rules().is_ok_and(|rules| exe.as_deref().is_none_or(|source|
                !self.settings.gesture.exclude.iter().any(|exe|exe==source)
                    && !rules.for_app(source).deny_read));
        let permit = Arc::new(AtomicBool::new(allowed));
        self.document_grants.retain(|(_,_,grant)| grant.strong_count() != 0);
        self.document_grants.push((assistant.clone(), exe, Arc::downgrade(&permit)));
        permit
    }

    fn set_result(&self, result: Option<QuickResult>, cx: &mut App) {
        self.hook.set_result(result);
        self.panel.set_result(result, cx);
    }

    fn release_result(&mut self, result: QuickResult, cx: &mut App) {
        if self.last_result.as_ref().is_some_and(|(current, _)| *current == result) {
            self.last_result = None;
            self.set_result(None, cx);
        }
    }

    /// Return whether a previous short request was still waiting locally.
    fn retire_result(&mut self, cx: &mut App) -> bool {
        let Some((_, (handle, view))) = self.last_result.take() else { return false };
        self.set_result(None, cx);
        view.upgrade().is_some_and(|view| {
            handle.update(cx, |_, window, cx| view.update(cx, |view, cx| {
                view.retire_quick(window, cx)
            })).unwrap_or(false)
        })
    }

    fn clear_restricted(&mut self, cx: &mut App) {
        let active = self.capture.active();
        if active != 0 && Temporary(active).revoked() && self.capture.end(active) {
            self.capture.disarm();
            self.panel.update(cx, |panel, _, cx| panel.dismiss(cx));
        }
        if self.last_result.as_ref().is_some_and(|(result, _)| result.ticket.revoked()) {
            self.retire_result(cx);
        }
        if window::forget_temporary_terms() {
            for (_, view) in &self.chat_windows {
                if let Some(view) = view.upgrade() {
                    view.update(cx, |_, cx| cx.notify());
                }
            }
        }
    }

    /// Returns true when the application is quitting.
    fn handle(&mut self, message: UiMsg, cx: &mut App) -> bool {
        match message {
            UiMsg::Trigger { press, pos,entry } => {
                if !Temporary(press).revoked() {
                    self.panel.update(cx, |panel,window,cx| panel.trigger(press,pos,entry,window,cx));
                }
            }
            UiMsg::Captured { press, capture } => {
                self.panel.update(cx, |panel, window, cx| panel.captured(press, capture, window, cx));
            }
            UiMsg::Released { press,pos } => {
                self.panel.update(cx, |panel,window,cx| panel.released(press,pos,window,cx));
            }
            UiMsg::Chosen { assistant, capture, anchor, quick, ticket, origin } => {
                if ticket.revoked() { return false; }
                if capture.content.is_some() && (!self.allow_capture || capture.source.as_ref()
                    .is_some_and(|target| self.settings.gesture.exclude.contains(&target.exe))) {
                    self.tray.notify("读取权限已变化，未处理先前选区");
                    return false;
                }
                let source=match &capture.content {
                    Some((_,capture::Origin::Selection))=> if capture.ranges.len()>1 {format!("选区 · {} 段",capture.ranges.len())}else{"选区".to_string()},
                    Some((_,capture::Origin::Clipboard))=>"剪贴板".into(),
                    None=>"空白提问".into()
                };
                let content=capture.content.map(|v|v.0);
                if let Some(Content::Files(files))=content {
                    let dark=theme::is_dark(self.settings.panel.theme,cx.window_appearance());
                    let allowed = self.document_grant(&assistant, capture.source.map(|target| target.exe));
                    crate::document::select(files,assistant,anchor,dark,crate::document::Source {
                        name: source,
                        issue: capture.issue,
                        allowed,
                    },cx);
                    return false;
                }
                self.open_assistant(assistant,content,anchor,None,source,quick.then_some((ticket, origin)),capture.issue.map(String::from),None,cx);
            }
            UiMsg::ManualDocument{assistant,anchor}=>{
                let dark=theme::is_dark(self.settings.panel.theme,cx.window_appearance());
                if self.allow_capture {
                    let allowed = self.document_grant(&assistant, None);
                    crate::document::select(Vec::new(),assistant,anchor,dark,crate::document::Source {
                        name: "手动材料".into(),
                        issue: None,
                        allowed,
                    },cx);
                }
            }
            UiMsg::Document {assistant,anchor,document} => {
                match document.material() {
                    Ok(text)=>self.open_assistant(assistant,Some(Content::Text(text)),anchor,None,
                        document.source(),None,document.issue().map(String::from),Some(document),cx),
                    Err(e)=>self.tray.notify(e),
                }
            }
            UiMsg::Resume(id) => {
                if let Some(conversation) = myuri_core::history::load(&self.dir, &id) {
                    let found=self.assistants.iter().find(|a|a.enabled && conversation.assistant_id.as_ref()
                        .map_or(a.name==conversation.assistant,|id|a.stable_id()==*id));
                    if let Some(a)=found {
                        self.open_assistant(a.clone(),None,crate::win::cursor_pos(),Some(conversation),"历史".into(),None,None,None,cx);
                    }else{
                        self.tray.notify("原助手已移除或停用。历史仅供阅读，请选取需要的内容另开对话");
                    }
                }
            }
            UiMsg::Page(page) => self.show_settings(Some(page), cx),
            UiMsg::Dismiss => self.panel.update(cx, |panel, _, cx| panel.dismiss(cx)),
            UiMsg::Preview(kind) => {
                self.panel.update(cx, |panel, window, cx| panel.preview(kind, window, cx));
            }
            UiMsg::InputNotice(message)=>self.tray.notify(message),
            UiMsg::ResultReleased(result) => self.release_result(result, cx),
            UiMsg::Restricted => self.clear_restricted(cx),
            UiMsg::Recall { result, foreground } => {
                let current = unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() };
                if foreground == current.0 as isize && !result.ticket.revoked()
                    && let Some((ticket, (handle, view))) = &self.last_result && *ticket == result
                {
                    if !self.capture.permits_recall(current, &self.settings.gesture.exclude) {
                        self.tray.notify("当前窗口无法召回即时结果");
                        return false;
                    }
                    if let Some(view) = view.upgrade() {
                        let _ = handle.update(cx, |_, window, cx| view.update(cx, |view, cx| view.recall(window, cx)));
                    }
                    self.release_result(result, cx);
                }
            }
            UiMsg::HideResult(result) => {
                if let Some((ticket, (_, view))) = &self.last_result && *ticket == result
                    && let Some(view) = view.upgrade()
                {
                    view.update(cx, |view, _| view.hide_quick());
                }
            }
            UiMsg::TrayMenu(at) => {
                let dark = theme::is_dark(self.settings.panel.theme, cx.window_appearance());
                crate::traymenu::open(at, dark, self.tray.clone(), cx);
            }
            UiMsg::Settings => self.show_settings(None, cx),
            UiMsg::ConfigChanged => if !myuri_core::backup::restoring(){self.reload(cx)},
            UiMsg::SessionLocked=>{
                self.capture.finish_session();
                self.clear_restricted(cx);
                self.panel.update(cx,|panel,_,cx|panel.dismiss(cx));
                for (handle,view) in &self.chat_windows{
                    if let Some(view)=view.upgrade(){
                        let _=handle.update(cx,|_,window,cx|view.update(cx,|v,cx|v.session_locked(window,cx)));
                    }
                }
            }
            UiMsg::Quit => {
                info!("quit");
                self.shutdown(cx);
                return true;
            }

        }
        false
    }

    /// Open the settings window, or bring it to the front, on `page` if given.
    fn show_settings(&mut self, page: Option<&'static str>, cx: &mut App) {
        if let Err(message) = migrate_providers(&self.dir, &[]) {
            self.report(Problem { file: "渠道迁移", message });
        } else {
            self.reported.remove("渠道迁移");
        }
        // An open window comes to the front; a closed one no longer answers.
        let shown = self.settings_window.as_ref().is_some_and(|(handle, view)| {
            handle
                .update(cx, |_, window, cx| {
                    if let (Some(page), Some(view)) = (page, view.upgrade()) {
                        view.update(cx, |view, cx| view.show_page(page, window, cx));
                    }
                    window.activate_window();
                })
                .is_ok()
        });
        if !shown {
            let dark = theme::is_dark(self.settings.panel.theme, cx.window_appearance());
            theme::apply_to_components(dark, cx);
            self.settings_window = crate::settings::open(self.dir.clone(), dark, page, cx);
        }
    }

    fn open_assistant(
        &mut self,
        mut assistant:Assistant, content:Option<Content>,anchor:Pos,resume:Option<myuri_core::history::Conversation>,
        source:String,quick:Option<(Temporary, isize)>,mut issue:Option<String>,document:Option<crate::document::Selection>,cx:&mut App,
    ) {
        if !self.assistants.iter().any(|a|a==&assistant && a.enabled) {
            self.tray.notify("助手设置已变更，请重新选择"); return;
        }
        assistant.apply_preferences(&self.settings.preferences);
        if matches!(assistant.task(), "ask" | "document") || document.is_some(){assistant.send.clear();}
        let system=match config::try_prompt(&self.dir,&assistant) {
            Ok(text)=>text,
            Err(reason)=>{self.tray.notify(reason);return;}
        };
        if resume.as_ref().is_some_and(|c| c.assistant_id.is_none()) {
            issue=Some("这条历史缺少助手版本，请核对材料和接收方后再继续".into());
        }
        let providers=self.channels.chat.clone();
        let image_providers=self.channels.image.clone();
        let speech_providers=self.channels.speech.clone();
        let last_model = resume.as_ref().and_then(|conversation| {
            conversation.resume_model(providers.as_deref().unwrap_or_default(), &image_providers, &speech_providers)
        });
        let route = match &providers {
            Ok(providers) if resume.is_some() => match &last_model {
                Some((Purpose::Chat,reference))=> Route::to(providers,reference).and_then(|route|{
                    let original=resume.as_ref().and_then(|c|c.messages.iter().rev().filter_map(|m|m.receipt.as_ref())
                        .find(|r|r.purpose==Some(Purpose::Chat)));
                    if original.is_some_and(|r|r.destination==route.destination_id()){Ok(route)}
                    else{Err("此历史缺少可核验的原始接收方。请选择模型并重新确认材料".into())}
                }),
                _=>Err("原对话渠道不可用，请选择当前模型".into()),
            },
            Ok(providers)=>Route::find(&self.settings,providers,&assistant),
            Err(problem)=>Err(problem.to_string()),
        };
        let dark = theme::is_dark(self.settings.panel.theme, cx.window_appearance());
        theme::apply_to_components(dark, cx);
        let opening = Opening {
            system,source,quick:quick.is_some() && issue.is_none() && !assistant.send.is_empty(),issue,document,edit_target:None,
            dark,
            anchor,
            providers: providers.unwrap_or_default(),
            image_providers,
            speech_providers,
            favorites:self.channels.favorites.clone(),
            image_favorites:self.channels.image_favorites.clone(),
            catalog:models::shared(&self.dir),
            default_chat: self.settings.models.get("default").and_then(|v| myuri_core::config::ModelRef::parse(v)),
            default_image: self.settings.image.default.as_deref().and_then(myuri_core::config::ModelRef::parse),
            speech: self.settings.speech.clone(),
            assistant,
            route,
            content,
            resume,
            resume_mode: last_model.filter(|(purpose, _)| *purpose != Purpose::Chat),
        };
        self.chat_windows.retain(|(_, view)| view.upgrade().is_some());
        if quick.is_some_and(|(ticket, _)| ticket.revoked()) { return; }
        if let Some(opened) = window::open(opening, cx) {
            if let Some((ticket, origin)) = quick && let Some(view) = opened.1.upgrade()
                && let Some(result) = view.update(cx, |view, _| view.register_quick(ticket, origin))
            {
                let stopped = self.retire_result(cx);
                self.last_result = Some((result, opened.clone()));
                if ticket.revoked() {
                    self.retire_result(cx);
                    return;
                }
                if stopped { view.update(cx, |view, cx| view.replaced_wait(cx)); }
                self.set_result(Some(result), cx);
            }
            self.chat_windows.push(opened);
        }
    }

    fn shutdown(&self, cx: &mut App) {
        crate::mcp::stop_all();
        window::flush_history();
        self.hook.quit();
        self.capture.quit();
        self.tray.quit();
        cx.quit();
    }

    fn reload(&mut self, cx: &mut App) {
        self.hook.refresh_rules();
        if myuri_core::backup::restoring() {return;}
        let mut problems = Vec::new();
        let (settings, assistants, allow_capture) = input_policy(
            config::load_settings(&self.dir), config::load_assistants(&self.dir), Some(&self.settings), &mut problems,
        );
        for file in [config::SETTINGS_FILE, config::ASSISTANTS_FILE] {
            if !problems.iter().any(|problem| problem.file == file) {
                self.reported.remove(file);
            }
        }

        // Stop old work before enqueuing the new policy. A parse error in an
        // unrelated channel must not suppress a revocation.
        let policies_changed = allow_capture != self.allow_capture
            || self.settings.gesture != settings.gesture || self.settings.capture != settings.capture
            || self.settings.hotkey != settings.hotkey || self.assistants != assistants;
        // app-rules.toml can change on its own without any settings change.
        // Retire the original grant permanently, even if reading is later enabled.
        if !self.document_grants.is_empty() {
            let rules = capture::host_rules();
            self.document_grants.retain(|(assistant, exe, weak)| {
                let Some(grant) = weak.upgrade() else { return false };
                let valid = allow_capture && assistants.contains(assistant)
                    && rules.as_ref().is_ok_and(|rules| exe.as_ref().is_none_or(|source|
                        !settings.gesture.exclude.contains(source) && !rules.for_app(source).deny_read));
                if !valid { grant.store(false, std::sync::atomic::Ordering::Release); }
                valid
            });
        }
        if policies_changed {
            self.capture.allow(false);
            self.capture.end(self.capture.active());
            self.capture.finish_session();
            self.panel.update(cx, |panel,_,cx| panel.dismiss(cx));
            self.allow_capture = allow_capture;
            if !allow_capture {
                Temporary::new().revoke_through();
                self.clear_restricted(cx);
            }
            self.capture.apply((&settings).into());
            self.hook.apply(hook_settings(&settings, allow_capture));
        }
        if settings != self.settings {
            applog::set_debug(settings.log.debug);
            let theme = settings.panel.theme;
            let dark = theme::is_dark(theme, cx.window_appearance());
            theme::apply_to_components(dark, cx);
            if theme != self.settings.panel.theme {
                if let Some((handle, view)) = &self.settings_window {
                    let _ = handle.update(cx, |_, window, cx| {
                        if let Some(view) = view.upgrade() {
                            view.update(cx, |view, cx| view.apply_theme(theme, window, cx));
                        }
                    });
                }
                self.chat_windows.retain(|(handle, view)| {
                    let Some(view) = view.upgrade() else {
                        return false;
                    };
                    handle
                        .update(cx, |_, window, cx| {
                            view.update(cx, |view, cx| view.sync_theme(theme, window, cx));
                        })
                        .is_ok()
                });
            }
            self.panel.update(cx, |panel, window, cx| {
                panel.apply_theme(theme, window);
                cx.notify();
            });
            self.settings = settings;
            info!("config: settings reloaded");
        }
        if assistants != self.assistants {
            self.assistants = assistants.clone();
            self.panel.update(cx, |panel, _, cx| {
                panel.set_assistants(assistants);
                cx.notify();
            });
            info!("config: assistants reloaded");
        }
        for problem in problems {
            self.report(problem);
        }
        let chat = config::load_providers(&self.dir);
        let images = config::load_image_providers(&self.dir);
        let speech = config::load_speech_providers(&self.dir);
        for (file, problem) in [
            (config::PROVIDERS_FILE, chat.as_ref().err()),
            (config::IMAGE_PROVIDERS_FILE, images.as_ref().err()),
            (config::SPEECH_PROVIDERS_FILE, speech.as_ref().err()),
        ] {
            if let Some(problem) = problem {
                self.report_problem(problem);
            } else {
                self.reported.remove(file);
            }
        }
        self.channels=Channels {
            chat:chat.map_err(|e|e.to_string()), image:images.unwrap_or_default(),speech:speech.unwrap_or_default(),
            favorites:config::load_favorites(&self.dir),image_favorites:config::load_image_favorites(&self.dir),
        };
        crate::brand::invalidate();
    }

    fn review_providers(&mut self) {
        let chat = config::load_providers(&self.dir);
        let images = config::load_image_providers(&self.dir);
        let speech = config::load_speech_providers(&self.dir);
        for (file, problem) in [
            (config::PROVIDERS_FILE, chat.as_ref().err()),
            (config::IMAGE_PROVIDERS_FILE, images.as_ref().err()),
            (config::SPEECH_PROVIDERS_FILE, speech.as_ref().err()),
        ] {
            if let Some(problem) = problem {
                self.report_problem(problem);
            } else {
                self.reported.remove(file);
            }
        }
        crate::brand::invalidate();
    }

    fn report(&mut self, problem: Problem) {
        self.report_problem(&problem);
    }

    fn report_problem(&mut self, problem: &Problem) {
        if self.reported.get(problem.file) != Some(&problem.message) {
            // Parser errors may interpolate values from headers, prompts or
            // environment entries. Keep details in the local settings view.
            info!("config: unavailable or invalid {}", problem.file);
            self.tray.notify(format!("{} 无法使用，请在设置中核对", problem.file));
            self.reported.insert(problem.file, problem.message.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn problem(file: &'static str) -> Problem {
        Problem { file, message: "fixture".into() }
    }

    #[test]
    fn damaged_assistant_file_never_enables_factory_actions() {
        let mut errors = Vec::new();
        let (settings, assistants, allow) = input_policy(
            Ok(Settings::default()), Err(problem(config::ASSISTANTS_FILE)), None, &mut errors,
        );
        assert!(assistants.is_empty());
        assert!(!hook_settings(&settings, allow).enabled);
        assert!(!allow);
        assert_eq!(errors.len(), 1);
    }

    #[test]
    fn reload_applies_revocations_independently_of_channel_errors() {
        let mut errors = vec![problem(config::SPEECH_PROVIDERS_FILE)];
        let mut restricted = Settings::default();
        restricted.gesture.enabled = false;
        restricted.gesture.exclude.push("blocked.exe".into());
        let assistants = config::parse_assistants(config::DEFAULT_ASSISTANTS).unwrap();
        let (active, _, allow) = input_policy(Ok(restricted), Ok(assistants.clone()), None, &mut errors);
        assert!(allow);
        assert!(!hook_settings(&active, allow).enabled);
        assert!(active.gesture.exclude.iter().any(|exe| exe == "blocked.exe"));
        let (paused, _, allow) = input_policy(
            Err(problem(config::SETTINGS_FILE)), Ok(assistants), Some(&active), &mut errors,
        );
        assert!(!allow);
        assert_eq!(paused.gesture.exclude, active.gesture.exclude);
    }
}
