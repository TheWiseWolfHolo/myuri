//! Encrypted configuration archives. Version two authenticates the entire
//! manifest. A version-one envelope may be previewed and explicitly restored.
mod restore;
pub use restore::{Credentials, RestorePlan, Target, restoring, targets};

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use chacha20poly1305::aead::{Aead, AeadCore, KeyInit, OsRng, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use serde::{Deserialize, Serialize};

use crate::config;
use crate::history::HISTORY_DIR;

/// The name the backup has on a WebDAV server.
pub const REMOTE_NAME: &str = "myuri-backup.json";
const VERSION: u32 = 2;
const ROUNDS: u32 = 210_000;

/// Folders that are part of a backup, besides the configuration files.
const FOLDERS: &[&str] = &[config::PROMPTS_DIR, "icons", crate::mcp::SKILLS_DIR];
/// Downloaded copies that come back by themselves.
const CACHES: &[&str] = &["icons/lobehub", "icons/web"];
pub const WEBDAV_KEY: &str = "@webdav";

type Check = fn(&str) -> Result<(), String>;
const CONFIG_CHECKS: &[(&str, Check)] = &[
    (config::SETTINGS_FILE, |text| config::parse_settings(text).map(|_| ())),
    (config::ASSISTANTS_FILE, |text| config::parse_assistants(text).map(|_| ())),
    (config::PROVIDERS_FILE, |text| config::parse_providers(text).map(|_| ())),
    (config::IMAGE_PROVIDERS_FILE, |text| config::parse_image_providers(text).map(|_| ())),
    (config::SPEECH_PROVIDERS_FILE, |text| config::parse_speech_providers(text).map(|_| ())),
    (crate::mcp::MCP_FILE, |text| crate::mcp::parse_servers(text).map(|_| ())),
];

fn validate_config(name: &str, check: Check, bytes: &[u8]) -> Result<(), String> {
    let text = std::str::from_utf8(bytes).map_err(|_| format!("{name} 不是文本"))?;
    check(text.trim_start_matches('\u{feff}')).map_err(|_| format!("{name} 格式无效，请核对源文件"))
}

/// Resolve a provider credential key. WebDAV has a separate, reserved entry.
pub fn provider_credential(key: &str) -> Option<(&'static str, &str)> {
    let (namespace, id) = match key.split_once(':') {
        Some(("image", id)) => (config::NS_IMAGE, id),
        Some(("speech", id)) => (config::NS_SPEECH, id),
        Some(_) => return None,
        None => (config::NS_CHAT, key),
    };
    config::valid_provider_id(id).then_some((namespace, id))
}

fn validate_keys(keys: &BTreeMap<String, String>) -> Result<(), String> {
    let mut names = BTreeSet::new();
    if keys.iter().any(|(key, value)| provider_credential(key).is_none()
        || !names.insert(key.to_uppercase()) || value.is_empty()) {
        return Err("备份里有无效的密钥条目".into());
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Sealed {
    salt: String,
    nonce: String,
    data: String,
}

// JSON ordinarily takes the last occurrence of a map key. Never allow two
// names to resolve to one credential target or one Windows file.
fn unique_map<'de, D>(de: D) -> Result<BTreeMap<String, String>, D::Error>
where D: serde::Deserializer<'de> {
    use serde::de::{Error, MapAccess, Visitor};
    struct Strict;
    impl<'de> Visitor<'de> for Strict {
        type Value = BTreeMap<String, String>;
        fn expecting(&self, out: &mut std::fmt::Formatter) -> std::fmt::Result {
            out.write_str("a map with unique names")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut folded = BTreeSet::new();
            let mut result = BTreeMap::new();
            while let Some((name, data)) = map.next_entry::<String, String>()? {
                if result.len() >= MAX_FILES || !folded.insert(name.to_uppercase()) {
                    return Err(A::Error::custom("重复名称或项目过多"));
                }
                result.insert(name, data);
            }
            Ok(result)
        }
    }
    de.deserialize_map(Strict)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Legacy {
    version: u32,
    created: u64,
    #[serde(deserialize_with = "unique_map")]
    files: BTreeMap<String, String>,
    #[serde(default)]
    keys: Option<Sealed>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    version: u32,
    sealed: Sealed,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Bundle {
    version: u32,
    pub created: u64,
    #[serde(deserialize_with = "unique_map")]
    files: BTreeMap<String, String>,
    #[serde(deserialize_with = "unique_map")]
    keys: BTreeMap<String, String>,
}

const AAD: &[u8] = b"Myuri backup/v2/PBKDF2-SHA256/ChaCha20Poly1305";
pub const MAX_ARCHIVE: usize = 128 * 1024 * 1024;
const MAX_FILES: usize = 20_000;
const MAX_TOTAL: usize = 128 * 1024 * 1024;

fn cipher(password: &str, salt: &[u8]) -> ChaCha20Poly1305 {
    let mut key = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<sha2::Sha256>(password.as_bytes(), salt, ROUNDS, &mut key);
    let cipher = ChaCha20Poly1305::new(Key::from_slice(&key));
    key.fill(0);
    cipher
}

fn seal(bytes: &[u8], password: &str, aad: &[u8]) -> Result<Sealed, String> {
    use chacha20poly1305::aead::rand_core::RngCore;
    if password.is_empty() { return Err("请填写备份密码".into()); }
    let mut salt = [0u8; 16];
    OsRng.try_fill_bytes(&mut salt).map_err(|_| "无法生成备份盐值")?;
    let nonce = ChaCha20Poly1305::generate_nonce(&mut OsRng);
    let data = cipher(password, &salt)
        .encrypt(&nonce, Payload { msg: bytes, aad }).map_err(|_| "备份加密失败")?;
    Ok(Sealed { salt: STANDARD.encode(salt), nonce: STANDARD.encode(nonce), data: STANDARD.encode(data) })
}

fn decrypt(sealed: Sealed, password: &str, aad: &[u8]) -> Result<Vec<u8>, String> {
    if password.is_empty() { return Err("请填写这份备份的密码".into()); }
    let decode = |text: String| STANDARD.decode(text).map_err(|_| "备份加密数据损坏");
    let (salt, nonce, data) = (decode(sealed.salt)?, decode(sealed.nonce)?, decode(sealed.data)?);
    if salt.len() != 16 || nonce.len() != 12 || data.len() < 16 {
        return Err("备份加密数据损坏".into());
    }
    cipher(password, &salt).decrypt(Nonce::from_slice(&nonce), Payload { msg: &data, aad })
        .map_err(|_| "密码错误或备份已被改动".into())
}

/// The outer version selects the algorithm. The inner version, manifest,
/// creation time, file bytes and optional keys are authenticated together.
pub fn pack(
    files: &BTreeMap<String, Vec<u8>>,
    keys: Option<(&BTreeMap<String, String>, &str)>,
    created: u64,
) -> Result<Vec<u8>, String> {
    let (keys, password) = keys.ok_or("导出前请填写整包密码")?;
    validate_keys(keys)?;
    validate_names(files.keys())?;
    if files.values().map(Vec::len).sum::<usize>() > MAX_TOTAL {
        return Err("备份超过 128 MiB，请缩小范围".into());
    }
    let bundle = Bundle {
        version: VERSION,
        created,
        files: files.iter().map(|(name, bytes)| (name.clone(), STANDARD.encode(bytes))).collect(),
        keys: keys.clone(),
    };
    let bytes = serde_json::to_vec(&bundle).map_err(|_| "备份序列化失败")?;
    let envelope = Envelope { version: VERSION, sealed: seal(&bytes, password, AAD)? };
    let archive = serde_json::to_vec(&envelope).map_err(|_| "备份封装失败")?;
    if archive.len() > MAX_ARCHIVE { return Err("备份体积超出限制".into()); }
    Ok(archive)
}

impl Bundle {
    pub fn unlock(bytes: &[u8], password: &str) -> Result<Self, String> {
        if bytes.len() > MAX_ARCHIVE { return Err("加密备份超过 128 MiB".into()); }
        let bundle = if let Ok(Envelope { version, sealed }) = serde_json::from_slice(bytes) {
            if version != VERSION { return Err("不支持这份备份的版本".into()); }
            let plain = decrypt(sealed, password, AAD)?;
            let bundle: Self = serde_json::from_slice(&plain).map_err(|_| "备份清单损坏或名称重复")?;
            if bundle.version != version { return Err("备份版本校验失败".into()); }
            bundle
        } else {
            let legacy: Legacy = serde_json::from_slice(bytes).map_err(|_| "这不是有效的 Myuri 备份")?;
            if legacy.version != 1 { return Err("不支持这份备份的版本".into()); }
            #[derive(Deserialize)]
            struct Keys(#[serde(deserialize_with = "unique_map")] BTreeMap<String, String>);
            let keys = match legacy.keys {
                Some(sealed) => {
                    let plain = decrypt(sealed, password, b"")?;
                    serde_json::from_slice::<Keys>(&plain).map_err(|_| "旧版密钥无法读取")?.0
                }
                None => BTreeMap::new(),
            };
            Self { version: 1, created: legacy.created, files: legacy.files, keys }
        };
        validate_keys(&bundle.keys)?;
        validate_names(bundle.files.keys())?;
        Ok(bundle)
    }

    pub fn is_legacy(&self) -> bool { self.version == 1 }
    pub fn file_count(&self) -> usize { self.files.len() }
    pub fn key_count(&self) -> usize { self.keys.len() }
}

fn safe(name: &str) -> Option<PathBuf> {
    let components = name.split('/');
    if name.is_empty() || name.len() > 2048 || components.clone().count() > 12 {
        return None;
    }
    for part in components {
        let stem = part.split('.').next()?.trim_end().to_uppercase();
        if part.is_empty() || part.starts_with('.') || part.ends_with(['.', ' '])
            || part.contains(['\\', ':', '*', '?', '"', '<', '>', '|', '~'])
            || part.chars().any(char::is_control)
            || part.encode_utf16().count() > 255
            || matches!(stem.as_str(), "CON"|"PRN"|"AUX"|"NUL"|"CONIN$"|"CONOUT$")
            || ["COM","LPT"].iter().any(|p| stem.strip_prefix(p).is_some_and(|n|
                n.chars().count() == 1 && "0123456789¹²³".contains(n)))
        {
            return None;
        }
    }
    Some(PathBuf::from(name))
}

fn allowed_file(name: &str) -> bool {
    if CONFIG_CHECKS.iter().any(|(file, _)| *file == name) { return true; }
    let Some((folder, rest)) = name.split_once('/') else { return false };
    let ext = rest.rsplit_once('.').map(|(_,ext)| ext.to_ascii_lowercase()).unwrap_or_default();
    match folder {
        config::PROMPTS_DIR => matches!(ext.as_str(), "md"|"txt"),
        "icons" => !CACHES.iter().any(|cache| name.to_ascii_lowercase().starts_with(&format!("{cache}/")))
            && matches!(ext.as_str(), "png"|"jpg"|"jpeg"|"gif"|"bmp"|"ico"|"svg"|"webp"),
        crate::mcp::SKILLS_DIR => rest.split_once('/').is_some_and(|(_,file)| file == "SKILL.md"),
        HISTORY_DIR => rest == "index.json" || rest.strip_suffix(".json").is_some_and(crate::history::valid_id),
        _ => false,
    }
}

fn validate_names<'a>(names: impl Iterator<Item=&'a String>) -> Result<(), String> {
    let mut seen = BTreeSet::new();
    for name in names {
        if !allowed_file(name) || safe(name).is_none() || !seen.insert(name.to_uppercase()) {
            return Err("备份里存在未允许的路径或重复名称".into());
        }
        if seen.len() > MAX_FILES { return Err("备份文件数量超出限制".into()); }
    }
    Ok(())
}

fn unlinked(path: &Path) -> Result<Option<fs::Metadata>, String> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                if meta.file_attributes() & (0x400 | 0x1000 | 0x40000 | 0x400000) != 0 {
                    return Err("备份路径包含重解析点或占位文件".into());
                }
            }
            if meta.is_symlink() { return Err("备份路径不能经过链接".into()); }
            Ok(Some(meta))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

fn destination(root: &Path, relative: &Path) -> Result<PathBuf, String> {
    let mut path = root.to_path_buf();
    unlinked(&path)?;
    for part in relative {
        path.push(part);
        unlinked(&path)?;
    }
    Ok(path)
}

pub fn read_bounded(path: &Path, max: usize) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let meta = unlinked(path)?.ok_or("文件已不存在")?;
    if !meta.is_file() || meta.len() > max as u64 { return Err("文件过大或不是普通文件".into()); }
    let mut bytes = Vec::new();
    fs::File::open(path).and_then(|file| file.take(max as u64 + 1).read_to_end(&mut bytes))
        .map_err(|error| error.to_string())?;
    if bytes.len() > max { return Err("文件过大".into()); }
    Ok(bytes)
}

fn walk(root: &Path, folder: &str, found: &mut Vec<String>) -> Result<(), String> {
    let path = destination(root, Path::new(folder))?;
    if unlinked(&path)?.is_none() { return Ok(()); }
    for item in fs::read_dir(path).map_err(io_error)? {
        let item = item.map_err(io_error)?;
        let file = item.file_name().into_string().map_err(|_| "不支持的文件名")?;
        let name = format!("{folder}/{file}");
        if CACHES.iter().any(|cache| name.eq_ignore_ascii_case(cache)) { continue; }
        if folder == HISTORY_DIR && (file == "index.json" || !file.ends_with(".json")) { continue; }
        if safe(&name).is_none() { continue; }
        if item.file_type().map_err(io_error)?.is_dir() {
            if folder == HISTORY_DIR || folder.starts_with("skills/") { continue; }
            walk(root, &name, found)?;
        } else if allowed_file(&name) {
            if folder == HISTORY_DIR && unlinked(&item.path().with_extension("deleted"))?.is_some() {
                continue;
            }
            found.push(name);
            if found.len() > MAX_FILES { return Err("备份文件过多".into()); }
        }
    }
    Ok(())
}

fn io_error(error: io::Error) -> String { error.to_string() }

pub fn collect(dir: &Path, with_history: bool) -> Result<BTreeMap<String, Vec<u8>>, String> {
    let mut files = BTreeMap::new();
    let mut names = Vec::new();
    for &(name, _) in CONFIG_CHECKS {
        if unlinked(&destination(dir, Path::new(name))?)?.is_some() {
            names.push(name.to_owned());
        }
    }
    for folder in FOLDERS.iter().copied().chain(with_history.then_some(HISTORY_DIR)) {
        walk(dir, folder, &mut names)?;
    }
    validate_names(names.iter())?;
    let mut remaining = MAX_TOTAL;
    for name in names {
        let path = destination(dir, Path::new(&name))?;
        let bytes = read_bounded(&path, remaining)?;
        if let Some(&(_, check)) = CONFIG_CHECKS.iter().find(|(file, _)| *file == name) {
            validate_config(&name, check, &bytes)?;
        } else if name.starts_with("history/") {
            parse_history(&name, &bytes)?;
        }
        remaining -= bytes.len();
        files.insert(name, bytes);
    }
    Ok(files)
}

fn parse_history(name: &str, bytes: &[u8]) -> Result<crate::history::Conversation, String> {
    let item: crate::history::Conversation = serde_json::from_slice(bytes)
        .map_err(|_| "会话文件损坏，无法恢复")?;
    if !crate::history::valid_id(&item.id) || name != format!("{HISTORY_DIR}/{}.json", item.id) {
        return Err("会话编号和文件名不一致".into());
    }
    Ok(item)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct TestCredentials {
        values: std::cell::RefCell<BTreeMap<String, String>>,
        fail: std::cell::Cell<bool>,
        reject: Option<String>,
    }
    impl Credentials for TestCredentials {
        fn read(&self, name: &str) -> Result<Option<String>, String> {
            Ok(self.values.borrow().get(name).cloned())
        }
        fn put(&self, name: &str, value: &str) -> Result<(), String> {
            if self.fail.replace(false) || self.reject.as_deref() == Some(name) { return Err("模拟提交失败".into()); }
            self.values.borrow_mut().insert(name.into(), value.into());
            Ok(())
        }
        fn remove(&self, name: &str) -> Result<(), String> {
            self.values.borrow_mut().remove(name);
            Ok(())
        }
    }

    fn raw_bundle(files: &BTreeMap<String, Vec<u8>>) -> Bundle {
        Bundle { version: VERSION, created: 1, keys: BTreeMap::new(),
            files: files.iter().map(|(name,content)| (name.clone(), STANDARD.encode(content))).collect() }
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("myuri-backup-{name}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_backup_restores_into_another_folder() {
        let from = scratch("from");
        config::ensure_defaults(&from).unwrap();
        fs::create_dir_all(from.join("icons/lobehub")).unwrap();
        fs::write(from.join("icons/a.png"), [1, 2, 3]).unwrap();
        fs::write(from.join("icons/lobehub/x.svg"), "<svg/>").unwrap();
        fs::write(from.join("ui-state.toml"), "page = \"chat\"").unwrap();
        config::migrate_split_providers(&from).unwrap();
        let files = collect(&from, false).unwrap();
        assert!(files.contains_key("config.toml") && files.contains_key("prompts/翻译.md"));
        assert_eq!(files["icons/a.png"], [1, 2, 3]);
        assert!(!files.contains_key("icons/lobehub/x.svg") && !files.contains_key("ui-state.toml"));

        let keys = BTreeMap::from([
            ("example".into(), "dummy-chat".into()),
            ("image:example".into(), "dummy-image".into()),
            ("speech:example".into(), "dummy-speech".into()),
        ]);
        let packed = pack(&files, Some((&keys, "correct horse")), 7).unwrap();
        assert!(!String::from_utf8_lossy(&packed).contains("dummy-chat"));
        let printable = String::from_utf8_lossy(&packed);
        assert!(!printable.contains("config.toml") && !printable.contains("icons/a.png"));
        assert!(!printable.contains(&STANDARD.encode(&files["config.toml"])));
        let mut bundle = Bundle::unlock(&packed, "correct horse").unwrap();
        assert_eq!(bundle.created, 7);
        assert_eq!(bundle.keys, keys);
        assert!(Bundle::unlock(&packed, "wrong").is_err());
        // Fixture credential names above do not refer to real configured
        // providers. Reject them rather than creating orphaned credentials.
        let to = scratch("to");
        let saved = std::mem::take(&mut bundle.keys);
        let mut orphan = raw_bundle(&files);
        orphan.keys = saved;
        assert!(orphan.prepare(&to).is_err());
        fs::write(to.join("config.toml"), "# old\n").unwrap();
        assert_eq!(bundle.file_count(), files.len());
        let plan = bundle.prepare(&to).unwrap();
        plan.commit(&to, 99, false, &TestCredentials::default()).unwrap();
        assert_eq!(fs::read(to.join("icons/a.png")).unwrap(), [1, 2, 3]);
        assert_eq!(fs::read_to_string(to.join("backups/99/config.toml")).unwrap(), "# old\n");
        assert!(config::load_assistants(&to).is_ok());
        assert_eq!(fs::read(to.join(config::IMAGE_PROVIDERS_FILE)).unwrap(), config::DEFAULT_IMAGE_PROVIDERS.as_bytes());
        assert_eq!(fs::read(to.join(config::SPEECH_PROVIDERS_FILE)).unwrap(), config::DEFAULT_SPEECH_PROVIDERS.as_bytes());
        let _ = fs::remove_dir_all(from);
        let _ = fs::remove_dir_all(to);
    }

    #[test]
    fn keys_need_a_password_and_are_optional() {
        let files = BTreeMap::from([("config.toml".to_string(), b"".to_vec())]);
        let keys = BTreeMap::new();
        assert!(pack(&files, Some((&keys, "")), 1).is_err());
        for key in [WEBDAV_KEY, "image:@webdav", "speech:../test", "unknown:example", "image:"] {
            assert!(pack(&files, Some((&BTreeMap::from([(key.into(), "dummy".into())]), "sample")), 1).is_err());
        }
        assert!(pack(&files, None, 1).is_err());
        let packed = pack(&files, Some((&keys, "password")), 1).unwrap();
        let bundle = Bundle::unlock(&packed, "password").unwrap();
        assert_eq!(bundle.key_count(), 0);
        assert!(Bundle::unlock(b"{}", "").is_err());
    }

    #[test]
    fn bad_backups_change_nothing() {
        let dir = scratch("bad");
        let escape = BTreeMap::from([("../evil.txt".to_string(), b"x".to_vec())]);
        assert!(raw_bundle(&escape).prepare(&dir).is_err());
        let broken = BTreeMap::from([
            ("prompts/a.md".to_string(), b"x".to_vec()),
            ("providers.toml".to_string(), b"[[provider]]\nnope = 1\n".to_vec()),
        ]);
        assert!(raw_bundle(&broken).prepare(&dir).err().unwrap().contains("providers.toml"));
        assert!(!dir.join("prompts/a.md").exists());
        assert!(safe("C:/x").is_none() && safe("a\\b").is_none() && safe("a/b.md").is_some());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn legacy_keys_remain_readable_but_import_requires_a_preview() {
        let keys = BTreeMap::from([("fake".to_owned(), "fixture".to_owned())]);
        let sealed = seal(&serde_json::to_vec(&keys).unwrap(), "test-only", b"").unwrap();
        let old = serde_json::to_vec(&serde_json::json!({
            "version":1, "created":1, "files":{"config.toml":""}, "keys":sealed
        })).unwrap();
        let result = Bundle::unlock(&old, "test-only").unwrap();
        assert!(result.is_legacy());
        assert_eq!(result.keys, keys);
        assert!(Bundle::unlock(&old, "other").is_err());
    }

    #[test]
    fn invalid_windows_names_and_nonportable_areas_are_rejected() {
        for path in [
            "plugins/id/manifest.json", "plugin-trust.json", "trust/registry.json",
            "icons/CON.svg", "icons/com¹.jpg", "icons/desigN~1.png",
            "prompts/a.md ", "prompts/./x.md", "prompts/note.md:ads", "prompts//a.md",
            "skills/a/run.exe", "skills/a/../SKILL.md", "history/a.deleted",
            "history/index.json.", "icons/web/x.svg",
        ] {
            assert!(validate_names([path.to_owned()].iter()).is_err(), "{path}");
        }
        assert!(validate_names(["icons/T.png".to_owned(),"icons/t.PNG".to_owned()].iter()).is_err());
        let duplicate = br#"{"version":1,"created":0,"files":{"config.toml":"","config.toml":""}}"#;
        assert!(Bundle::unlock(duplicate, "").is_err());
    }

    #[test]
    fn merge_ignores_supplied_index_and_protects_local_and_deleted_conversations() {
        use crate::history::{self,Conversation,Entry};
        let dir = scratch("merge");
        let conversation = |id:&str, text:&str| Conversation {
            id: id.into(), assistant: "example".into(),
            messages: vec![Entry {role:"user".into(),text:text.into(),..Default::default()}],
            ..Default::default()
        };
        history::save(&dir,&conversation("keep","local")).unwrap();
        history::delete(&dir,"gone").unwrap();
        for id in ["new-a","new-b","keep","gone"] {
            let files = BTreeMap::from([
                (format!("history/{id}.json"),serde_json::to_vec(&conversation(id,"restored")).unwrap()),
                ("history/index.json".into(),b"not an authoritative index".to_vec()),
            ]);
            let plan = raw_bundle(&files).prepare(&dir).unwrap();
            plan.commit(&dir,4,false,&TestCredentials::default()).unwrap();
        }
        assert_eq!(history::list(&dir).len(), 5);
        assert_eq!(history::load(&dir,"keep").unwrap().messages[0].text,"local");
        assert!(history::load(&dir,"gone").is_none());
        assert!(history::load(&dir,"new-b").unwrap().messages[0].receipt.as_ref().unwrap().excluded);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn rollback_preserves_live_files_and_refuses_to_borrow_credentials() {
        let dir = scratch("rollback");
        let provider = |domain:&str| format!("[[provider]]\nid=\"demo\"\nbase_url=\"https://{domain}.test/v1\"\n");
        let files = BTreeMap::from([
            (config::PROVIDERS_FILE.into(),provider("one").into_bytes()),
            (config::SETTINGS_FILE.into(),b"# new".to_vec()),
            ("prompts/local.md".into(), b"local".to_vec()),
        ]);
        fs::write(dir.join(config::PROVIDERS_FILE),provider("one")).unwrap();
        fs::write(dir.join(config::SETTINGS_FILE),"# previous").unwrap();
        let store = TestCredentials::default();
        store.put("demo","previous").unwrap();
        store.fail.set(true);
        let mut bundle = raw_bundle(&files);
        bundle.keys.insert("demo".into(),"new".into());
        let plan = bundle.prepare(&dir).unwrap();
        assert!(plan.commit(&dir,5,true,&store).unwrap_err().contains("已回滚"));
        assert_eq!(fs::read_to_string(dir.join(config::SETTINGS_FILE)).unwrap(), "# previous");
        assert!(!dir.join("prompts/local.md").exists());
        assert_eq!(store.read("demo").unwrap().as_deref(), Some("previous"));
        let plan = raw_bundle(&files).prepare(&dir).unwrap();
        fs::write(dir.join(config::SETTINGS_FILE),"# concurrent").unwrap();
        assert!(plan.commit(&dir,6,true,&store).is_err());
        assert_eq!(fs::read_to_string(dir.join(config::SETTINGS_FILE)).unwrap(), "# concurrent");
        fs::write(dir.join(config::PROVIDERS_FILE),provider("other")).unwrap();
        let plan = raw_bundle(&files).prepare(&dir).unwrap();
        assert!(plan.commit(&dir,7,false,&store).is_err());
        assert_eq!(fs::read_to_string(dir.join(config::PROVIDERS_FILE)).unwrap(), provider("other"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn partial_key_installation_is_reversed_with_the_configuration() {
        let dir = scratch("partial-keys");
        let config = "[[provider]]\nid='a'\nbase_url='https://one.test'\n[[provider]]\nid='b'\nbase_url='https://two.test'\n";
        fs::write(dir.join(config::PROVIDERS_FILE),config).unwrap();
        let files = BTreeMap::from([
            (config::PROVIDERS_FILE.into(),config.as_bytes().to_vec()),
            (config::SETTINGS_FILE.into(),b"# new".to_vec()),
        ]);
        let store = TestCredentials { reject: Some("b".into()), ..Default::default() };
        store.put("a","previous").unwrap();
        let mut bundle = raw_bundle(&files);
        bundle.keys.insert("a".into(),"new".into());
        bundle.keys.insert("b".into(),"new".into());
        let plan = bundle.prepare(&dir).unwrap();
        assert!(plan.commit(&dir,5,true,&store).unwrap_err().contains("已回滚"));
        assert_eq!(store.read("a").unwrap().as_deref(),Some("previous"));
        assert_eq!(store.read("b").unwrap(),None);
        assert!(!dir.join(config::SETTINGS_FILE).exists());
        let _=fs::remove_dir_all(dir);
    }

    #[test]
    fn corrupt_mcp_config_is_rejected_on_collect_and_restore() {
        let dir = scratch("mcp");
        let broken_restore = BTreeMap::from([
            ("prompts/a.md".to_string(), b"x".to_vec()),
            (crate::mcp::MCP_FILE.to_string(), b"[[server]]\nname = \"bad\"\ncommand = \"a\"\nurl = \"https://x\"\n".to_vec()),
        ]);
        let err = raw_bundle(&broken_restore).prepare(&dir).err().unwrap();
        assert!(err.contains(crate::mcp::MCP_FILE), "{err}");
        assert!(!dir.join("prompts/a.md").exists());

        let bad_toml = BTreeMap::from([
            (crate::mcp::MCP_FILE.to_string(), b"[[server]\n".to_vec()),
        ]);
        assert!(raw_bundle(&bad_toml).prepare(&dir).err().unwrap().contains(crate::mcp::MCP_FILE));

        fs::write(dir.join(crate::mcp::MCP_FILE), "[[server]]\nname = \"bad name\"\ncommand = \"x\"\n").unwrap();
        assert!(collect(&dir, false).unwrap_err().contains(crate::mcp::MCP_FILE));

        let valid = "[[server]]\nname = \"docs\"\nurl = \"https://example.test/mcp\"\n";
        fs::write(dir.join(crate::mcp::MCP_FILE), valid).unwrap();
        let files = collect(&dir, false).unwrap();
        assert_eq!(files[crate::mcp::MCP_FILE], valid.as_bytes());
        let target = scratch("mcp-restore");
        let bundle = raw_bundle(&files);
        assert_eq!(bundle.file_count(), 1);
        bundle.prepare(&target).unwrap().commit(&target, 2, false, &TestCredentials::default()).unwrap();
        assert_eq!(fs::read_to_string(target.join(crate::mcp::MCP_FILE)).unwrap(), valid);
        let _ = fs::remove_dir_all(dir);
        let _ = fs::remove_dir_all(target);
    }
}
