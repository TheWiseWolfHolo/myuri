//! Running MCP servers and calling their tools. A server is started the
//! first time an assistant that lists it is used and then kept for the life
//! of the program. Everything here blocks: call it off the UI thread.

use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::windows::io::{AsHandle, AsRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Threading::TerminateProcess;

use myuri_core::config::Assistant;
use myuri_core::llm::Tool;
use myuri_core::mcp::{self, SKILL_TOOL, Server, Skill};

use crate::applog::info;
use crate::net;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// Starting can include a download (`uvx`, `npx`).
const START: Duration = Duration::from_secs(90);
const LIST: Duration = Duration::from_secs(30);
const CALL: Duration = Duration::from_secs(180);

enum Link {
    Program {
        child: Child,
        stdin: ChildStdin,
        lines: Receiver<String>,
    },
    Http {
        session: Option<String>,
    },
}

struct Session {
    server: Server,
    link: Link,
    process: Arc<ProcessControl>,
    next: u64,
    /// The tools as the model sees them, with the names the server uses.
    tools: Vec<(Tool, String)>,
}

/// The handle keeps Windows from reusing the ID while taskkill walks the tree.
struct Program {
    pid: u32,
    handle: OwnedHandle,
}

impl Program {
    fn terminate(self) {
        kill_tree(self.pid);
        // Ensure the owned child also exits if taskkill could not run.
        unsafe {
            let _ = TerminateProcess(HANDLE(self.handle.as_raw_handle()), 1);
        }
    }
}

fn kill_tree(pid: u32) {
    let _ = Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .creation_flags(CREATE_NO_WINDOW)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[derive(Default)]
struct ProcessState {
    stopped: bool,
    program: Option<Program>,
}

/// Access to the child independent of the lock held during a tool call.
#[derive(Default)]
struct ProcessControl(Mutex<ProcessState>);

impl ProcessControl {
    fn check(&self) -> Result<(), String> {
        if self.0.lock().unwrap().stopped {
            return Err("服务已停止".into());
        }
        Ok(())
    }

    fn attach(&self, child: &Child) -> Result<(), String> {
        let handle = child
            .as_handle()
            .try_clone_to_owned()
            .map_err(|error| error.to_string())?;
        let mut state = self.0.lock().unwrap();
        if state.stopped {
            return Err("服务已停止".into());
        }
        state.program = Some(Program {
            pid: child.id(),
            handle,
        });
        Ok(())
    }

    fn stop(&self) -> Option<Program> {
        let mut state = self.0.lock().unwrap();
        state.stopped = true;
        state.program.take()
    }
}

struct CachedSession {
    server: Server,
    process: Arc<ProcessControl>,
    session: Mutex<Option<Session>>,
}

static SESSIONS: LazyLock<Mutex<HashMap<String, Arc<CachedSession>>>> = LazyLock::new(Default::default);
static PROBES: LazyLock<Mutex<HashMap<String, Vec<Weak<CachedSession>>>>> = LazyLock::new(Default::default);

impl Drop for Session {
    fn drop(&mut self) {
        if let Link::Program { child, .. } = &mut self.link {
            let program = self.process.0.lock().unwrap().program.take();
            if let Some(program) = program {
                program.terminate();
            }
            let _ = child.wait();
        }
    }
}

fn read_stdio(mut source: impl BufRead, tx: Sender<String>) {
    let mut bytes = Vec::new();
    while let Ok(read) = std::io::Read::by_ref(&mut source)
        .take(4 * 1024 * 1024 + 1)
        .read_until(b'\n', &mut bytes)
    {
        if bytes.len() > 4 * 1024 * 1024 {
            break;
        }
        if read == 0 {
            break;
        }
        let line = String::from_utf8_lossy(&bytes);
        if tx.send(line.trim_end_matches(['\r', '\n']).to_string()).is_err() {
            break;
        }
        bytes.clear();
    }
}

impl Session {
    fn start(server: &Server, process: Arc<ProcessControl>) -> Result<Self, String> {
        let link = if server.url.is_empty() {
            let mut command = std::path::PathBuf::from(&server.command);
            // Windows npm shims are command files. Keep individual arguments separate.
            if matches!(
                server.command.to_ascii_lowercase().as_str(),
                "npx" | "npm" | "pnpm" | "yarn" | "bunx"
            ) {
                let search = std::env::var_os("PATH").unwrap_or_default();
                if let Some(shim) = std::env::split_paths(&search)
                    .filter(|dir| dir.is_absolute())
                    .map(|dir| dir.join(&command).with_extension("cmd"))
                    .find(|candidate| candidate.is_file())
                {
                    command = shim;
                }
            }
            let mut child = Command::new(command)
                .args(&server.args)
                .envs(&server.env)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
                .map_err(|error| format!("启动不了 {}：{error}", server.command))?;
            if let Err(reason) = process.attach(&child) {
                kill_tree(child.id());
                let _ = child.kill();
                let _ = child.wait();
                return Err(reason);
            }
            let stdin = child.stdin.take().ok_or("拿不到服务的输入")?;
            let stdout = child.stdout.take().ok_or("拿不到服务的输出")?;
            let (tx, lines) = channel();
            std::thread::spawn(move || read_stdio(BufReader::new(stdout), tx));
            Link::Program { child, stdin, lines }
        } else {
            Link::Http { session: None }
        };
        let mut session = Self {
            server: server.clone(),
            link,
            process,
            next: 1,
            tools: Vec::new(),
        };
        session.ask(|id| mcp::initialize(id, env!("CARGO_PKG_VERSION")), START)?;
        session.tell(mcp::initialized());
        let mut cursor: Option<String> = None;
        let mut visited = std::collections::HashSet::new();
        loop {
            if visited.len() >= 64 || !visited.insert(cursor.clone()) {
                return Err("工具列表过长或分页循环".into());
            }
            let page = session.ask(|id| mcp::list_tools(id, cursor.as_deref()), LIST)?;
            session.tools.extend(mcp::tools_of(&server.name, &page));
            cursor = page["nextCursor"]
                .as_str()
                .filter(|next| !next.is_empty())
                .map(str::to_string);
            if cursor.is_none() {
                break;
            }
        }
        Ok(session)
    }

    fn headers(&self) -> Vec<(String, String)> {
        let mut headers = vec![
            ("content-type".to_string(), "application/json".to_string()),
            ("accept".to_string(), "application/json, text/event-stream".to_string()),
        ];
        headers.extend(
            self.server
                .headers
                .iter()
                .map(|(name, value)| (name.clone(), value.clone())),
        );
        if let Link::Http { session: Some(session) } = &self.link {
            headers.push(("mcp-session-id".into(), session.clone()));
        }
        headers
    }

    /// Send a message that expects no answer.
    fn tell(&mut self, message: Value) {
        let headers = self.headers();
        match &mut self.link {
            Link::Program { stdin, .. } => {
                let _ = writeln!(stdin, "{message}").and_then(|()| stdin.flush());
            }
            Link::Http { .. } => {
                let _ =
                    net::Abort::new()
                        .limited(LIST)
                        .post(&self.server.url, &headers, message.to_string().as_bytes());
            }
        }
    }

    /// Send a request and wait for its result.
    fn ask(&mut self, build: impl Fn(u64) -> Value, wait: Duration) -> Result<Value, String> {
        self.ask_cancellable(build, wait, &net::Abort::new())
    }

    fn ask_cancellable(
        &mut self,
        build: impl FnOnce(u64) -> Value,
        wait: Duration,
        abort: &net::Abort,
    ) -> Result<Value, String> {
        let abort = abort.limited(wait);
        if abort.is_stopped() {
            return Err("工具在发出前已取消".into());
        }
        let id = self.next;
        self.next += 1;
        let message = build(id).to_string();
        let headers = self.headers();
        match &mut self.link {
            Link::Http { session } => {
                let (status, body, issued) = net::post_for_abort(
                    &self.server.url,
                    &headers,
                    message.as_bytes(),
                    "Mcp-Session-Id",
                    Some(&abort),
                )?;
                if issued.is_some() {
                    *session = issued;
                }
                let body = String::from_utf8_lossy(&body);
                match mcp::reply(&body, id) {
                    Some(result) => result,
                    None if !(200..300).contains(&status) => Err(format!("服务返回 HTTP {status}")),
                    None => Err("服务没有回答".into()),
                }
            }
            Link::Program { stdin, lines, .. } => {
                writeln!(stdin, "{message}")
                    .and_then(|()| stdin.flush())
                    .map_err(|_| "服务已经退出".to_string())?;
                let deadline = Instant::now() + wait;
                loop {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() || abort.is_stopped() {
                        let cancel = json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":id,"reason":"Cancelled"}});
                        let _ = writeln!(stdin, "{cancel}").and_then(|()| stdin.flush());
                        return Err("已停止等待，工具的远端执行状态未知".into());
                    }
                    let line = match lines.recv_timeout(left.min(Duration::from_millis(50))) {
                        Ok(line) => line,
                        Err(RecvTimeoutError::Timeout) => continue,
                        Err(RecvTimeoutError::Disconnected) => return Err("服务已经退出".into()),
                    };
                    if let Some(result) = mcp::reply(&line, id) {
                        return result;
                    }
                    // The server may ask things of its own; decline politely.
                    let Ok(asked) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    if asked["method"].is_string() && !asked["id"].is_null() {
                        let answer = match asked["method"].as_str() {
                            Some("ping") => json!({ "jsonrpc": "2.0", "id": asked["id"], "result": {} }),
                            _ => json!({
                                "jsonrpc": "2.0",
                                "id": asked["id"],
                                "error": { "code": -32601, "message": "Method not found" },
                            }),
                        };
                        let _ = writeln!(stdin, "{answer}").and_then(|()| stdin.flush());
                    }
                }
            }
        }
    }
}

impl CachedSession {
    fn new(server: &Server) -> Self {
        Self {
            server: server.clone(),
            process: Arc::default(),
            session: Mutex::new(None),
        }
    }

    fn run<T>(&self, use_session: impl FnOnce(&mut Session) -> Result<T, String>) -> Result<T, String> {
        self.run_until(None, use_session)
    }

    fn run_until<T>(
        &self,
        abort: Option<&net::Abort>,
        use_session: impl FnOnce(&mut Session) -> Result<T, String>,
    ) -> Result<T, String> {
        let mut active = if let Some(abort) = abort {
            loop {
                if abort.is_stopped() {
                    return Err("操作已取消，未调用工具".into());
                }
                match self.session.try_lock() {
                    Ok(guard) => break guard,
                    Err(std::sync::TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(25)),
                    Err(std::sync::TryLockError::Poisoned(_)) => return Err("工具会话已中断，请重新连接".into()),
                }
            }
        } else {
            self.session.lock().map_err(|_| "工具会话已中断")?
        };
        self.process.check()?;
        // Stdio children can open arbitrary connections and cannot be confined
        // to loopback by WinHTTP. Do not start or reuse them in this mode.
        if self.server.url.is_empty() && crate::privacy::local_only() {
            return Err("仅允许本机连接时暂停启动和使用外部 MCP 程序".into());
        }
        if !self.server.url.is_empty() { crate::privacy::check(&self.server.url)?; }
        if active.is_none() {
            let started = Instant::now();
            let server = &self.server;
            let session = Session::start(server, self.process.clone()).inspect_err(|_| info!("mcp: startup failed"))?;
            self.process.check()?;
            info!(
                "mcp: {} started in {} ms, {} tools",
                server.name,
                started.elapsed().as_millis(),
                session.tools.len()
            );
            *active = Some(session);
        }
        let result = use_session(active.as_mut().expect("started MCP session"));
        if result.as_ref().is_err_and(|reason| reason.contains("退出")) {
            // A dead child is started again on the next call.
            *active = None;
        }
        result
    }

    fn stop(&self) {
        if let Some(program) = self.process.stop() {
            program.terminate();
        }
    }
}

/// Reserve the slot before starting the child so stop can reach a server
/// that is still initializing. Closed settings also invalidate open chats.
fn session(server: &Server, dir: &Path) -> Result<Arc<CachedSession>, String> {
    let mut sessions = SESSIONS.lock().unwrap();
    let configured = mcp::load_servers(dir)?;
    let Some(current) = configured
        .into_iter()
        .find(|current| current.enabled && current.name == server.name)
    else {
        return Err("MCP 服务已删除或停用".into());
    };
    if current != *server {
        return Err("服务配置已变化，原授权已失效".into());
    }
    if let Some(known) = sessions.get(&current.name).filter(|known| known.server == current) {
        return Ok(known.clone());
    }
    let slot = Arc::new(CachedSession::new(&current));
    let previous = sessions.insert(current.name.clone(), slot.clone());
    drop(sessions);
    if let Some(previous) = previous {
        previous.stop();
    }
    Ok(slot)
}

/// Shut down this service without waiting on its current call on the UI thread.
pub fn stop_server(name: &str) {
    let live = SESSIONS.lock().unwrap().remove(name);
    let probes = PROBES.lock().unwrap().remove(name).unwrap_or_default();
    let stopped: Vec<_> = live
        .into_iter()
        .chain(probes.iter().filter_map(Weak::upgrade))
        .map(|slot| {
            let program = slot.process.stop();
            (slot, program)
        })
        .collect();
    if !stopped.is_empty() {
        std::thread::spawn(move || {
            for (slot, program) in stopped {
                if let Some(program) = program {
                    program.terminate();
                }
                drop(slot);
            }
        });
    }
}

/// Stop every server. They are also gone when the program exits.
pub fn stop_all() {
    let live = std::mem::take(&mut *SESSIONS.lock().unwrap());
    let probes = std::mem::take(&mut *PROBES.lock().unwrap());
    for slot in live
        .into_values()
        .chain(probes.into_values().flatten().filter_map(|slot| slot.upgrade()))
    {
        slot.stop();
    }
}

/// Start a server just to see what it offers: the names of its tools.
pub fn probe(server: &Server) -> Result<Vec<String>, String> {
    CachedSession::new(server).run(|session| Ok(session.tools.iter().map(|(_, name)| name.clone()).collect()))
}

/// Track the test by the saved service name even if the draft was renamed.
/// The test owns its session and drops it after listing tools.
pub fn prepare_probe(
    saved_name: &str,
    server: &Server,
) -> impl FnOnce() -> Result<Vec<String>, String> + Send + 'static + use<> {
    let slot = Arc::new(CachedSession::new(server));
    let saved_name = saved_name.to_string();
    let weak = Arc::downgrade(&slot);
    PROBES
        .lock()
        .unwrap()
        .entry(saved_name.clone())
        .or_default()
        .push(weak.clone());
    move || {
        let result = slot.run(|session| Ok(session.tools.iter().map(|(_, name)| name.clone()).collect()));
        drop(slot);
        let mut probes = PROBES.lock().unwrap();
        if let std::collections::hash_map::Entry::Occupied(mut named) = probes.entry(saved_name) {
            named
                .get_mut()
                .retain(|entry| !entry.ptr_eq(&weak) && entry.strong_count() > 0);
            if named.get().is_empty() {
                named.remove();
            }
        }
        result
    }
}

fn identity(server: &Server) -> String {
    format!("{:x}", Sha256::digest(format!("{server:?}").as_bytes()))
}

pub fn trusted(dir: &Path, server: &Server) -> bool {
    std::fs::read_to_string(dir.join("trust").join(identity(server))).is_ok_and(|v| v == "approved")
}

pub fn trust(dir: &Path, server: &Server, enable: bool) -> Result<(), String> {
    let folder = dir.join("trust");
    std::fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
    let file = folder.join(identity(server));
    if enable {
        std::fs::write(file, b"approved").map_err(|e| e.to_string())
    } else {
        std::fs::remove_file(file).map_err(|e| e.to_string())?;
        stop_server(&server.name);
        Ok(())
    }
}

/// Everything an assistant may call, and how to carry the calls out.
#[derive(Default)]
pub struct Kit {
    pub tools: Vec<Tool>,
    /// Added to the system prompt: the list of skills.
    pub prompt: String,
    /// Servers that could not be used, to tell the user.
    pub problems: Vec<String>,
    skills: Vec<Skill>,
    owner: Option<Assistant>,
    direct: bool,
    dir: PathBuf,
    /// Model-facing tool name to its server and the server's own name for it.
    routes: HashMap<String, (Server, String)>,
}

impl Kit {
    /// Gather the tools of the servers and the skills `assistant` lists.
    pub fn gather(dir: &Path, assistant: &Assistant) -> Self {
        Self::collect(dir,assistant,false)
    }

    fn collect(dir: &Path, assistant: &Assistant, direct: bool) -> Self {
        let mut kit = Self {
            direct,
            dir: dir.to_path_buf(),
            owner: Some(assistant.clone()),
            ..Self::default()
        };
        if let Err(reason) = kit.check_current() {
            kit.problems.push(reason);
            return kit;
        }
        if !assistant.tools.is_empty() {
            let every = assistant.tools.iter().any(|name| name == "*");
            match mcp::load_servers(dir) {
                Err(problem) => kit.problems.push(problem),
                Ok(servers) => {
                    for name in assistant.tools.iter().filter(|name| *name != "*") {
                        if !servers.iter().any(|server| &server.name == name) {
                            kit.problems.push(format!("没有叫 {name} 的 MCP 服务"));
                        }
                    }
                    let wanted = servers
                        .iter()
                        .filter(|server| server.enabled && (every || assistant.tools.contains(&server.name)));
                    let mut ambiguous = std::collections::HashSet::new();
                    for server in wanted {
                        if !trusted(dir, server) {
                            kit.problems.push(format!("请先在设置的工具页允许接入 {}", server.name));
                            continue;
                        }
                        let tools = session(server, dir).and_then(|slot| slot.run(|session| Ok(session.tools.clone())));
                        match tools {
                            Err(reason) => kit.problems.push(format!("{}：{reason}", server.name)),
                            Ok(tools) => {
                                for (tool, original) in tools {
                                    if ambiguous.contains(&tool.name) {
                                        continue;
                                    }
                                    if kit.routes.remove(&tool.name).is_some() {
                                        kit.tools.retain(|known| known.name != tool.name);
                                        kit.problems.push(format!("工具名称冲突，已禁用 {}", tool.name));
                                        ambiguous.insert(tool.name);
                                        continue;
                                    }
                                    kit.routes.insert(tool.name.clone(), (server.clone(), original));
                                    kit.tools.push(tool);
                                }
                            }
                        }
                    }
                }
            }
        }
        if !assistant.skills.is_empty() {
            kit.skills = mcp::chosen_skills(&mcp::load_skills(dir), &assistant.skills);
            if kit.skills.windows(2).any(|w| w[0].name == w[1].name) {
                kit.problems.push("所选技能存在重名，请先消除歧义".into());
                kit.skills.clear();
            }
            for name in assistant.skills.iter().filter(|n| n.as_str() != "*") {
                if !kit.skills.iter().any(|s| &s.name == name) {
                    kit.problems.push(format!("技能 {name} 不存在、过大或无法安全读取"));
                }
            }
        }
        if !kit.skills.is_empty() {
            kit.prompt = mcp::skills_prompt(&kit.skills);
            kit.tools.push(mcp::skill_tool(&kit.skills));
        }
        kit
    }

    pub fn for_cli(dir: &Path, assistant: &Assistant) -> Self {
        Self::collect(dir,assistant,true)
    }

    pub fn check_current(&self) -> Result<(), String> {
        let Some(owner) = &self.owner else { return Ok(()) };
        if myuri_core::backup::restoring() {
            return Err("正在恢复配置，工具已暂停".into());
        }
        if let Some(reason) = self.problems.first() {
            return Err(reason.clone());
        }
        if !self.direct {
            owner.check_grant(&self.dir)?;
        }
        if !self.routes.is_empty() {
            let available = mcp::load_servers(&self.dir)?;
            if self
                .routes
                .values()
                .any(|(server, _)| !trusted(&self.dir, server) || !available.contains(server))
            {
                return Err("服务版本或授权已变化，已暂停工具调用".into());
            }
        }
        if !self.skills.is_empty() && self.skills != mcp::chosen_skills(&mcp::load_skills(&self.dir), &owner.skills) {
            return Err("技能已更新，需重新打开助手".into());
        }
        Ok(())
    }

    /// The user is asked before this tool runs.
    pub fn asks_first(&self, tool: &str) -> bool {
        self.routes.get(tool).is_some_and(|(server, _)| server.confirm)
    }

    /// How a tool is shown: its server and its own name.
    pub fn label(&self, tool: &str) -> String {
        match self.routes.get(tool) {
            Some((server, original)) => format!("{} · {original}", server.name),
            None if tool == SKILL_TOOL => "技能".into(),
            None => tool.to_string(),
        }
    }

    /// Carry out a call and return what it says.
    pub fn authorization_key(&self, tool: &str) -> Option<String> {
        let (server, original) = self.routes.get(tool)?;
        let schema = &self.tools.iter().find(|t| t.name == tool)?.schema;
        Some(format!(
            "{}:{original}:{:x}",
            identity(server),
            Sha256::digest(schema.to_string().as_bytes())
        ))
    }

    pub fn validate_call(&self, tool: &str, arguments: &str) -> Result<(), String> {
        let schema = &self
            .tools
            .iter()
            .find(|t| t.name == tool)
            .ok_or("工具不存在或未授权")?
            .schema;
        mcp::checked_arguments(schema, arguments).map(|_| ())
    }

    pub fn call(&self, tool: &str, arguments: &str) -> Result<String, String> {
        self.call_cancellable(tool, arguments, &net::Abort::new())
    }

    pub fn call_cancellable(&self, tool: &str, arguments: &str, abort: &net::Abort) -> Result<String, String> {
        let definition = self.tools.iter().find(|t| t.name == tool).ok_or("工具不存在或未授权")?;
        self.check_current()?;
        let checked = mcp::checked_arguments(&definition.schema, arguments)?;
        if abort.is_stopped() {
            return Err("工具未运行".into());
        }
        if tool == SKILL_TOOL {
            return mcp::read_skill(&self.skills, arguments);
        }
        let (server, original) = self.routes.get(tool).ok_or("工具未授权")?;
        if !trusted(&self.dir, server) {
            return Err("服务授权已撤销".into());
        }
        let slot = session(server, &self.dir)?;
        let limit = abort.limited(CALL);
        let result = slot.run_until(Some(&limit), |session| {
            self.check_current()?;
            if limit.is_stopped()
                || !trusted(&self.dir, server)
                || !mcp::load_servers(&self.dir)?.contains(server)
                || !session
                    .tools
                    .iter()
                    .any(|(t, name)| t == definition && name == original)
            {
                return Err("授权、服务或工具已变更，未执行".into());
            }
            session.ask_cancellable(|id| mcp::call_tool(id, original, checked), CALL, &limit)
        })?;
        mcp::result_text(&result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assistant_revocation_precedes_discovery_and_duplicate_skills_are_ambiguous() {
        use myuri_core::config;
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&dir).unwrap();
        let file = dir.join(config::ASSISTANTS_FILE);
        let permissions = "[[assistant]]\nname='demo'\nskills=['common']\n";
        let assistant = config::parse_assistants(permissions).unwrap().remove(0);
        std::fs::write(&file,permissions).unwrap();
        for name in ["first","second"] {
            let path = dir.join("skills").join(name);
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(path.join("SKILL.md"),"---\nname: common\n---\nfixture").unwrap();
        }
        let kit = Kit::gather(&dir,&assistant);
        assert!(kit.problems.iter().any(|s|s.contains("重名")));
        assert!(kit.tools.is_empty());
        std::fs::write(&file,format!("{permissions}enabled=false\n")).unwrap();
        let kit = Kit::gather(&dir,&assistant);
        assert!(kit.problems[0].contains("停用"));
        assert!(kit.skills.is_empty() && kit.tools.is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn stdio_reader_keeps_later_lines_after_non_utf8_output() {
        let (tx, rx) = channel();
        let output = b"banner \xd6\xd0\xce\xc4\r\n{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n";
        read_stdio(&output[..], tx);
        assert!(rx.recv().unwrap().contains('\u{fffd}'));
        let reply = rx.recv().unwrap();
        assert!(mcp::reply(&reply, 1).unwrap().is_ok());
        assert!(rx.recv().is_err());
    }
}
