use super::*;
use sha2::{Digest, Sha256};
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};

static RESTORING: AtomicBool = AtomicBool::new(false);
static PUBLICATION: std::sync::Mutex<()> = std::sync::Mutex::new(());
pub fn restoring() -> bool {
    RESTORING.load(Ordering::Acquire)
}

struct Guard;
impl Drop for Guard {
    fn drop(&mut self) {
        RESTORING.store(false, Ordering::Release);
    }
}

/// Credential implementations must report inaccessible entries separately
/// from absent ones. They bind writes to the currently published settings.
pub trait Credentials {
    fn read(&self, name: &str) -> Result<Option<String>, String>;
    fn put(&self, name: &str, value: &str) -> Result<(), String>;
    fn remove(&self, name: &str) -> Result<(), String>;
}

struct Staging(PathBuf);
impl Staging {
    fn new(dir: &Path) -> Result<Self, String> {
        let path = dir.join(format!(".restore-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&path).map_err(io_error)?;
        Ok(Self(path))
    }
}
impl Drop for Staging {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Target {
    pub url: String,
    protocol: String,
    plugin: Option<String>,
    vertex: bool,
}

pub fn targets(files: &BTreeMap<String, Vec<u8>>) -> Result<BTreeMap<String, Target>, String> {
    let mut map = BTreeMap::new();
    let text = |name: &str| -> Result<&str, String> {
        let Some(bytes) = files.get(name) else {
            return Ok("");
        };
        std::str::from_utf8(bytes)
            .map(|s| s.trim_start_matches('\u{feff}'))
            .map_err(|_| "渠道文件不是文本".into())
    };
    for channel in config::parse_providers(text(config::PROVIDERS_FILE)?)? {
        map.insert(
            channel.id,
            Target {
                url: channel.base_url,
                protocol: format!("{:?}", channel.api),
                plugin: channel.plugin,
                vertex: channel.vertex,
            },
        );
    }
    for channel in config::parse_image_providers(text(config::IMAGE_PROVIDERS_FILE)?)? {
        map.insert(
            format!("image:{}", channel.id),
            Target {
                url: channel.base_url,
                protocol: format!("{:?}", channel.api),
                plugin: channel.plugin,
                vertex: channel.vertex,
            },
        );
    }
    for channel in config::parse_speech_providers(text(config::SPEECH_PROVIDERS_FILE)?)? {
        map.insert(
            format!("speech:{}", channel.id),
            Target {
                url: channel.base_url,
                protocol: format!("{:?}", channel.api),
                plugin: channel.plugin,
                vertex: false,
            },
        );
    }
    Ok(map)
}

fn old_bytes(dir: &Path, name: &str) -> Result<Option<Vec<u8>>, String> {
    let path = destination(dir, Path::new(name))?;
    match unlinked(&path)? {
        None => Ok(None),
        Some(_) => read_bounded(&path, MAX_TOTAL).map(Some),
    }
}

type Hash = [u8; 32];
fn fingerprint(bytes: Option<&[u8]>) -> Option<Hash> {
    bytes.map(|bytes| Sha256::digest(bytes).into())
}

pub struct RestorePlan {
    files: BTreeMap<String, Vec<u8>>,
    previous: BTreeMap<String, Option<Hash>>,
    keys: BTreeMap<String, String>,
    targets: BTreeMap<String, Target>,
    old_targets: BTreeMap<String, Target>,
    legacy: bool,
    conflicts: usize,
    media: usize,
}

impl Bundle {
    pub fn prepare(self, dir: &Path) -> Result<RestorePlan, String> {
        validate_names(self.files.keys())?;
        validate_keys(&self.keys)?;
        let mut files = BTreeMap::new();
        let mut remaining = MAX_TOTAL;
        let mut conflicts = 0;
        let mut media = 0;
        let legacy = self.is_legacy();
        let mut keys = self.keys;
        for (mut name, data) in self.files {
            if name == "history/index.json" {
                continue;
            }
            let mut bytes = STANDARD
                .decode(data)
                .map_err(|_| format!("{name} 内容损坏"))?;
            remaining = remaining
                .checked_sub(bytes.len())
                .ok_or("解包内容超过 128 MiB")?;
            if let Some(&(_, check)) = CONFIG_CHECKS.iter().find(|(file, _)| *file == name) {
                validate_config(&name, check, &bytes)?;
            }
            if name.starts_with("history/") {
                let mut item = parse_history(&name, &bytes)?;
                let target = destination(dir, Path::new(&name))?;
                for message in &mut item.messages {
                    message.receipt.get_or_insert_default().excluded = true;
                    media += message.shots.len() + usize::from(message.audio.is_some());
                }
                let exists = unlinked(&target)?.is_some();
                let deleted = unlinked(&target.with_extension("deleted"))?.is_some();
                if exists
                    && !deleted
                    && let Some(current) = crate::history::load(dir, &item.id)
                    && (current == item
                        || serde_json::from_slice::<crate::history::Conversation>(&bytes)
                            .is_ok_and(|original| original == current))
                {
                    continue;
                }
                if exists || deleted {
                    item.id = crate::history::unique_id();
                    name = format!("{HISTORY_DIR}/{}.json", item.id);
                    conflicts += 1;
                }
                bytes = serde_json::to_vec(&item).map_err(|_| "无法整理会话")?;
            }
            if files.insert(name, bytes).is_some() {
                return Err("重复文件".into());
            }
        }
        if legacy && files.contains_key(config::PROVIDERS_FILE) {
            migrate_legacy(dir, &mut files, &mut keys)?;
        }
        if let Some(data) = files.get(config::ASSISTANTS_FILE) {
            let content = std::str::from_utf8(data).map_err(|_| "助手配置无法读取")?;
            for assistant in config::parse_assistants(content.trim_start_matches('\u{feff}'))? {
                let prompt = assistant.prompt_path().replace('\\', "/");
                let path = safe(&prompt)
                    .filter(|_| prompt.starts_with("prompts/") && allowed_file(&prompt))
                    .ok_or("导入的助手只能引用 prompts 下的提示词")?;
                destination(dir, &path)?;
            }
        }
        let mut previous = BTreeMap::new();
        let mut old_channels = BTreeMap::new();
        for name in files.keys() {
            let old = old_bytes(dir, name)?;
            previous.insert(name.clone(), fingerprint(old.as_deref()));
            if matches!(
                name.as_str(),
                config::PROVIDERS_FILE
                    | config::IMAGE_PROVIDERS_FILE
                    | config::SPEECH_PROVIDERS_FILE
            ) && let Some(bytes) = old
            {
                old_channels.insert(name.clone(), bytes);
            }
        }
        let targets = targets(&files)?;
        if keys.keys().any(|name| !targets.contains_key(name)) {
            return Err("备份密钥没有对应的渠道配置，未写入".into());
        }
        let old_targets = super::targets(&old_channels)?;
        Ok(RestorePlan {
            files,
            previous,
            keys,
            targets,
            old_targets,
            legacy,
            conflicts,
            media,
        })
    }
}

// Expand pre-split configurations away from live settings. Existing custom
// split lists remain untouched when a legacy backup omits them.
fn migrate_legacy(
    dir: &Path,
    files: &mut BTreeMap<String, Vec<u8>>,
    keys: &mut BTreeMap<String, String>,
) -> Result<(), String> {
    let stage = Staging::new(dir)?;
    fs::write(
        stage.0.join(config::PROVIDERS_FILE),
        &files[config::PROVIDERS_FILE],
    )
    .map_err(io_error)?;
    let mut eligible = Vec::new();
    config::migrate_split_providers_with(&stage.0, &[], |ns, id| {
        eligible.push((ns, id.to_owned()));
        Ok(())
    })?;
    for (name, default, namespace) in [
        (
            config::IMAGE_PROVIDERS_FILE,
            config::DEFAULT_IMAGE_PROVIDERS,
            config::NS_IMAGE,
        ),
        (
            config::SPEECH_PROVIDERS_FILE,
            config::DEFAULT_SPEECH_PROVIDERS,
            config::NS_SPEECH,
        ),
    ] {
        if files.contains_key(name)
            || old_bytes(dir, name)?.is_some_and(|old| old != default.as_bytes())
        {
            continue;
        }
        files.insert(name.into(), fs::read(stage.0.join(name)).map_err(io_error)?);
        for (ns, id) in &eligible {
            if *ns == namespace
                && let Some(key) = keys.get(id).cloned()
            {
                keys.entry(format!("{namespace}:{id}")).or_insert(key);
            }
        }
    }
    Ok(())
}

fn create(path: &Path, data: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(io_error)?;
    }
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(io_error)?;
    file.write_all(data)
        .and_then(|_| file.sync_all())
        .map_err(io_error)
}

#[cfg(test)]
mod migration_tests {
    use super::*;

    #[test]
    fn legacy_vertex_account_is_not_copied_to_a_speech_channel() {
        let root = Staging::new(&std::env::temp_dir()).unwrap();
        let legacy = br#"[[provider]]
id = "mixed"
api = "gemini"
base_url = "https://example.test/v1"
vertex = true
image_models = ["picture"]
speech_api = "elevenlabs"
tts_models = ["reader"]
[[provider]]
id = "plain"
base_url = "https://ordinary.test/v1"
speech_api = "openai"
"#;
        let account = r#"{"type":"service_account","private_key":"fixture"}"#;
        let mut files = BTreeMap::from([(config::PROVIDERS_FILE.to_owned(), legacy.to_vec())]);
        let mut keys = BTreeMap::from([
            ("mixed".to_owned(), account.to_owned()),
            ("plain".to_owned(), "ordinary".to_owned()),
        ]);
        migrate_legacy(&root.0, &mut files, &mut keys).unwrap();
        assert_eq!(files[config::PROVIDERS_FILE].as_slice(), legacy.as_slice());
        assert_eq!(keys["mixed"], account);
        assert_eq!(keys["image:mixed"], account);
        assert!(!keys.contains_key("speech:mixed"));
        assert_eq!(keys["speech:plain"], "ordinary");
        let speech = config::parse_speech_providers(
            std::str::from_utf8(&files[config::SPEECH_PROVIDERS_FILE]).unwrap()
        ).unwrap();
        assert_eq!(speech[0].tts_models, ["reader"]);
        assert!(speech[0].keys_to_try(account, 0).is_empty());
    }
}

impl RestorePlan {
    pub fn summary(&self) -> String {
        let version = if self.legacy {
            "旧版 · 文件清单未经认证，请仅恢复可信来源"
        } else {
            "第 2 版 · 已核对整包认证"
        };
        let replacing = self.previous.values().filter(|v| v.is_some()).count();
        let count = |prefix: &str| {
            self.files
                .keys()
                .filter(|key| key.starts_with(prefix))
                .count()
        };
        let mut note = format!(
            "{version}\n共 {} 个文件，已有 {replacing} 个同名文件。提示 {}，技能 {}，图标 {}，历史 {}。{} 条历史冲突另存副本，{} 个图片或音频引用不含原始文件。\n渠道密钥 {} 项，WebDAV 登录凭据、插件和授权未导入。",
            self.files.len(),
            count("prompts/"),
            count("skills/"),
            count("icons/"),
            count("history/"),
            self.conflicts,
            self.media,
            self.keys.len()
        );
        if self.files.contains_key(crate::mcp::MCP_FILE) {
            note.push_str("\n包含 MCP 启动命令或服务配置。恢复前请核对来源。");
        }
        for (name, target) in &self.targets {
            let origin = url::Url::parse(&target.url)
                .map(|url| url.origin().ascii_serialization())
                .unwrap_or_else(|_| "无效地址".to_owned());
            let key = if self.keys.contains_key(name) {
                "（含密钥）"
            } else {
                ""
            };
            note.push_str(&format!("\n{name} → {origin}{key}"));
        }
        note
    }

    pub fn has_keys(&self) -> bool {
        !self.keys.is_empty()
    }

    fn check_directory(&self, dir: &Path, name: &str) -> Result<(), String> {
        let old = old_bytes(dir, name)?;
        if fingerprint(old.as_deref()) != self.previous[name] {
            return Err("预览后本机内容已变化，请重新导入".into());
        }
        if name.starts_with("history/")
            && unlinked(&dir.join(name).with_extension("deleted"))?.is_some()
        {
            return Err("预览后已删除会话，请重新导入".into());
        }
        Ok(())
    }

    pub fn commit(
        self,
        dir: &Path,
        stamp: u64,
        include_keys: bool,
        store: &impl Credentials,
    ) -> Result<String, String> {
        let _publication = PUBLICATION
            .lock()
            .map_err(|_| "另一项恢复未正常结束，请检查本机文件")?;
        let _edit = crate::edit::ProfileEdit::begin(dir)?;
        RESTORING.store(true, Ordering::Release);
        let _guard = Guard;
        let mut original = BTreeMap::new();
        for (name, new) in &self.targets {
            let old = store.read(name)?;
            if old.is_some() && self.old_targets.get(name) != Some(new) {
                return Err(format!(
                    "渠道 {name} 的凭据已绑定其他目标，请先在本机另行处理该渠道"
                ));
            }
            if include_keys && self.keys.contains_key(name) {
                if !new.vertex && crate::llm::is_service_account(&self.keys[name]) {
                    return Err(format!("渠道 {name} 不支持服务账号，未修改配置或凭据"));
                }
                original.insert(name.clone(), old);
            }
        }
        let stage = Staging::new(dir)?;
        let backup_root = destination(dir, Path::new("backups"))?;
        fs::create_dir_all(&backup_root).map_err(io_error)?;
        let mut kept = backup_root.join(stamp.to_string());
        if unlinked(&kept)?.is_some() {
            kept = backup_root.join(format!("{stamp}-{}", uuid::Uuid::new_v4()));
        }
        fs::create_dir(&kept).map_err(io_error)?;
        let mut changed = Vec::new();
        for (name, data) in &self.files {
            self.check_directory(dir, name)?;
            if self.previous[name] == fingerprint(Some(data)) {
                continue;
            }
            let path = Path::new(name);
            let staged = destination(&stage.0, path)?;
            create(&staged, data)?;
            if let Some(old) = old_bytes(dir, name)? {
                create(&destination(&kept, path)?, &old)?;
            }
            changed.push(name.as_str());
        }
        let mut published = Vec::new();
        let mut written = Vec::new();
        let has_history = changed.iter().any(|name| name.starts_with("history/"));
        // Serialize across native editor launches as well as the tray process.
        // Re-index under this same lock, including on rollback.
        let _history_lock = if has_history {
            destination(dir, Path::new("history/.writer.lock"))?;
            destination(dir, Path::new("history/index.json"))?;
            Some(crate::history::lock_directory(dir).map_err(io_error)?)
        } else {
            None
        };
        let mut apply = || -> Result<(), String> {
            for &name in &changed {
                self.check_directory(dir, name)?;
                let path = Path::new(name);
                let target = destination(dir, path)?;
                if let Some(folder) = target.parent() {
                    fs::create_dir_all(folder).map_err(io_error)?;
                }
                fs::rename(stage.0.join(path), target).map_err(io_error)?;
                published.push(name);
            }
            // Refuse a crossed edit between staging and credential binding.
            for file in [
                config::PROVIDERS_FILE,
                config::IMAGE_PROVIDERS_FILE,
                config::SPEECH_PROVIDERS_FILE,
            ] {
                if let Some(expected) = self.files.get(file)
                    && old_bytes(dir, file)?.as_deref() != Some(expected.as_slice())
                {
                    return Err("发布期间渠道配置已变化".into());
                }
            }
            for name in original.keys() {
                if store.read(name)? != original[name] {
                    return Err("发布期间密钥已变化，请重新核对".into());
                }
                store.put(name, &self.keys[name])?;
                written.push(name);
            }
            if has_history {
                crate::history::rebuild_locked(dir).map_err(io_error)?;
            }
            Ok(())
        };
        let result = apply();
        if let Err(reason) = result {
            let mut problems = Vec::new();
            // Check ownership before switching back to the old channel list.
            // After that switch, new accounts cannot be looked up safely.
            let mut replaced = BTreeSet::new();
            for &name in &written {
                if !store
                    .read(name)
                    .is_ok_and(|value| value.as_deref() == Some(self.keys[name].as_str()))
                {
                    replaced.insert(name);
                    problems.push(format!("{name} 凭据已变化或无法核对，未覆盖"));
                }
            }
            for name in published.iter().rev().copied() {
                let rollback = || -> Result<(), String> {
                    if old_bytes(dir, name)?.as_deref() != Some(self.files[name].as_slice()) {
                        return Err(format!("{name} 已被修改，未覆盖"));
                    }
                    let target = destination(dir, Path::new(name))?;
                    if self.previous[name].is_some() {
                        let previous =
                            read_bounded(&destination(&kept, Path::new(name))?, MAX_TOTAL)?;
                        if fingerprint(Some(&previous)) != self.previous[name] {
                            return Err("原文件副本已变化".into());
                        }
                        let temp = stage.0.join(name);
                        create(&temp, &previous)?;
                        fs::rename(temp, target).map_err(io_error)
                    } else {
                        fs::remove_file(target).map_err(io_error)
                    }
                };
                if let Err(error) = rollback() {
                    problems.push(error);
                }
            }
            for name in written.into_iter().rev() {
                if replaced.contains(name) {
                    continue;
                }
                // A concurrent credential replacement belongs to its writer.
                // Never bind the previous value to a changed destination.
                let (namespace, _) = provider_credential(name).expect("validated name");
                let file = match namespace {
                    config::NS_CHAT => config::PROVIDERS_FILE,
                    config::NS_IMAGE => config::IMAGE_PROVIDERS_FILE,
                    _ => config::SPEECH_PROVIDERS_FILE,
                };
                if self.check_directory(dir, file).is_err() {
                    problems.push(format!("{name} 的渠道已变化，未自动改动凭据"));
                    continue;
                }
                let rollback = match &original[name] {
                    Some(value) => store.put(name, value),
                    None => store.remove(name),
                };
                if let Err(error) = rollback {
                    problems.push(error);
                }
            }
            if has_history && let Err(error) = crate::history::rebuild_locked(dir) {
                problems.push(error.to_string());
            }
            if problems.is_empty() {
                return Err(format!("{reason}。已回滚本次恢复"));
            }
            return Err(format!(
                "{reason}。回滚未完成，原文件保存在 backups/{}。{}",
                kept.file_name().unwrap_or_default().to_string_lossy(),
                problems.join("；")
            ));
        }
        Ok(format!(
            "已恢复 {} 个变化文件和 {} 项凭据。本机已有内容保存在 backups/{}。",
            published.len(),
            original.len(),
            kept.file_name().unwrap_or_default().to_string_lossy()
        ))
    }
}
