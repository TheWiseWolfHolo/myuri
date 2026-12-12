//! Making pictures: sends the request, waits for services that work through
//! tasks, and fetches the results.

use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use myuri_core::config::ImageProvider;
use myuri_core::image::{self, ImageRequest, ImageSpec, ImageWire, Picture, Step};
use myuri_core::llm;

use crate::{net::Abort, plugins::image_adapter, secrets, vertex};

/// How long a task may take before giving up.
const PATIENCE: Duration = Duration::from_secs(600);

#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct ImageOptions {
    pub size: Option<String>,
    pub resolution: Option<String>,
    pub quality: Option<String>,
    pub format: Option<String>,
}

impl ImageOptions {
    pub fn new(provider: &ImageProvider, spec: ImageSpec) -> Self {
        fn pick<'a>(
            chosen: &str,
            mut options: impl Iterator<Item = &'a String>,
            default: Option<String>,
        ) -> Option<String> {
            options.find(|s| s.as_str() == chosen).cloned().or(default)
        }
        Self {
            size: pick(
                &provider.default_size,
                spec.sizes.iter().map(|(s, _)| s),
                Some(spec.default_size),
            ),
            resolution: pick(
                &provider.default_resolution,
                spec.resolutions.iter(),
                spec.default_resolution,
            ),
            quality: pick(
                &provider.default_quality,
                spec.qualities.iter().map(|(s, _)| s),
                spec.default_quality,
            ),
            format: pick(&provider.default_format, spec.formats.iter(), spec.default_format),
        }
    }
}

static ACTIVE: std::sync::LazyLock<std::sync::Mutex<std::collections::BTreeSet<PathBuf>>> =
    std::sync::LazyLock::new(Default::default);

#[derive(Debug)]
struct Lease(PathBuf);

impl Lease {
    fn start(path: &Path) -> Result<std::sync::Arc<Self>, String> {
        if !ACTIVE
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(path.to_path_buf())
        {
            return Err("这份任务正在处理中".into());
        }
        Ok(std::sync::Arc::new(Self(path.to_path_buf())))
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        ACTIVE.lock().unwrap_or_else(|p| p.into_inner()).remove(&self.0);
    }
}

/// Recovery keeps the remote job id, never the prompt, thumbnail, signed
/// download URL or credential. Only an authenticated GET can resume a job.
#[derive(Clone, Debug)]
pub struct Receipt {
    path: PathBuf,
    pub plugin: String,
    pub provider: String,
    pub stamp: u128,
    adapter_hash: String,
    route: String,
    sealed_job: String,
    saved: Vec<usize>,
    lease: Option<std::sync::Arc<Lease>>,
}

fn receipt_dir() -> PathBuf {
    crate::config_dir().join("pending-images")
}

fn binding(provider: &ImageProvider, key: &str, stamp: u128) -> String {
    let mut digest = rsa::sha2::Sha256::new();
    use rsa::sha2::Digest;
    for input in [
        provider.id.as_bytes(),
        provider.base_url.as_bytes(),
        key.as_bytes(),
        &stamp.to_le_bytes(),
    ] {
        digest.update(input.len().to_le_bytes());
        digest.update(input);
    }
    format!("{:x}", digest.finalize())
}

/// Bind the remote identifier to the Windows user, adapter and authorized
/// destination. No credentials or clear task ID go into the on-disk receipt.
/// CryptProtectData and CryptUnprotectData both allocate with LocalAlloc.
fn job_bytes(data: &[u8], route: &str, adapter: &str, seal: bool) -> Result<Vec<u8>, String> {
    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    use windows::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    };
    fn blob(bytes: &[u8]) -> Result<CRYPT_INTEGER_BLOB, String> {
        Ok(CRYPT_INTEGER_BLOB {
            cbData: bytes.len().try_into().map_err(|_| "任务回执过大")?,
            pbData: bytes.as_ptr().cast_mut(),
        })
    }
    let purpose = format!("Myuri/pending-image/1/{route}/{adapter}");
    let entropy = blob(purpose.as_bytes())?;
    let input = blob(data)?;
    let mut output = CRYPT_INTEGER_BLOB::default();
    unsafe {
        let flags = CRYPTPROTECT_UI_FORBIDDEN;
        if seal {
            CryptProtectData(
                &input,
                windows::core::PCWSTR::null(),
                Some(&entropy),
                None,
                None,
                flags,
                &mut output,
            )
            .map_err(|_| "无法加密生图任务号，未写入明文")?;
        } else {
            CryptUnprotectData(&input, None, Some(&entropy), None, None, flags, &mut output)
                .map_err(|_| "无法解密此任务号，请核对原 Windows 用户及渠道")?;
        }
        if output.pbData.is_null() {
            return Err("系统没有返回任务号数据".into());
        }
        let result = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        let _ = LocalFree(HLOCAL(output.pbData.cast()));
        Ok(result)
    }
}

impl Receipt {
    pub fn forget(&self) -> Result<(), String> {
        let _lease = Lease::start(&self.path)?;
        std::fs::remove_file(&self.path).map_err(|e| e.to_string())
    }
    fn store(&self) -> Result<(), String> {
        let bytes = serde_json::to_vec(&serde_json::json!({
            "plugin":self.plugin,"provider":self.provider,"version":self.adapter_hash,"stamp":self.stamp as u64,
            "route":self.route,"sealed_job":self.sealed_job,"saved":self.saved,
        }))
        .map_err(|e| e.to_string())?;
        let temp = self.path.with_extension(format!("{}.tmp", std::process::id()));
        std::fs::write(&temp, bytes).map_err(|e| e.to_string())?;
        std::fs::rename(&temp, &self.path).map_err(|e| e.to_string())
    }
    fn create(
        adapter: &myuri_core::plugins::Adapter,
        provider: &ImageProvider,
        key: &str,
        reply: &str,
    ) -> Result<Self, String> {
        let image = adapter.image.as_ref().ok_or("适配不支持图片")?;
        let poll = image.poll.as_ref().ok_or("没有任务查询定义")?;
        let value: serde_json::Value = serde_json::from_str(reply).map_err(|_| "任务响应无效")?;
        let data = image
            .envelope
            .as_deref()
            .and_then(|field| value.get(field))
            .filter(|v| v.is_object())
            .unwrap_or(&value);
        let job = data[&poll.id].as_str().ok_or("服务未提供任务编号")?.to_owned();
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros();
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = receipt_dir();
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let route = binding(provider, key, stamp);
        let sealed_job = crate::win::base64(&job_bytes(job.as_bytes(), &route, &adapter.sha256, true)?);
        let mut receipt = Self {
            path: dir.join(format!("{stamp}-{}-{seq}.json", std::process::id())),
            plugin: adapter.id.clone(),
            provider: provider.id.clone(),
            stamp,
            adapter_hash: adapter.sha256.clone(),
            route,
            sealed_job,
            saved: Vec::new(),
            lease: None,
        };
        receipt.lease = Some(Lease::start(&receipt.path)?);
        receipt.store()?;
        Ok(receipt)
    }
    fn load(path: PathBuf) -> Option<Self> {
        if std::fs::metadata(&path).ok()?.len() > 65536 {
            return None;
        }
        let value: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).ok()?).ok()?;
        let field = |name: &str| value.get(name)?.as_str().map(str::to_owned);
        Some(Self {
            path,
            lease: None,
            plugin: field("plugin")?,
            provider: field("provider")?,
            stamp: u128::from(value["stamp"].as_u64()?),
            adapter_hash: field("version")?,
            route: field("route")?,
            sealed_job: field("sealed_job")?,
            saved: serde_json::from_value(value["saved"].clone()).ok()?,
        })
    }
}

pub fn pending() -> Vec<Receipt> {
    let mut tasks: Vec<_> = std::fs::read_dir(receipt_dir())
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()) && e.path().extension().is_some_and(|ext| ext == "json"))
        .filter(|e| !ACTIVE.lock().unwrap_or_else(|p| p.into_inner()).contains(&e.path()))
        .filter_map(|e| Receipt::load(e.path()))
        .collect();
    tasks.sort_by_key(|r| std::cmp::Reverse(r.stamp));
    tasks
}

pub struct Generated {
    pub pictures: Vec<Vec<u8>>,
    pub warning: Option<String>,
    receipt: Option<Receipt>,
    complete: Vec<usize>,
}

impl Generated {
    pub fn accept_saved(&self) -> Result<(), String> {
        let Some(mut receipt) = self.receipt.clone() else {
            return Ok(());
        };
        if self.warning.is_some() {
            receipt.saved.extend(self.complete.iter().copied());
            receipt.saved.sort_unstable();
            receipt.saved.dedup();
            receipt.store()
        } else {
            std::fs::remove_file(receipt.path).map_err(|e| format!("图片已保存，清除回执失败，{e}"))
        }
    }
}

fn ensure_live(provider: &ImageProvider, key: &str) -> Result<(), String> {
    let channels = myuri_core::config::load_image_providers(&crate::config_dir()).map_err(|e| e.to_string())?;
    if !channels.iter().any(|p| p.enabled && p == provider) {
        return Err("生图渠道已变更或停用，已停止请求".into());
    }
    let stored = secrets::read_in(secrets::NS_IMAGE, &provider.id).ok_or("生图凭据已不可用")?;
    if !provider.keys_to_try(&stored, 0).contains(&key) {
        return Err("生图凭据已变更或停用".into());
    }
    Ok(())
}

pub fn generate_report(
    provider: &ImageProvider,
    request: &ImageRequest,
    abort: &Abort,
    session: &str,
) -> Result<Generated, String> {
    let adapter = image_adapter(provider)?;
    let image = adapter.image.as_ref().ok_or("适配不支持生图")?;
    let spec = image.spec(request.model).clone();
    if !request.references.is_empty() && !spec.supports_edit {
        return Err("这个模型不支持参考图".into());
    }
    let options = ImageOptions::new(provider, spec);
    let request = ImageRequest {
        size: request.size.or(options.size.as_deref()),
        resolution: request.resolution.or(options.resolution.as_deref()),
        quality: request.quality.or(options.quality.as_deref()),
        format: request.format.or(options.format.as_deref()),
        ..*request
    };
    let stored = secrets::read_in(secrets::NS_IMAGE, &provider.id).ok_or_else(|| {
        format!(
            "生图渠道 \"{0}\" 还没有密钥，用 myuri key --image {0} 设置",
            provider.id
        )
    })?;
    let mut failure = "密钥都停用了".to_string();
    let turn = crate::plugins::media_turn(secrets::NS_IMAGE, &provider.id, provider.key_strategy, session);
    for key in provider.keys_to_try(&stored, turn) {
        if abort.is_stopped() {
            return Err("请求已停止".into());
        }
        match with_key(&adapter, provider, key, &request, abort) {
            Ok(pictures) => return Ok(pictures),
            Err((reason, try_next)) => {
                failure = reason;
                if !try_next || abort.is_stopped() {
                    break;
                }
            }
        }
    }
    Err(failure)
}

/// One attempt. The flag in the error says whether another key may do better.
fn with_key(
    adapter: &myuri_core::plugins::Adapter,
    provider: &ImageProvider,
    key: &str,
    request: &ImageRequest,
    abort: &Abort,
) -> Result<Generated, (String, bool)> {
    let fatal = |reason: String| (reason, false);
    adapter.check_enabled().map_err(fatal)?;
    ensure_live(provider, key).map_err(fatal)?;
    let base = if provider.vertex {
        adapter.vertex_base(&provider.base_url).map_err(fatal)?
    } else {
        provider.base_url.clone()
    };
    let token = if provider.vertex {
        Some(vertex::token(secrets::NS_IMAGE, &provider.id, key, &base).map_err(fatal)?)
    } else {
        None
    };
    let api_key = token.as_deref().unwrap_or(key);
    let (url, mut headers, body) = match adapter.image_wire(&base, api_key, request).map_err(fatal)? {
        ImageWire::Json(sent) => (sent.url, sent.headers, sent.body.to_string().into_bytes()),
        ImageWire::Multipart { url, headers, body } => (url, headers, body),
    };
    merge_headers(provider, &mut headers);
    adapter.check_enabled().map_err(fatal)?;
    ensure_live(provider, key).map_err(fatal)?;
    let (status, body) = abort
        .post(&url, &headers, &body)
        .map_err(|reason| fatal(format!("{reason}。服务可能已接单，未重新提交")))?;
    let mut reply = String::from_utf8_lossy(&body).into_owned();
    if !(200..300).contains(&status) {
        return Err((
            llm::describe_failure(status, &reply),
            matches!(status, 401 | 402 | 403 | 429),
        ));
    }
    let started = Instant::now();
    let mut receipt = None;
    let mut warning = None;
    let pictures = loop {
        match adapter.image_reply(&base, api_key, &reply).map_err(fatal)? {
            Step::Done(pictures) => break pictures,
            Step::Wait { url, mut headers } => {
                if receipt.is_none() && warning.is_none() {
                    match Receipt::create(adapter, provider, key, &reply) {
                        Ok(saved) => receipt = Some(saved),
                        Err(e) => warning = Some(format!("无法保存查询回执，{e}")),
                    }
                }
                if started.elapsed() > PATIENCE {
                    return Err(fatal("已停止等待，可在适配页查询原任务".into()));
                }
                let wait = adapter
                    .image
                    .as_ref()
                    .and_then(|i| i.poll.as_ref())
                    .ok_or_else(|| fatal("缺少轮询参数".into()))?
                    .interval_ms;
                let poll_at = Instant::now() + Duration::from_millis(wait);
                while Instant::now() < poll_at {
                    if abort.is_stopped() {
                        return Err(fatal("已停止等待，云端任务可能仍在运行".into()));
                    }
                    std::thread::sleep(Duration::from_millis(40));
                }
                adapter.check_enabled().map_err(fatal)?;
                ensure_live(provider, key).map_err(fatal)?;
                merge_headers(provider, &mut headers);
                reply = String::from_utf8_lossy(&abort.get(&url, &headers).map_err(fatal)?).into_owned();
            }
        }
    };
    let mut result = collect_images(adapter, pictures, receipt, abort).map_err(fatal)?;
    if result.warning.is_none() {
        result.warning = warning;
    }
    Ok(result)
}

fn collect_images(
    adapter: &myuri_core::plugins::Adapter,
    pictures: Vec<Picture>,
    receipt: Option<Receipt>,
    abort: &Abort,
) -> Result<Generated, String> {
    let mut result = Generated {
        pictures: Vec::new(),
        warning: None,
        receipt,
        complete: Vec::new(),
    };
    let mut failures = Vec::new();
    for (index, picture) in pictures.into_iter().enumerate() {
        if result.receipt.as_ref().is_some_and(|r| r.saved.contains(&index)) {
            continue;
        }
        let next = (|| -> Result<Vec<u8>, String> {
            if abort.is_stopped() {
                return Err("请求已停止".into());
            }
            let bytes = match picture {
                Picture::Url(url) => {
                    adapter.check_enabled()?;
                    if !myuri_core::config::valid_endpoint(&url) {
                        return Err("图片地址无效".into());
                    }
                    abort.get(&url, &[])?
                }
                Picture::Base64(data) => base64::engine::general_purpose::STANDARD
                    .decode(data.trim())
                    .map_err(|_| "图片数据解不开")?,
            };
            if !valid_image(&bytes) {
                return Err("返回数据不是有效图片".into());
            }
            Ok(bytes)
        })();
        match next {
            Ok(bytes) => {
                result.pictures.push(bytes);
                result.complete.push(index);
            }
            Err(reason) => failures.push(format!("第 {} 张，{reason}", index + 1)),
        }
    }
    if result.pictures.is_empty() && failures.is_empty() {
        return Err("没有尚未保存的图片".into());
    }
    if !failures.is_empty() {
        let failed = failures.join("。");
        if result.pictures.is_empty() {
            return Err(failed);
        }
        result.warning = Some(format!("已取回 {} 张图片。{failed}", result.pictures.len()));
    }
    Ok(result)
}

/// Explicitly look up a previously submitted job exactly once. No POST,
/// automatic key switching or fallback to a different adapter is possible.
pub fn recover(receipt: Receipt, abort: &Abort) -> Result<String, String> {
    let _lease = Lease::start(&receipt.path)?;
    if !receipt.path.is_file() {
        return Err("任务已取回或回执已移除".into());
    }
    let provider = myuri_core::config::load_image_providers(&crate::config_dir())
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|p| p.enabled && p.id == receipt.provider)
        .ok_or("原生图渠道已停用或不存在")?;
    let adapter = image_adapter(&provider)?;
    if adapter.sha256 != receipt.adapter_hash || adapter.id != receipt.plugin {
        return Err("适配内容已经变化，请先恢复原版本再查询".into());
    }
    let poll = adapter
        .image
        .as_ref()
        .and_then(|i| i.poll.as_ref())
        .ok_or("当前适配没有查询能力")?;
    let stored = secrets::read_in(secrets::NS_IMAGE, &provider.id).ok_or("原凭据不可用")?;
    let key = provider
        .keys_to_try(&stored, 0)
        .into_iter()
        .find(|key| binding(&provider, key, receipt.stamp) == receipt.route)
        .ok_or("原始渠道地址或凭据已变化，未发送查询")?;
    let sealed = base64::engine::general_purpose::STANDARD
        .decode(&receipt.sealed_job)
        .map_err(|_| "任务回执损坏")?;
    let job = String::from_utf8(job_bytes(&sealed, &receipt.route, &receipt.adapter_hash, false)?)
        .map_err(|_| "任务号格式不正确")?;
    let id = myuri_core::plugins::resource_id(&serde_json::json!({"id":job}), "id")?;
    let base = if provider.vertex {
        adapter.vertex_base(&provider.base_url)?
    } else {
        provider.base_url.clone()
    };
    let token = if provider.vertex {
        Some(vertex::token(secrets::NS_IMAGE, &provider.id, key, &base)?)
    } else {
        None
    };
    let mut headers = adapter.auth.headers(token.as_deref().unwrap_or(key));
    merge_headers(&provider, &mut headers);
    let url = myuri_core::plugins::endpoint(&base, &poll.poll.replace("{id}", &id))?;
    adapter.check_enabled()?;
    ensure_live(&provider, key)?;
    let body = abort.get(&url, &headers)?;
    match adapter.image_reply(&base, "", &String::from_utf8_lossy(&body))? {
        Step::Wait { .. } => Ok("任务还在处理中，稍后可再查询".into()),
        Step::Done(pictures) => {
            let result = collect_images(&adapter, pictures, Some(receipt), abort)?;
            let dir = folder();
            for (index, bytes) in result.pictures.iter().enumerate() {
                save(&dir, bytes, index)?;
            }
            result.accept_saved()?;
            Ok(format!(
                "已保存 {} 张图片到 {}。{}",
                result.pictures.len(),
                dir.display(),
                result.warning.unwrap_or_default()
            ))
        }
    }
}

fn merge_headers(provider: &ImageProvider, headers: &mut Vec<(String, String)>) {
    for (name, value) in &provider.headers {
        if matches!(
            name.to_ascii_lowercase().as_str(),
            "authorization" | "x-api-key" | "x-goog-api-key" | "xi-api-key" | "cookie" | "content-type"
        ) {
            continue;
        }
        if let Some((_, current)) = headers
            .iter_mut()
            .find(|(existing, _)| existing.eq_ignore_ascii_case(name))
        {
            if !current.starts_with("multipart/form-data; boundary=") {
                current.clone_from(value);
            }
        } else {
            headers.push((name.clone(), value.clone()));
        }
    }
}

fn valid_image(bytes: &[u8]) -> bool {
    match image::extension(bytes) {
        "" => false,
        "svg" => true,
        _ => ::image::load_from_memory(bytes).is_ok(),
    }
}

/// Where generated pictures are kept: `Pictures\Myuri` in the user's folder.
pub fn folder() -> PathBuf {
    let home = std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_default();
    home.join("Pictures").join("Myuri")
}

/// Save a picture under a name made from the time. Returns its path.
pub fn save(folder: &Path, bytes: &[u8], index: usize) -> Result<PathBuf, String> {
    std::fs::create_dir_all(folder).map_err(|error| error.to_string())?;
    let extension = image::extension(bytes);
    if extension.is_empty() {
        return Err("未知图片格式".into());
    }
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|now| now.as_millis())
        .unwrap_or(0);
    for index in index.. {
        let path = folder.join(format!("{stamp}-{index}.{extension}"));
        match std::fs::File::create_new(&path) {
            Ok(mut file) => {
                if let Err(error) = file.write_all(bytes) {
                    drop(file);
                    let _ = std::fs::remove_file(&path);
                    return Err(error.to_string());
                }
                return Ok(path);
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.to_string()),
        }
    }
    unreachable!()
}

#[cfg(test)]
mod receipt_tests {
    use super::*;
    #[test]
    fn synthetic_job_id_is_user_protected_and_cannot_be_rebound() {
        let plain = b"synthetic-remote-id";
        let mut sealed = job_bytes(plain, "route-a", "adapter-a", true).unwrap();
        assert!(!sealed.windows(plain.len()).any(|part| part == plain));
        assert_eq!(job_bytes(&sealed, "route-a", "adapter-a", false).unwrap(), plain);
        assert!(job_bytes(&sealed, "route-b", "adapter-a", false).is_err());
        assert!(job_bytes(&sealed, "route-a", "adapter-b", false).is_err());
        let last = sealed.len() - 1;
        sealed[last] ^= 1;
        assert!(job_bytes(&sealed, "route-a", "adapter-a", false).is_err());
    }
}
