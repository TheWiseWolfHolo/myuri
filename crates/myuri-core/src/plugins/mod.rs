//! Local adapters are data, never executable code. The immutable Arc held by
//! an operation pins its mappings. Revoking its grant still blocks later I/O.
use crate::config::{Api, SpeechApi};
use crate::llm::HttpRequest;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};

mod contract;
mod controls;
pub use contract::*;

#[derive(Deserialize)]
struct Pin {
    version: String,
    sha256: String,
    alternate: Option<Alternate>,
    #[cfg(test)]
    replay: String,
    #[cfg(test)]
    source: String,
}
static BUNDLE: LazyLock<BTreeMap<String, Pin>> =
    LazyLock::new(|| serde_json::from_str(include_str!("../../../../plugins/lock.json")).expect("bundled plugin lock"));
struct Roots {
    shipped: PathBuf,
    profile: Option<PathBuf>,
}
static ROOTS: OnceLock<Roots> = OnceLock::new();

pub fn initialize(shipped: PathBuf, profile: PathBuf) {
    let _ = ROOTS.set(Roots {
        shipped,
        profile: Some(profile),
    });
}

fn roots() -> &'static Roots {
    ROOTS.get_or_init(|| Roots {
        // Library consumers and isolated tests have no user profile.
        #[cfg(any(test, debug_assertions))]
        shipped: Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins"),
        #[cfg(not(any(test, debug_assertions)))]
        shipped: PathBuf::from("plugins"),
        profile: None,
    })
}

pub fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn validate_id(id: &str) -> Result<(), String> {
    if id.is_empty()
        || id.len() > 64
        || !id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
        || matches!(id, "con" | "prn" | "nul" | "aux")
        || ((id.starts_with("com") || id.starts_with("lpt")) && id.len() == 4 && id.as_bytes()[3].is_ascii_digit())
    {
        return Err("适配 ID 须为小写字母、数字、短横线或下划线，最多 64 字符".into());
    }
    Ok(())
}

#[derive(Clone, Default, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "source", rename_all = "lowercase", deny_unknown_fields)]
pub enum Source {
    #[default]
    Bundled,
    Local,
    Pinned {
        version: String,
    },
}

impl Source {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Bundled => "随包",
            Self::Local => "本地副本",
            Self::Pinned { .. } => "固定版本",
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Choice {
    source: Source,
    disabled: bool,
    grant: String,
    reviewed: String,
}
fn profile() -> Result<&'static Path, String> {
    roots().profile.as_deref().ok_or_else(|| "未指定适配目录".into())
}
fn choice_path(id: &str) -> Result<PathBuf, String> {
    validate_id(id)?;
    Ok(profile()?.join("choices").join(format!("{id}.json")))
}
fn choice(id: &str) -> Result<Choice, String> {
    validate_id(id)?;
    if roots().profile.is_none() {
        return Ok(Choice::default());
    }
    match fs::read(choice_path(id)?) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| format!("{id} 的启用记录无效，已暂停使用")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Choice::default()),
        Err(e) => Err(format!("无法读取 {id} 的启用记录，{e}")),
    }
}
fn store(id: &str, choice: &Choice) -> Result<(), String> {
    let path = choice_path(id)?;
    fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
    let bytes = serde_json::to_vec_pretty(choice).map_err(|e| e.to_string())?;
    let temp = path.with_extension(format!("{}.tmp", std::process::id()));
    fs::write(&temp, bytes).map_err(|e| e.to_string())?;
    fs::rename(temp, path).map_err(|e| e.to_string())?;
    DISPLAY.lock().unwrap_or_else(|p| p.into_inner()).remove(id);
    Ok(())
}
fn path(id: &str, source: &Source) -> Result<PathBuf, String> {
    validate_id(id)?;
    Ok(match source {
        Source::Bundled => {
            let pin = BUNDLE
                .get(id)
                .ok_or_else(|| format!("没有随包适配 {id}，请在设置中启用本地版本"))?;
            roots().shipped.join(id).join(&pin.version)
        }
        Source::Local => profile()?.join("local").join(id),
        Source::Pinned { version } => {
            validate_version(version)?;
            profile()?.join("versions").join(id).join(version)
        }
    }
    .join("manifest.json"))
}
fn validate_version(version: &str) -> Result<(), String> {
    if version.len() <= 48
        && version.split('.').count() == 3
        && version
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
    {
        Ok(())
    } else {
        Err("适配版本应写成三个数字，例如 1.0.0".into())
    }
}

#[derive(Debug)]
pub struct Adapter {
    pub manifest: Manifest,
    pub source: Source,
    pub sha256: String,
    grant: String,
}
impl std::ops::Deref for Adapter {
    type Target = Manifest;
    fn deref(&self) -> &Self::Target {
        &self.manifest
    }
}

type Cache = BTreeMap<(String, PathBuf), Arc<Adapter>>;
static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(|| Mutex::new(BTreeMap::new()));

fn read_manifest(path: &Path) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let mut bytes = Vec::new();
    let file = fs::File::open(path).map_err(|e| format!("无法读取 {}，{e}", path.display()))?;
    file.take(256 * 1024 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > 256 * 1024 {
        return Err("适配清单超过 256 KiB".into());
    }
    Ok(bytes)
}

pub fn preview(id: &str, source: &Source) -> Result<Arc<Adapter>, String> {
    let file = path(id, source)?;
    let bytes = read_manifest(&file)?;
    let sha256 = digest(&bytes);
    let key = (id.to_string(), file);
    if let Some(existing) = CACHE.lock().unwrap_or_else(|p| p.into_inner()).get(&key)
        && existing.sha256 == sha256
    {
        return Ok(existing.clone());
    }
    if *source == Source::Bundled && sha256 != BUNDLE[id].sha256 {
        return Err(format!("{id} 随包文件校验失败，请恢复原文件或使用本地副本"));
    }
    let manifest: Manifest =
        serde_json::from_slice(&bytes).map_err(|e| format!("{id} 第 {} 行第 {} 列格式错误", e.line(), e.column()))?;
    if manifest.id != id {
        return Err("文件夹和适配 ID 不一致".into());
    }
    validate_version(&manifest.version)?;
    match source {
        Source::Pinned { version } if *version != manifest.version => {
            return Err("适配目录和版本不一致".into());
        }
        Source::Bundled if manifest.version != BUNDLE[id].version => {
            return Err("随包适配版本不一致".into());
        }
        _ => {}
    }
    manifest.validate()?;
    let grant = digest(manifest.permissions().as_bytes());
    let candidate = Arc::new(Adapter {
        manifest,
        sha256,
        grant,
        source: source.clone(),
    });
    let mut cache = CACHE.lock().unwrap_or_else(|p| p.into_inner());
    if cache.len() >= 128 {
        cache.clear();
    }
    cache.insert(key, candidate.clone());
    Ok(candidate)
}

impl Adapter {
    fn verify(&self, state: &Choice) -> Result<(), String> {
        if state.disabled {
            return Err(format!("{} 已停用", self.name));
        }
        if self.source != state.source || (self.source != Source::Bundled && self.grant != state.grant) {
            return Err(format!(
                "{} 来源、权限或调用范围已变化，请先在适配设置中确认",
                self.name
            ));
        }
        if matches!(self.source, Source::Pinned { .. }) && state.reviewed != self.sha256 {
            return Err(format!("{} 的固定版本发生变化，请重新审阅", self.name));
        }
        Ok(())
    }
    pub fn check_enabled(&self) -> Result<(), String> {
        self.verify(&choice(&self.id)?)
    }
}

type DisplayCache = BTreeMap<String, (std::time::Instant, Option<Arc<Adapter>>)>;
static DISPLAY: LazyLock<Mutex<DisplayCache>> = LazyLock::new(Default::default);

/// Rendering may look up the same capabilities many times in one frame.
/// Never use this short-lived cache to authorize or send a request.
pub fn for_display(id: &str) -> Option<Arc<Adapter>> {
    if let Some((time, entry)) = DISPLAY.lock().unwrap_or_else(|p| p.into_inner()).get(id)
        && time.elapsed() < std::time::Duration::from_secs(1)
    {
        return entry.clone();
    }
    let plugin = resolve(id).ok();
    let mut cache = DISPLAY.lock().unwrap_or_else(|p| p.into_inner());
    if cache.len() >= 128 {
        cache.clear();
    }
    cache.insert(id.to_owned(), (std::time::Instant::now(), plugin.clone()));
    plugin
}

pub fn resolve(id: &str) -> Result<Arc<Adapter>, String> {
    let state = choice(id)?;
    if state.disabled {
        return Err(format!("适配 {id} 已停用"));
    }
    let plugin = preview(id, &state.source)?;
    plugin.verify(&state)?;
    Ok(plugin)
}

pub fn activate(id: &str, source: Source, expected: &str) -> Result<(), String> {
    let selected = preview(id, &source)?;
    if selected.sha256 != expected {
        return Err("清单在预览后已修改，请重新预览".into());
    }
    store(
        id,
        &Choice {
            source,
            grant: selected.grant.clone(),
            reviewed: selected.sha256.clone(),
            disabled: false,
        },
    )
}
pub fn disable(id: &str) -> Result<(), String> {
    store(
        id,
        &Choice {
            disabled: true,
            ..choice(id)?
        },
    )
}

pub fn edit_local(id: &str) -> Result<PathBuf, String> {
    use std::io::Write;
    let target = path(id, &Source::Local)?;
    if !target.try_exists().map_err(|e| e.to_string())? {
        let source = choice(id)?.source;
        let original = preview(id, &source)?;
        let bytes = read_manifest(&path(id, &source)?)?;
        if original.sha256 != digest(&bytes) {
            return Err("原版已变化，请重新打开".into());
        }
        fs::create_dir_all(target.parent().unwrap()).map_err(|e| e.to_string())?;
        fs::File::create_new(&target)
            .and_then(|mut f| f.write_all(&bytes))
            .map_err(|e| e.to_string())?;
    }
    Ok(target)
}

#[derive(Clone, Debug)]
pub struct PluginInfo {
    pub mapped_models: usize,
    pub id: String,
    pub name: String,
    pub image: bool,
    pub speech: bool,
    pub chat: Option<Api>,
    pub vertex: bool,
    pub enabled: bool,
    pub source: Source,
    pub version: String,
    pub modified: bool,
    pub error: Option<String>,
}

fn subdirs(dir: &Path) -> impl Iterator<Item = String> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|f| f.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|f| f.file_name().into_string().ok())
}

pub fn sources(id: &str) -> Vec<Source> {
    if validate_id(id).is_err() {
        return Vec::new();
    }
    let mut result = Vec::new();
    if BUNDLE.contains_key(id) {
        result.push(Source::Bundled);
    }
    if let Ok(profile) = profile() {
        if profile.join("local").join(id).is_dir() {
            result.push(Source::Local);
        }
        result.extend(
            subdirs(&profile.join("versions").join(id))
                .filter(|v| validate_version(v).is_ok())
                .map(|version| Source::Pinned { version }),
        );
    }
    result
}

pub fn list() -> Vec<PluginInfo> {
    let mut all: BTreeSet<String> = BUNDLE.keys().cloned().collect();
    if let Ok(profile) = profile() {
        for dir in ["versions", "local"] {
            all.extend(subdirs(&profile.join(dir)).filter(|id| validate_id(id).is_ok()));
        }
    }
    all.into_iter()
        .map(|id| {
            let state = choice(&id);
            let source = state.as_ref().map(|s| s.source.clone()).unwrap_or_default();
            let candidate = preview(&id, &source);
            let error = match &state {
                Ok(state) => match &candidate {
                    Ok(adapter) if !state.disabled => adapter.verify(state).err(),
                    Ok(_) => None,
                    Err(e) => Some(e.clone()),
                },
                Err(e) => Some(e.clone()),
            };
            let plugin = candidate.ok();
            let name = plugin.as_ref().map(|p| p.name.clone()).unwrap_or_else(|| id.clone());
            let enabled = state.as_ref().is_ok_and(|c| !c.disabled) && error.is_none();
            let modified =
                state.is_ok_and(|c| !c.reviewed.is_empty() && plugin.as_ref().is_some_and(|p| p.sha256 != c.reviewed));
            PluginInfo {
                mapped_models: plugin
                    .as_ref()
                    .map_or(0, |p| p.models.values().filter(|m| !m.by_effort.is_empty()).count()),
                id,
                name,
                enabled,
                source,
                modified,
                error,
                image: plugin.as_ref().is_some_and(|p| p.image.is_some()),
                speech: plugin.as_ref().is_some_and(|p| p.speech.is_some()),
                vertex: plugin.as_ref().is_some_and(|p| p.vertex.is_some()),
                chat: plugin.as_ref().and_then(|p| p.chat),
                version: plugin.as_ref().map(|p| p.version.clone()).unwrap_or_default(),
            }
        })
        .collect()
}

pub fn chat(id: Option<&str>, vertex: bool, api: Api) -> Result<Option<Arc<Adapter>>, String> {
    let Some(id) = id.or(vertex.then_some("vertex")) else {
        return Ok(None);
    };
    let adapter = resolve(id)?;
    if adapter.chat != Some(api) || vertex != adapter.vertex.is_some() {
        return Err(format!("{} 与渠道的对话协议或认证类型不匹配", adapter.name));
    }
    Ok(Some(adapter))
}

impl Adapter {
    pub fn model_info(
        &self,
        model: &str,
        fallback: Option<&crate::catalog::ModelInfo>,
    ) -> Option<crate::catalog::ModelInfo> {
        let Some(profile) = self.models.get(model) else {
            return fallback.cloned();
        };
        let mut info = fallback.cloned().unwrap_or_default();
        if let Some(efforts) = &profile.efforts {
            info.reasoning = !efforts.is_empty();
            info.efforts = efforts.clone();
            info.budget = None;
            info.toggle = efforts.contains(&crate::config::Reasoning::None);
        }
        if let Some((min, max)) = profile.budget {
            info.reasoning = true;
            info.efforts.clear();
            info.budget = Some((min, max));
            info.toggle = min == 0;
        }
        info.context = profile.context.or(info.context);
        info.output = profile.output.or(info.output);
        info.vision = profile.vision.unwrap_or(info.vision);
        info.tool_call = profile.tool_call.unwrap_or(info.tool_call);
        info.temperature = profile.temperature.or(info.temperature);
        Some(info)
    }

    pub fn check_model(&self, model: &str) -> Result<(), String> {
        if !self.models.contains_key(model) && self.models.values().any(|rule| !rule.by_effort.is_empty()) {
            return Err("此型号没有经过验证的参数映射，请更新适配或明确选择标准协议".into());
        }
        Ok(())
    }

    pub fn patch_chat(&self, model: &str, request: &mut HttpRequest) -> Result<(), String> {
        self.check_enabled()?;
        self.map_chat(model, request)
    }

    fn map_chat(&self, model: &str, request: &mut HttpRequest) -> Result<(), String> {
        self.check_model(model)?;
        if let Some(rule) = self.models.get(model) {
            if let Some(actual) = &rule.alias {
                if self.chat == Some(Api::Gemini) {
                    let suffix = format!("/models/{model}:streamGenerateContent?alt=sse");
                    let prefix = request.url.strip_suffix(&suffix).ok_or("无法匹配模型路径")?;
                    request.url = format!("{prefix}/models/{}:streamGenerateContent?alt=sse", model_path(actual)?);
                } else {
                    request.body["model"] = actual.clone().into();
                }
            }
            rule.apply_controls(&mut request.body)?;
            for (field, value) in &rule.parameters {
                set(&mut request.body, field, value.clone())?;
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct VoiceFeatures {
    pub directory: bool,
    pub custom_voice: bool,
    pub language: bool,
    pub formats: bool,
    pub speed: [f32; 2],
    pub models: bool,
}

pub fn voice_features(api: SpeechApi, id: Option<&str>) -> VoiceFeatures {
    for_display(id.unwrap_or(api.as_str()))
        .and_then(|p| {
            p.speech.as_ref().map(|s| VoiceFeatures {
                directory: s.voices.is_some(),
                custom_voice: s.custom_voice,
                language: s.language,
                formats: s.formats,
                speed: s.speed,
                models: s.models.is_some(),
            })
        })
        .unwrap_or_default()
}

pub fn google_endpoint(address: &str) -> Result<(), String> {
    let url = url::Url::parse(address).map_err(|_| "服务账号地址无效")?;
    let host = url.host_str().unwrap_or_default();
    if !crate::config::valid_endpoint(address)
        || url.scheme() != "https"
        || url.port().is_some()
        || url.query().is_some()
        || !(host == "aiplatform.googleapis.com"
            || host.strip_suffix("-aiplatform.googleapis.com").is_some_and(|region| {
                !region.is_empty() && region.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            }))
    {
        return Err("服务账号只允许访问 Google AI Platform 的 HTTPS 地址".into());
    }
    Ok(())
}

impl Adapter {
    pub fn vertex_base(&self, address: &str) -> Result<String, String> {
        google_endpoint(address)?;
        let vertex = self.vertex.as_ref().ok_or("适配未声明服务账号能力")?;
        let (prefix, rest) = address
            .trim_end_matches('/')
            .split_once("/projects/")
            .ok_or("请在地址中指定项目和区域")?;
        let mut parts = rest.split('/');
        let project = parts.next().unwrap_or_default();
        if parts.next() != Some("locations") {
            return Err("服务账号地址缺少区域".into());
        }
        let region = parts.next().unwrap_or_default();
        let valid = |s: &str| {
            !s.is_empty()
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
                && !matches!(s, "." | "..")
        };
        if !valid(project) || !valid(region) {
            return Err("项目或区域无效".into());
        }
        let path = vertex.root.replace("{project}", project).replace("{region}", region);
        Ok(format!("{prefix}{path}"))
    }
}

impl Adapter {
    /// Construct a synthetic request locally. The preview has no access to
    /// credential storage, user messages or network transport.
    pub fn example(&self) -> Result<String, String> {
        use crate::image::{ImageRequest, ImageWire};
        use crate::speech::TtsOptions;
        let base = "https://preview.invalid/v1";
        let mut output = Vec::new();
        if let Some(api) = self.chat {
            let model = self
                .examples
                .chat
                .as_deref()
                .or_else(|| self.models.keys().next().map(String::as_str))
                .unwrap_or("example-model");
            let info = self.model_info(model, None);
            let turns = [crate::llm::Turn::user("你好")];
            let reasoning = info.as_ref().and_then(|i| i.fit(crate::config::Reasoning::Medium));
            let chat = crate::llm::ChatRequest {
                model,
                system: "",
                turns: &turns,
                reasoning,
                temperature: None,
                info: info.as_ref(),
                tools: &[],
            };
            let mut request = crate::llm::build(api, base, "", &chat);
            self.map_chat(model, &mut request)?;
            if let Some(info) = info {
                output.push(format!(
                    "{} · 可用思考档位 {}",
                    model,
                    info.levels().iter().map(|l| l.as_str()).collect::<Vec<_>>().join(" / ")
                ));
            }
            output.push(format!("POST {}\n{:#}", request.url, request.body));
        }
        if let Some(image) = &self.image {
            let model = self.examples.image.as_deref().unwrap_or("example-model");
            let spec = image.spec(model);
            let input = ImageRequest {
                model,
                prompt: "湖面上的小船",
                size: Some(&spec.default_size),
                quality: spec.default_quality.as_deref(),
                resolution: spec.default_resolution.as_deref(),
                format: spec.default_format.as_deref(),
                references: &[],
            };
            if let ImageWire::Json(request) = self.image_wire(base, "", &input)? {
                output.push(format!("POST {}\n{:#}", request.url, request.body));
            }
        }
        if let Some(speech) = &self.speech {
            let model = self.examples.tts.as_deref().unwrap_or("example-model");
            let request = self.tts_request(base, "", model, "你好", &TtsOptions::default())?;
            output.push(format!("POST {}\n{:#}", request.url, request.body));
            let asr = self.examples.asr.as_deref().unwrap_or("example-asr");
            let (request, _) = self.stt_upload(base, "", asr, &[])?;
            output.push(format!("识别 · {asr}\nPOST {}", request.url));
            if let Some(job) = &speech.job {
                output.push(format!(
                    "POST {}{}\n{:#}",
                    base,
                    job.start,
                    self.start_transcription(asr, "sample")?
                ));
            }
        }
        Ok(output.join("\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::{ImageRequest, ImageWire, Picture, Step};
    use crate::speech::TtsOptions;
    use serde_json::{Value, json};

    // Compare against the source adapter's synthetic output, including missing
    // vs explicit null. JSON numbers from JS may lose an integral decimal suffix.
    fn replay_chat(plugin: &Adapter, case: &Value) {
        use crate::config::Reasoning;
        use crate::llm::{ChatRequest, Turn, build};
        let Some(cases) = case["cases"].as_array() else {
            assert!(plugin.models.values().all(|rule| rule.by_effort.is_empty()));
            return;
        };
        assert!(!cases.is_empty());
        let mut seen = BTreeSet::new();
        for replay in cases {
            let model = replay["model"].as_str().unwrap();
            let effort = replay["effort"].as_str().unwrap();
            let reasoning = if effort == "default" {
                None
            } else {
                Some(Reasoning::parse(effort).unwrap())
            };
            let temperature = replay["temperature"].as_f64().map(|v| v as f32);
            if temperature.is_none() {
                seen.insert((model, effort));
            }
            let info = plugin.model_info(model, None);
            let turns = [Turn::user("only this material")];
            let chat = ChatRequest {
                model,
                system: "",
                turns: &turns,
                reasoning,
                temperature,
                info: info.as_ref(),
                tools: &[],
            };
            let mut request = build(plugin.chat.unwrap(), "https://replay.invalid/v1", "", &chat);
            let url = request.url.clone();
            let headers = request.headers.clone();
            plugin.map_chat(model, &mut request).unwrap();
            assert_eq!(request.url, url);
            assert_eq!(request.headers, headers);
            let sent = request.body.as_object_mut().unwrap();
            assert_eq!(sent.remove("model"), Some(json!(model)));
            assert_eq!(sent.remove("stream"), Some(json!(true)));
            assert_eq!(
                sent.remove("messages"),
                Some(json!([{"role":"user","content":"only this material"}]))
            );
            let mut expected = replay["expected"].clone();
            if let Some(value) = expected["temperature"].as_f64() {
                expected["temperature"] = json!(value);
                let actual = sent.get("temperature").and_then(Value::as_f64).unwrap();
                sent.insert("temperature".into(), json!(actual));
            }
            assert_eq!(request.body, expected, "{} {model} {effort} {temperature:?}", plugin.id);
        }
        for (model, rule) in &plugin.models {
            for effort in rule.by_effort.keys() {
                assert!(
                    seen.contains(&(model.as_str(), effort.as_str())),
                    "{} {model} {effort}",
                    plugin.id
                );
            }
        }
        assert!(plugin.check_model("unmapped-test-model").is_err());
        eprintln!(
            "{}: {} models, {} wire cases",
            plugin.id,
            plugin.models.len(),
            cases.len()
        );
    }

    #[test]
    fn shipped_adapter_replays() {
        let external = std::env::var_os("MYURI_ADAPTER_REPLAYS").map(PathBuf::from);
        let root = external.as_deref().unwrap_or(&roots().shipped);
        let bytes = fs::read(root.join("lock.json")).unwrap();
        if external.is_none() {
            assert_eq!(digest(&bytes), digest(include_bytes!("../../../../plugins/lock.json")),
                "the on-disk lock changed after compilation, rebuild against this snapshot");
        }
        let index: BTreeMap<String, Pin> = serde_json::from_slice(&bytes).unwrap();
        assert!(!index.is_empty());
        for (id, pin) in index {
            validate_id(&id).unwrap();
            validate_version(&pin.version).unwrap();
            let dir = root.join(&id).join(&pin.version);
            assert_eq!(pin.source, format!("myuri-plugins/plugins/{id}/{}", pin.version));
            let manifest = read_manifest(&dir.join("manifest.json")).unwrap();
            let replay = read_manifest(&dir.join("replay.json")).unwrap();
            assert_eq!(digest(&manifest), pin.sha256, "{id}");
            assert_eq!(digest(&replay), pin.replay, "{id}");
            let plugin = if external.is_some() {
                let manifest: Manifest = serde_json::from_slice(&manifest).unwrap();
                manifest.validate().unwrap();
                Arc::new(Adapter {
                    manifest,
                    source: Source::Local,
                    grant: String::new(),
                    sha256: pin.sha256,
                })
            } else {
                resolve(&id).unwrap()
            };
            assert_eq!(plugin.id, id);
            assert_eq!(plugin.version, pin.version);
            let case: Value = serde_json::from_slice(&replay).unwrap();
            let field = |name: &str| case[name].as_str().unwrap();
            let base = "https://replay.invalid/v1";
            if let Some(directory) = &plugin.discovery {
                let page = &case["directory"];
                let (names, next, complete) = directory.page(base, &page["reply"].to_string()).unwrap();
                assert_eq!(json!(names), page["names"], "{id} model IDs");
                assert_eq!(json!(next), page["next"], "{id} pagination");
                assert_eq!(json!(complete), page["complete"], "{id} completeness");
            }
            let example = plugin.example().unwrap();
            assert!(!example.is_empty());
            if let Some(expected) = case["controls"].as_array() {
                for term in expected {
                    assert!(example.contains(term.as_str().unwrap()), "{id} missing control {term}");
                }
            }
            if field("kind") == "chat" {
                replay_chat(&plugin, &case);
            }
            match field("kind") {
                "chat" => assert!(plugin.chat.is_some() && case["controls"].as_array().is_some_and(|v| !v.is_empty())),
                "vertex" => {
                    assert_eq!(plugin.vertex_base(field("address")).unwrap(), field("expect"));
                    assert!(
                        plugin
                            .vertex_base("https://example.invalid/v1/projects/p/locations/global")
                            .is_err()
                    );
                }
                "image" => {
                    let request = ImageRequest {
                        model: field("model"),
                        prompt: "测试",
                        size: None,
                        resolution: None,
                        quality: None,
                        format: None,
                        references: &[],
                    };
                    let ImageWire::Json(sent) = plugin.image_wire(base, "", &request).unwrap() else {
                        panic!("expected JSON")
                    };
                    assert_eq!(sent.url, format!("{base}{}", field("path")));
                    if !case["pending"].is_null() {
                        let Step::Wait { url, .. } =
                            plugin.image_reply(base, "", &case["pending"].to_string()).unwrap()
                        else {
                            panic!("missing poll")
                        };
                        assert_eq!(url, format!("{base}{}", field("query")));
                    }
                    assert_eq!(
                        plugin.image_reply(base, "", &case["reply"].to_string()).unwrap(),
                        Step::Done(vec![Picture::Base64(field("base64").into())])
                    );
                }
                "speech" => {
                    let opts = TtsOptions {
                        voice: "v1".into(),
                        ..Default::default()
                    };
                    let sent = plugin.tts_request(base, "", field("model"), "离线回放", &opts).unwrap();
                    assert_eq!(sent.url, format!("{base}{}", field("path")));
                    let (upload, _) = plugin.stt_upload(base, "", field("model"), b"sample").unwrap();
                    assert_eq!(upload.url, format!("{base}{}", field("upload")));
                    if let Some(job) = plugin.speech.as_ref().and_then(|s| s.job.as_ref()) {
                        assert_eq!(
                            plugin.start_transcription(field("model"), "record-1").unwrap()["file_id"],
                            case["job"]["file_id"]
                        );
                        assert!(job.complete(&case["job"].to_string()).unwrap());
                    }
                    assert_eq!(plugin.transcript(&case["reply"].to_string()).unwrap(), field("text"));
                }
                kind => panic!("unsupported replay {kind}"),
            }
        }
    }

    #[test]
    fn fail_closed_on_invalid_permissions_and_resource_paths() {
        assert!(relative("//outside.invalid/x").is_err());
        assert!(relative("/x/../private").is_err());
        assert!(resource_id(&json!({"id":"../private"}), "id").is_err());
        let original = resolve("soniox").unwrap();
        assert!(
            original
                .verify(&Choice {
                    disabled: true,
                    ..Default::default()
                })
                .is_err()
        );
        let mut source: Value =
            serde_json::from_slice(&read_manifest(&path("soniox", &Source::Bundled).unwrap()).unwrap()).unwrap();
        source["speech"]["alternate"]["target"] = json!("https://outside.invalid");
        assert!(serde_json::from_value::<Manifest>(source).unwrap().validate().is_err());
        assert!(
            original
                .verify(&Choice {
                    source: Source::Local,
                    ..Default::default()
                })
                .is_err()
        );
    }
}
