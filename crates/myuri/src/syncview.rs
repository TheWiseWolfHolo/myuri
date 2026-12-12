//! The sync page of the settings window: export the configuration to a
//! file, import one, or keep a copy on a WebDAV server.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::{
    AppContext, Context, Entity, EventEmitter, InteractiveElement, IntoElement, ParentElement,
    PathPromptOptions, Render, StatefulInteractiveElement, Styled, Subscription, Window, div, px,
};

use myuri_core::backup::{self, Bundle, Credentials, RestorePlan};
use myuri_core::config;
use myuri_core::edit::{self, Field};

use crate::historyview::now;
use crate::settings::{boxed, button, field, heading, switch};
use crate::theme::Palette;
use crate::{net, secrets};

/// The files on disk were replaced by those of a backup.
pub struct Restored;

pub struct SyncView {
    dir: PathBuf,
    palette: Palette,
    url: Entity<InputState>,
    user: Entity<InputState>,
    password: Entity<InputState>,
    preview: Option<RestorePlan>,
    restore_keys: bool,
    _changes: Vec<Subscription>,
    /// Locks the entire archive independently of WebDAV login.
    lock: Entity<InputState>,
    with_keys: bool,
    with_history: bool,
    busy: bool,
    status: Option<(bool, String)>,
}

impl EventEmitter<Restored> for SyncView {}

/// What a backup is made from, gathered on the UI thread.
struct Recipe {
    dir: PathBuf,
    with_history: bool,
    with_keys: bool,
    lock: String,
}

struct Vault;
impl Credentials for Vault {
    fn read(&self, name: &str) -> Result<Option<String>, String> {
        let (ns,id) = backup::provider_credential(name).ok_or("未知渠道凭据")?;
        secrets::try_read_in(ns, id)
    }

    fn put(&self, name: &str, value: &str) -> Result<(), String> {
        let (ns,id) = backup::provider_credential(name).ok_or("未知渠道凭据")?;
        secrets::write_in(ns, id, value)
    }

    fn remove(&self, name: &str) -> Result<(), String> {
        let (ns,id) = backup::provider_credential(name).ok_or("未知渠道凭据")?;
        secrets::delete_in(ns, id).map(|_| ())
    }
}

impl Recipe {
    fn pack(&self) -> Result<Vec<u8>, String> {
        if self.with_history { crate::window::flush_history(); }
        let edit = myuri_core::edit::ProfileEdit::begin(&self.dir)?;
        let files = backup::collect(&self.dir, self.with_history)?;
        let mut keys = BTreeMap::new();
        if self.with_keys {
            for name in backup::targets(&files)?.keys() {
                if let Some(key) = Vault.read(name)? {
                    keys.insert(name.clone(), key);
                }
            }
            for config in [config::PROVIDERS_FILE, config::IMAGE_PROVIDERS_FILE, config::SPEECH_PROVIDERS_FILE] {
                if let Some(original) = files.get(config)
                    && backup::read_bounded(&self.dir.join(config), backup::MAX_ARCHIVE)? != *original {
                    return Err("导出期间渠道地址已变化，请重新导出".into());
                }
            }
        }
        drop(edit);
        backup::pack(&files, Some((&keys, &self.lock)), now())
    }
}

enum Finished {
    Done(String),
    Preview(RestorePlan),
    Restored(String),
}

fn preview(dir: &Path, bytes: &[u8], password: &str) -> Result<Finished, String> {
    let bundle = Bundle::unlock(bytes, password)?;
    crate::window::flush_history();
    bundle.prepare(dir).map(Finished::Preview)
}

fn webdav(url: &str, user: &str) -> Result<(String, String),String> {
    use sha2::{Digest,Sha256};
    if !config::valid_endpoint(url) || user.contains([':', '\r','\n', '\0']) {
        return Err("请检查 WebDAV 地址和用户名".into());
    }
    let parsed = url::Url::parse(url).map_err(|_| "WebDAV 地址无效")?;
    let local = match parsed.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain("localhost")) => true,
        _ => false,
    };
    if (parsed.scheme() != "https" && !local) || parsed.query().is_some() {
        return Err("WebDAV 请使用不带查询参数的 HTTPS 地址。仅本机允许 HTTP".into());
    }
    let base = parsed.as_str().trim_end_matches('/');
    let name = format!("{}-{:x}", backup::WEBDAV_KEY, Sha256::digest(format!("{base}\0{user}").as_bytes()));
    Ok((format!("{base}/{}", backup::REMOTE_NAME), name))
}

/// Always set a header. WinHTTP disables automatic redirects for requests
/// carrying headers, including anonymous downloads of private archives.
fn basic(user: &str, password: &str) -> Vec<(String, String)> {
    let mut headers = vec![("accept".into(), "application/json".into())];
    if !user.is_empty() || !password.is_empty() {
        let token = crate::win::base64(format!("{user}:{password}").as_bytes());
        headers.push(("authorization".into(), format!("Basic {token}")));
    }
    headers
}

impl SyncView {
    pub fn set_palette(&mut self, palette: Palette, cx: &mut Context<Self>) {
        self.palette = palette;
        cx.notify();
    }

    pub fn new(dir: PathBuf, palette: Palette, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let settings = config::load_settings(&dir).map(|settings| settings.sync).unwrap_or_default();
        let mut line = |hint: &'static str, value: &str, masked: bool| {
            let value = value.to_string();
            cx.new(|cx| {
                let mut input = InputState::new(window, cx).masked(masked).placeholder(hint);
                input.set_value(value, window, cx);
                input
            })
        };
        let url = line("https://dav.example.com/myuri", &settings.webdav_url, false);
        let user = line("用户名", &settings.webdav_user, false);
        let password = line("另一个地址或用户名需要重新输入密码", "", true);
        let lock = line("加密整份备份，恢复时填写相同密码", "", true);
        let changes = [&url, &user].into_iter().map(|input| {
            cx.subscribe_in(input, window, |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::Change) {
                    this.password.update(cx, |field, cx| field.set_value("", window, cx));
                }
            })
        }).collect();
        Self {
            url, user, password, lock,
            preview: None, restore_keys: false, _changes: changes,
            with_keys: false,
            with_history: settings.history,
            busy: false,
            status: None,
            dir,
            palette,
        }
    }

    fn read(&self, input: &Entity<InputState>, cx: &Context<Self>) -> String {
        input.read(cx).value().trim().to_string()
    }

    fn recipe(&self, cx: &Context<Self>) -> Result<Recipe, String> {
        let lock = self.lock.read(cx).value().to_string();
        if lock.is_empty() {
            return Err("请先设置整包备份密码。恢复时需要同一密码".into());
        }
        Ok(Recipe { dir: self.dir.clone(), with_history: self.with_history, with_keys: self.with_keys, lock })
    }

    fn report(&mut self, outcome: Result<String, String>, cx: &mut Context<Self>) {
        self.busy = false;
        self.status = Some(match outcome {
            Ok(message) => (true, message),
            Err(reason) => (false, reason),
        });
        cx.notify();
    }

    fn remote(&self, cx: &Context<Self>) -> Result<(String, Vec<(String, String)>), String> {
        let user = self.read(&self.user, cx);
        let (address, target) = webdav(&self.read(&self.url, cx), &user)?;
        let mut password = self.password.read(cx).value().to_string();
        if password.is_empty() {
            password = secrets::try_read_in(secrets::NS_CHAT, &target)?.unwrap_or_default();
        }
        if !user.is_empty() && password.is_empty() {
            return Err("当前 WebDAV 地址和用户名未绑定密码，请重新输入".into());
        }
        Ok((address, basic(&user, &password)))
    }

    fn save_login(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy { return; }
        let url = self.read(&self.url, cx);
        let user = self.read(&self.user, cx);
        let password = self.password.read(cx).value().to_string();
        let outcome = (|| -> Result<String, String> {
            let (_, target) = webdav(&url, &user)?;
            let path = self.dir.join(config::SETTINGS_FILE);
            let old = fs::read_to_string(&path).map_err(|error| error.to_string())?;
            let updated = edit::set_setting(&old, "sync", "webdav_url", Field::Text(url))
                .and_then(|source| edit::set_setting(&source, "sync", "webdav_user", Field::optional(&user)))
                .and_then(|source| edit::set_setting(&source, "sync", "history", Field::Flag(self.with_history)))?;
            config::parse_settings(&updated)?;
            edit::publish(&self.dir, &[edit::Change {
                name: config::SETTINGS_FILE,
                before: Some(old.as_bytes()),
                after: updated.as_bytes(),
            }])?;
            if !password.is_empty() {
                secrets::write_in(secrets::NS_CHAT, &target, &password)
                    .map_err(|e| format!("地址已保存，登录密码未保存。{e}"))?;
            }
            Ok("已保存地址和账号设置。密码仅用于该地址与用户名。".into())
        })();
        if outcome.is_ok() {
            self.password.update(cx, |input, cx| input.set_value("", window, cx));
        }
        self.report(outcome, cx);
    }

    fn run(&mut self, work: impl FnOnce() -> Result<Finished, String> + Send + 'static, cx: &mut Context<Self>) {
        self.busy = true;
        self.status = None;
        self.preview = None;
        self.restore_keys = false;
        let (tx, rx) = async_channel::bounded(1);
        std::thread::spawn(move || { let _ = tx.send_blocking(work()); });
        cx.spawn(async move |this, cx| {
            let outcome = rx.recv().await.unwrap_or_else(|_| Err("备份任务中断，请核对本机文件".into()));
            let _ = this.update(cx, |this, cx| {
                match outcome {
                    Ok(Finished::Preview(plan)) => {
                        this.preview = Some(plan);
                        this.busy = false;
                        cx.notify();
                    }
                    Ok(Finished::Restored(message)) => {
                        cx.emit(Restored);
                        this.report(Ok(message), cx);
                    }
                    Ok(Finished::Done(message)) => this.report(Ok(message), cx),
                    Err(error) => this.report(Err(error), cx),
                }
            });
        }).detach();
        cx.notify();
    }

    fn commit(&mut self, cx: &mut Context<Self>) {
        if self.busy { return; }
        let Some(plan) = self.preview.take() else { return };
        let with_keys = self.restore_keys;
        let dir = self.dir.clone();
        self.run(move || {
            crate::window::flush_history();
            let result = plan.commit(&dir, now(), with_keys, &Vault);
            crate::events::post(crate::events::UiMsg::ConfigChanged);
            result.map(Finished::Restored)
        }, cx);
    }

    fn export(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let recipe = match self.recipe(cx) {
            Ok(recipe) => recipe,
            Err(reason) => return self.report(Err(reason), cx),
        };
        let home = std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_default();
        let chosen = cx.prompt_for_new_path(&home.join("Documents"), Some(backup::REMOTE_NAME));
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(path))) = chosen.await else { return };
            let _ = this.update(cx, |this, cx| {
                if this.busy {
                    return;
                }
                this.run(
                    move || {
                        let bytes = recipe.pack()?;
                        let temp = path.with_file_name(format!(".myuri-{}.tmp", uuid::Uuid::new_v4()));
                        let written = fs::write(&temp, &bytes).and_then(|_| fs::rename(&temp, &path));
                        if let Err(error) = written {
                            let _ = fs::remove_file(&temp);
                            return Err(error.to_string());
                        }
                        Ok(Finished::Done(format!("已加密导出到 {}", path.display())))
                    },
                    cx,
                );
            });
        })
        .detach();
    }

    fn import(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let lock = self.lock.read(cx).value().to_string();
        let dir = self.dir.clone();
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("导入".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = chosen.await else { return };
            let Some(path) = paths.into_iter().next() else { return };
            let _ = this.update(cx, |this, cx| {
                if this.busy {
                    return;
                }
                this.run(
                    move || {
                        let bytes = backup::read_bounded(&path, backup::MAX_ARCHIVE)?;
                        preview(&dir, &bytes, &lock)
                    },
                    cx,
                );
            });
        })
        .detach();
    }

    fn upload(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let prepared = self.recipe(cx).and_then(|recipe| self.remote(cx).map(|remote| (recipe, remote)));
        let (recipe, (address, headers)) = match prepared {
            Ok(prepared) => prepared,
            Err(reason) => return self.report(Err(reason), cx),
        };
        self.run(
            move || {
                let bytes = recipe.pack()?;
                net::put(&address, &headers, &bytes)?;
                Ok(Finished::Done(format!("已加密上传，{} KB", bytes.len().div_ceil(1024))))
            },
            cx,
        );
    }

    fn download(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let (address, headers) = match self.remote(cx) {
            Ok(remote) => remote,
            Err(reason) => return self.report(Err(reason), cx),
        };
        let lock = self.lock.read(cx).value().to_string();
        let dir = self.dir.clone();
        self.run(move || preview(&dir, &net::get(&address, &headers)?, &lock), cx);
    }
}

impl Render for SyncView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.palette;
        let toggle = |id: &'static str, label: &'static str, on: bool| {
            div().flex().items_center().gap(px(10.0)).child(switch(id, on, palette)).child(label)
        };
        let contents = div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(
                toggle("with-history", "带上对话历史", self.with_history).id("row-history").on_click(cx.listener(
                    |this, _, _, cx| {
                        this.with_history = !this.with_history;
                        cx.notify();
                    },
                )),
            )
            .child(toggle("with-keys", "带上渠道密钥（不含 WebDAV 登录）", self.with_keys).id("row-keys").on_click(
                cx.listener(|this, _, _, cx| {
                    this.with_keys = !this.with_keys;
                    cx.notify();
                }),
            ));
        let busy = self.busy;
        let act = |id: &'static str, label: &'static str, primary: bool| {
            button(id, label, primary, palette).when_busy(busy)
        };
        let status = self.status.clone().map(|(ok, message)| {
            div().text_size(px(12.5)).text_color(if ok { palette.muted } else { palette.accent }).child(message)
        });
        div()
            .id("sync")
            .size_full()
            .overflow_y_scroll()
            .border_l_1()
            .border_color(palette.hairline)
            .px(px(26.0))
            .pt(px(6.0))
            .pb(px(26.0))
            .flex()
            .flex_col()
            .gap(px(18.0))
            .child(heading("备份与同步".into(), palette))
            .child(div().text_size(px(12.5)).text_color(palette.muted)
                .child("单个备份最多 128 MiB。整包加密包含设置、助手、提示、图标、技能说明和 MCP 配置。配置中的自定义请求头和环境变量也会进入备份。历史不包含生成的媒体文件。插件、授权和执行目录不随备份迁移。"))
            .child(field("备份里放什么", contents, palette))
            .child(field("整包备份密码", boxed(Input::new(&self.lock).appearance(false), palette), palette))
            .child(
                field(
                    "备份文件",
                    div()
                        .flex()
                        .gap(px(8.0))
                        .child(act("export", "导出到文件", false).on_click(cx.listener(|this, _, _, cx| this.export(cx))))
                        .child(act("import", "从文件导入", false).on_click(cx.listener(|this, _, _, cx| this.import(cx)))),
                    palette,
                ),
            )
            .child(field("WebDAV 地址", boxed(Input::new(&self.url).appearance(false), palette), palette))
            .child(field("用户名", boxed(Input::new(&self.user).appearance(false), palette), palette))
            .child(field("密码", boxed(Input::new(&self.password).appearance(false), palette), palette))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(act("save-login", "保存登录设置", false).on_click(cx.listener(|this, _, window, cx| this.save_login(window, cx))))
                    .child(act("upload", "上传到 WebDAV", true).on_click(cx.listener(|this, _, _, cx| this.upload(cx))))
                    .child(
                        act("download", "从 WebDAV 恢复", false).on_click(cx.listener(|this, _, _, cx| this.download(cx))),
                    )
                    .children(busy.then(|| div().text_size(px(12.5)).text_color(palette.muted).child("正在处理"))),
            )
            .children(status)
            .children(self.preview.as_ref().map(|plan| {
                div().flex_none().flex().flex_col().gap(px(10.0)).py(px(12.0)).border_t_1().border_color(palette.hairline)
                    .child(heading("恢复前核对".into(), palette))
                    .child(div().text_size(px(13.0)).line_height(px(20.0)).child(plan.summary()))
                    .children(plan.has_keys().then(|| {
                        toggle("restore-keys", "同时导入密钥，替换以上同目标的本机密钥", self.restore_keys)
                            .id("row-restore-keys")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.restore_keys = !this.restore_keys;
                                cx.notify();
                            }))
                    }))
                    .child(div().flex().gap(px(8.0))
                        .child(button("cancel-import", "取消", false, palette).on_click(cx.listener(|this, _, _, cx| {
                            this.preview = None;
                            this.restore_keys = false;
                            cx.notify();
                        })))
                        .child(button("apply-import", "确认恢复", true, palette)
                            .on_click(cx.listener(|this, _, _, cx| this.commit(cx)))))
            }))
    }
}

/// Dims a button and stops its clicks while work is in flight.
trait WhenBusy {
    fn when_busy(self, busy: bool) -> Self;
}

impl WhenBusy for gpui_kit::Stateful<gpui_kit::Div> {
    fn when_busy(self, busy: bool) -> Self {
        if busy { self.opacity(0.5).occlude() } else { self }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dav_password_identifier_covers_directory_account_and_origin() {
        let target = webdav("https://example.test/files", "demo").unwrap().1;
        assert_eq!(webdav("https://EXAMPLE.test:443/files/", "demo").unwrap().1, target);
        for (url,user) in [
            ("https://example.test/files","other"),
            ("https://example.test/other","demo"),
            ("https://other.test/files","demo"),
            ("https://example.test:444/files","demo"),
        ] {
            assert_ne!(webdav(url,user).unwrap().1, target);
        }
        for url in ["http://example.test", "http://localhost.example.test",
            "https://demo@example.test", "https://example.test/?token=example", "file:///tmp"] {
            assert!(webdav(url,"demo").is_err());
        }
        for url in ["http://127.0.0.1:8080/p", "http://[::1]:8080/", "https://example.test"] {
            assert!(webdav(url, "demo").is_ok());
        }
    }
}
