//! A one-shot launch from an editor or the browser. No listening socket or input hook.
use crate::{
    capture::Content,
    chat::Route,
    config_dir, models, theme,
    window::{self, Opening},
};
use gpui_kit::{
    App, AppContext, Bounds, Context, InteractiveElement, IntoElement, ParentElement, Render,
    StatefulInteractiveElement, Styled, TitlebarOptions, Window, WindowBounds, WindowOptions, div, px, size,
};
use myuri_core::config;
use serde::Deserialize;
use std::{
    io::{self, BufRead, Read, Write},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

const LIMIT: usize = 1024 * 1024;

#[derive(Clone)]
pub struct EditTarget {
    id: String,
    used: Arc<AtomicBool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    id: String,
    task: String,
    text: String,
}

pub fn is_bridge(args: &[String]) -> bool {
    args.first()
        .is_some_and(|arg| arg == "editor" || arg.starts_with("chrome-extension://"))
}

fn read_packet(browser: bool) -> Result<Vec<u8>, String> {
    let mut input = io::stdin().lock();
    let mut payload = Vec::new();
    if browser {
        let mut length = [0; 4];
        input.read_exact(&mut length).map_err(|_| "浏览器没有发送材料")?;
        let size = u32::from_le_bytes(length) as usize;
        if size > LIMIT {
            return Err("材料过长".into());
        }
        payload.resize(size, 0);
        input.read_exact(&mut payload).map_err(|_| "未收到完整选区")?;
    } else {
        input
            .take((LIMIT + 1) as u64)
            .read_until(b'\n', &mut payload)
            .map_err(|_| "未收到编辑器材料")?;
        if payload.len() > LIMIT || payload.last() != Some(&b'\n') {
            return Err("消息过长或未结束".into());
        }
    }
    Ok(payload)
}

fn packet(browser: bool, value: serde_json::Value) -> Result<(), String> {
    let data = value.to_string();
    if data.len() > LIMIT {
        return Err("回复过长，请手动复制".into());
    }
    let mut out = io::stdout().lock();
    if browser {
        out.write_all(&(data.len() as u32).to_le_bytes())
            .map_err(|_| "浏览器连接中断")?;
    }
    out.write_all(data.as_bytes())
        .and_then(|_| if browser { Ok(()) } else { out.write_all(b"\n") })
        .and_then(|_| out.flush())
        .map_err(|_| "原应用已断开".to_string())
}

impl EditTarget {
    pub fn apply(&self, candidate: &str) -> Result<(), String> {
        if self.used.swap(true, Ordering::AcqRel) {
            return Err("已经提交过此修改".into());
        }
        packet(false, serde_json::json!({"id":self.id,"candidate":candidate}))?;
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        std::thread::spawn(move || {
            let _ = tx.send(read_packet(false));
        });
        let bytes = rx
            .recv_timeout(Duration::from_secs(15))
            .map_err(|_| "编辑器未确认，结果未知，请检查原文")??;
        let ack: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_| "无效的编辑器回执")?;
        if ack["id"] != self.id || ack["applied"] != true {
            return Err("原文、选区或版本已变化，未收到成功回执".into());
        }
        Ok(())
    }
}

fn candidates(assistants: Vec<config::Assistant>, task: &str) -> Vec<config::Assistant> {
    assistants
        .into_iter()
        .filter(|assistant| {
            assistant.enabled && assistant.task() == task && assistant.accepts(Some(config::ContentKind::Text))
        })
        .collect()
}

struct Request {
    input: Input,
    browser: bool,
    settings: config::Settings,
    assistants: Vec<config::Assistant>,
    providers: Vec<config::Provider>,
    notice: Option<String>,
    opened: bool,
}

impl Request {
    fn open(&mut self, index: usize, cx: &mut App) -> Result<(), String> {
        if self.opened {
            return Ok(());
        }
        let dir = config_dir();
        let mut assistant = self.assistants.get(index).ok_or("此助手不可用")?.clone();
        // The picker can remain open while settings are edited elsewhere.
        if config::load_settings(&dir).map_err(|e| e.to_string())? != self.settings
            || candidates(
                config::load_assistants(&dir).map_err(|e| e.to_string())?,
                &self.input.task,
            ) != self.assistants
        {
            return Err("助手或设置已变化，请从原应用重新选择".into());
        }
        assistant.window.close_on_blur = false;
        assistant.apply_preferences(&self.settings.preferences);
        let system = config::try_prompt(&dir, &assistant)?;
        crate::secrets::pin_chat(&dir)?;
        let providers = config::load_providers(&dir).map_err(|e| e.to_string())?;
        if providers != self.providers {
            return Err("渠道配置已更改，请从原应用重新选择接收方".into());
        }
        let route = Route::find(&self.settings, &providers, &assistant);
        let edit_target = (!self.browser && self.input.task == "polish").then(|| EditTarget {
            id: self.input.id.clone(),
            used: Arc::new(AtomicBool::new(false)),
        });
        let dark = theme::is_dark(self.settings.panel.theme, cx.window_appearance());
        let opening = Opening {
            assistant,
            system,
            route,
            source: if self.browser {
                "浏览器选区"
            } else {
                "VS Code 选区"
            }
            .into(),
            content: Some(Content::Text(self.input.text.clone())),
            quick: false,
            issue: None,
            document: None,
            edit_target,
            dark,
            anchor: crate::win::cursor_pos(),
            providers,
            image_providers: vec![],
            speech_providers: vec![],
            favorites: config::load_favorites(&dir),
            image_favorites: vec![],
            catalog: models::shared(&dir),
            default_chat: self
                .settings
                .models
                .get("default")
                .and_then(|s| config::ModelRef::parse(s)),
            default_image: None,
            speech: Default::default(),
            resume: None,
            resume_mode: None,
        };
        if window::open(opening, cx).is_none() {
            return Err("无法打开助手窗口".into());
        }
        self.opened = true;
        Ok(())
    }
}

impl Render for Request {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = theme::palette(theme::is_dark(self.settings.panel.theme, window.appearance()));
        let choices = self.assistants.iter().enumerate().map(|(index, assistant)| {
            let model = self
                .settings
                .model_for(assistant)
                .map(|m| {
                    let origin = self
                        .providers
                        .iter()
                        .find(|p| p.id == m.provider && p.enabled)
                        .and_then(|p| url::Url::parse(&p.base_url).ok())
                        .map(|url| url.origin().ascii_serialization())
                        .unwrap_or_else(|| "渠道不可用".into());
                    format!("{}/{} · {origin}", m.provider, m.model)
                })
                .unwrap_or_else(|_| "未配置模型".into());
            div()
                .id(("choice", index))
                .flex_none()
                .flex()
                .flex_col()
                .gap(px(3.0))
                .px(px(10.0))
                .py(px(8.0))
                .rounded(px(7.0))
                .cursor_pointer()
                .hover(move |el| el.bg(p.selected))
                .child(div().truncate().child(assistant.name.clone()))
                .child(div().text_size(px(12.0)).text_color(p.muted).truncate().child(model))
                .on_click(cx.listener(move |this, _, window, cx| match this.open(index, cx) {
                    Ok(()) => window.remove_window(),
                    Err(error) => {
                        this.notice = Some(error);
                        cx.notify();
                    }
                }))
        });
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .p(px(14.0))
            .bg(p.surface)
            .font(theme::sans())
            .text_color(p.ink)
            .text_size(px(14.0))
            .child(div().text_color(p.muted).child(self.notice.clone().unwrap_or_else(|| {
                format!(
                    "已选 {} 字。请核对助手和接收方，关闭可取消。",
                    self.input.text.chars().count()
                )
            })))
            .child(
                div()
                    .id("choices")
                    .flex_1()
                    .min_h(px(0.0))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .children(choices),
            )
    }
}

pub fn run(args: &[String]) -> Result<(), String> {
    let browser = args[0] != "editor";
    let request: Input = serde_json::from_slice(&read_packet(browser)?).map_err(|_| "无法识别接入请求")?;
    if request.text.trim().is_empty()
        || request.id.len() > 80
        || request.id.is_empty()
        || !matches!(request.task.as_str(), "explain" | "translate" | "polish" | "summarize")
        || (browser && request.task == "polish")
    {
        return Err("操作或选区无效".into());
    }
    let dir = config_dir();
    let settings = config::load_settings(&dir).map_err(|e| e.to_string())?;
    let assistants = candidates(config::load_assistants(&dir).map_err(|e| e.to_string())?, &request.task);
    if assistants.is_empty() {
        return Err("当前未启用对应的文字助手".into());
    }
    let id = request.id.clone();
    let providers = config::load_providers(&dir).map_err(|e| e.to_string())?;
    let mut prompt = Request {
        input: request,
        browser,
        settings,
        assistants,
        providers,
        notice: None,
        opened: false,
    };
    gpui_kit::application()
        .with_assets(gpui_kit::assets::AllAssets)
        .run(move |cx| {
            gpui_kit::init(cx);
            let dark = theme::is_dark(prompt.settings.panel.theme, cx.window_appearance());
            theme::apply_to_components(dark, cx);
            if prompt.assistants.len() == 1 {
                if let Err(error) = prompt.open(0, cx) {
                    prompt.notice = Some(error);
                }
            }
            if !prompt.opened {
                let options = WindowOptions {
                    titlebar: Some(TitlebarOptions {
                        title: Some("选择助手".into()),
                        ..Default::default()
                    }),
                    window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                        None,
                        size(px(380.), px(300.)),
                        cx,
                    ))),
                    ..Default::default()
                };
                if gpui_kit::open_window(options, cx, |_, cx| cx.new(|_| prompt)).is_err() {
                    cx.quit();
                    return;
                }
            }
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    crate::mcp::stop_all();
                    window::flush_history();
                    cx.quit();
                }
            })
            .detach();
        });
    if browser {
        packet(true, serde_json::json!({"id":id,"closed":true}))?;
    }
    Ok(())
}

pub fn browser_manifest(extension: &str, executable: &std::path::Path) -> Result<String, String> {
    if extension.len() != 32 || !extension.bytes().all(|b| (b'a'..=b'p').contains(&b)) {
        return Err("请输入 32 位浏览器扩展 ID".into());
    }
    let path = executable.to_str().ok_or("程序路径无法编码")?;
    serde_json::to_string_pretty(&serde_json::json!({
        "name":"com.myuri.selection","description":"Myuri selected text",
        "path":path,"type":"stdio","allowed_origins":[format!("chrome-extension://{extension}/")]
    }))
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ambiguous_task_does_not_select_the_first_configured_route() {
        let list = config::parse_assistants(
            r#"
[[assistant]]
name="local"
task="translate"
[[assistant]]
name="remote"
task="translate"
[[assistant]]
name="disabled"
task="translate"
enabled=false
[[assistant]]
name="images"
task="translate"
input=["image"]
"#,
        )
        .unwrap();
        let matches = candidates(list, "translate");
        assert_eq!(matches.len(), 2);
        assert_eq!(matches[0].name, "local");
        assert_eq!(matches[1].name, "remote");
    }

    #[test]
    fn manifest_uses_exact_extension_identity() {
        assert!(browser_manifest("*", std::path::Path::new("myuri.exe")).is_err());
        let id = "ab".repeat(16);
        let result = browser_manifest(&id, std::path::Path::new("myuri.exe")).unwrap();
        assert!(result.contains(&format!("chrome-extension://{id}/")));
        assert!(!result.contains('*'));
    }
    #[test]
    fn bridge_rejects_unrequested_page_data() {
        assert!(
            serde_json::from_str::<Input>(r#"{"id":"test","task":"explain","text":"选区","page":"未选择的内容"}"#)
                .is_err()
        );
    }
}
