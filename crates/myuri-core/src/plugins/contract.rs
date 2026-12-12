use crate::config::{Api, Reasoning};
use crate::image::ImageSpec;
use crate::llm::url_encode;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub type Mapping = BTreeMap<String, Value>;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub schema: u32,
    pub id: String,
    pub name: String,
    pub version: String,
    pub auth: Auth,
    pub chat: Option<Api>,
    pub vertex: Option<Vertex>,
    pub discovery: Option<ModelDirectory>,
    pub image: Option<Image>,
    pub speech: Option<Speech>,
    #[serde(default)]
    pub examples: Examples,
    #[serde(default)]
    pub models: BTreeMap<String, Model>,
}
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Examples {
    pub chat: Option<String>,
    pub image: Option<String>,
    pub tts: Option<String>,
    pub asr: Option<String>,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Model {
    pub alias: Option<String>,
    pub efforts: Option<Vec<Reasoning>>,
    pub budget: Option<(u32, u32)>,
    pub context: Option<u32>,
    pub output: Option<u32>,
    pub temperature: Option<bool>,
    pub vision: Option<bool>,
    pub tool_call: Option<bool>,
    #[serde(default)]
    pub parameters: Mapping,
    /// Complete input vocabulary. Absence and an explicit "none" are distinct.
    #[serde(default)]
    pub by_effort: BTreeMap<String, Mapping>,
    pub temperature_range: Option<[f64; 2]>,
    pub temperature_zero: Option<f64>,
    pub temperature_allowed: Option<Vec<f64>>,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Vertex {
    pub root: String,
}

/// A directory uses a relative path and a token, never a server-provided
/// URL. Unknown pagination and limited visibility imply append-only updates.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelDirectory {
    pub path: String,
    pub list: Option<String>,
    pub id: Option<String>,
    pub next: Option<String>,
    pub cursor: Option<String>,
    #[serde(default)]
    pub authoritative: bool,
}

impl ModelDirectory {
    pub fn page(&self, base: &str, body: &str) -> Result<(Vec<String>, Option<String>, bool), String> {
        let document: Value = serde_json::from_str(body).map_err(|_| "渠道返回的模型目录不是 JSON")?;
        if let Some(reason) = crate::llm::error_message(&document) {
            return Err(reason);
        }
        let mut complete = self.authoritative;
        let names = match (&self.list, &self.id) {
            (Some(list), Some(id)) => {
                let rows = if list.is_empty() {
                    &document
                } else {
                    document.pointer(list).ok_or("模型列表位置与清单不一致")?
                };
                let rows = rows.as_array().ok_or("模型列表应为数组")?;
                rows.iter()
                    .filter_map(|item| {
                        let value = if id.is_empty() {
                            item.as_str()
                        } else {
                            item.pointer(id).and_then(Value::as_str)
                        };
                        if let Some(name) = value.filter(|s| !s.trim().is_empty() && !s.chars().any(char::is_control)) {
                            Some(name.to_string())
                        } else {
                            complete = false;
                            None
                        }
                    })
                    .collect()
            }
            (None, None) => crate::llm::parse_models(body)?,
            _ => return Err("目录字段必须同时声明 list 和 id".into()),
        };
        let mut next = None;
        if let (Some(pointer), Some(parameter)) = (&self.next, &self.cursor) {
            if let Some(token) = document.pointer(pointer).filter(|v| !v.is_null()) {
                if let Some(token) = token.as_str().filter(|v| v.len() <= 8192) {
                    if !token.is_empty() {
                        let separator = if self.path.contains('?') { '&' } else { '?' };
                        let path = format!("{}{separator}{parameter}={}", self.path, url_encode(token));
                        next = Some(endpoint(base, &path)?);
                    }
                } else {
                    complete = false;
                }
            }
        }
        if next.is_none()
            && (document["has_more"] == true
                || document["hasMore"] == true
                || ["next", "nextPageToken", "next_cursor", "nextCursor"]
                    .iter()
                    .any(|&name| document[name].as_str().is_some_and(|s| !s.is_empty())))
        {
            complete = false;
        }
        Ok((names, next, complete))
    }
}

pub fn endpoint(base: &str, path: &str) -> Result<String, String> {
    if !crate::config::valid_endpoint(base) {
        return Err("渠道地址无效".into());
    }
    let (root, query) = base
        .split_once('?')
        .map_or((base, None), |(root, query)| (root, Some(query)));
    let mut result = format!("{}{path}", root.trim_end_matches('/'));
    if let Some(query) = query.filter(|s| !s.is_empty()) {
        result.push(if path.contains('?') { '&' } else { '?' });
        result.push_str(query);
    }
    Ok(result)
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Auth {
    Bearer,
    GoogleKey,
    VoiceKey,
    GoogleService,
}
impl Auth {
    pub fn headers(self, key: &str) -> Vec<(String, String)> {
        let (name, value) = match self {
            Self::Bearer | Self::GoogleService => ("authorization", format!("Bearer {key}")),
            Self::GoogleKey => ("x-goog-api-key", key.to_string()),
            Self::VoiceKey => ("xi-api-key", key.to_string()),
        };
        vec![(name.into(), value), ("content-type".into(), "application/json".into())]
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Image {
    pub path: String,
    pub edit: Option<String>,
    pub multipart: Option<String>,
    pub body: Mapping,
    pub result: Option<String>,
    pub url_field: Option<String>,
    pub data_field: Option<String>,
    #[serde(default)]
    pub inline: bool,
    pub envelope: Option<String>,
    pub poll: Option<Poll>,
    pub spec: ImageSpec,
    #[serde(default)]
    pub variants: Vec<Variant>,
    pub catalog: Option<Api>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Variant {
    pub contains: Vec<String>,
    pub spec: Option<ImageSpec>,
    #[serde(default)]
    pub fields: Mapping,
    #[serde(default)]
    pub omit: Vec<String>,
}
impl Image {
    pub fn variant(&self, model: &str) -> Option<&Variant> {
        let name = model.to_ascii_lowercase();
        self.variants
            .iter()
            .find(|v| v.contains.iter().any(|s| name.contains(&s.to_ascii_lowercase())))
    }
    pub fn spec(&self, model: &str) -> &ImageSpec {
        self.variant(model).and_then(|v| v.spec.as_ref()).unwrap_or(&self.spec)
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Poll {
    pub poll: String,
    pub id: String,
    pub status: String,
    pub success: Vec<String>,
    pub failure: Vec<String>,
    pub interval_ms: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Job {
    pub start: String,
    pub body: Mapping,
    pub file_id: String,
    pub fetch: String,
    pub poll: String,
    pub id: String,
    pub status: String,
    pub success: Vec<String>,
    pub failure: Vec<String>,
    pub interval_ms: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Directory {
    pub path: String,
    pub list: String,
    pub id: String,
    pub enabled: Option<String>,
    #[serde(default)]
    pub recognition: Vec<String>,
    #[serde(default)]
    pub synthesis: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Alternate {
    pub when: Vec<String>,
    pub target: String,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Speech {
    pub tts: String,
    pub voice: String,
    pub speed: [f32; 2],
    #[serde(default)]
    pub language: bool,
    #[serde(default)]
    pub custom_voice: bool,
    #[serde(default)]
    pub formats: bool,
    pub default_format: Option<String>,
    pub alternate: Option<Alternate>,
    pub body: Mapping,
    pub upload: String,
    pub file: String,
    #[serde(default)]
    pub fields: Mapping,
    pub job: Option<Job>,
    pub voices: Option<Directory>,
    pub models: Option<Directory>,
    pub transcript: Vec<String>,
}

fn safe_field(field: &str) -> bool {
    !field.is_empty()
        && field.len() <= 128
        && field
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

pub fn model_path(name: &str) -> Result<String, String> {
    if name.split('/').any(|s| {
        s.is_empty() || s == "." || s == ".." || s.contains(['\\', '?', '#', '%']) || s.chars().any(char::is_control)
    }) {
        return Err("服务返回的模型或任务标识不是有效路径".into());
    }
    Ok(name.split('/').map(url_encode).collect::<Vec<_>>().join("/"))
}

pub fn relative(path: &str) -> Result<(), String> {
    if !path.starts_with('/')
        || path.starts_with("//")
        || path.contains(['\\', '#', '%', '@'])
        || path.chars().any(|c| c.is_control() || c.is_whitespace())
        || path
            .split('?')
            .next()
            .unwrap_or_default()
            .split('/')
            .any(|s| s == "." || s == "..")
    {
        return Err("适配只能使用当前服务的相对路径".into());
    }
    Ok(())
}

pub fn resource_id(value: &Value, field: &str) -> Result<String, String> {
    let id = value[field].as_str().ok_or("服务没有返回任务编号")?;
    if id.len() > 512 || id.contains('/') {
        return Err("服务返回的任务编号无效".into());
    }
    model_path(id)
}

pub fn set(body: &mut Value, path: &str, value: Value) -> Result<(), String> {
    let mut node = body;
    let mut parts = path.split('.').peekable();
    while let Some(field) = parts.next() {
        if !safe_field(field) {
            return Err("适配包含无效字段".into());
        }
        let obj = node.as_object_mut().ok_or("适配字段与上层字段类型冲突")?;
        if parts.peek().is_none() {
            obj.insert(field.to_owned(), value);
            return Ok(());
        }
        node = obj.entry(field).or_insert_with(|| json!({}));
    }
    Err("适配字段为空".into())
}

pub fn render(
    mapping: &Mapping,
    mut lookup: impl FnMut(&str) -> Result<Option<Value>, String>,
) -> Result<Value, String> {
    let mut body = json!({});
    for (name, template) in mapping {
        let value = match template.as_str().and_then(|s| s.strip_prefix('$')) {
            Some(token) => lookup(token)?,
            None => Some(template.clone()),
        };
        if let Some(v) = value {
            set(&mut body, name, v)?;
        }
    }
    Ok(body)
}

fn check_schema(mapping: &Mapping, tokens: &[&str]) -> Result<(), String> {
    if mapping.len() > 48 || mapping.keys().any(|k| k.split('.').count() > 5) {
        return Err("适配映射过大".into());
    }
    render(mapping, |token| {
        if !tokens.contains(&token) {
            return Err(format!("不认识适配变量 {token}"));
        }
        Ok(Some(Value::Null))
    })?;
    Ok(())
}

impl Manifest {
    pub fn validate(&self) -> Result<(), String> {
        if self.schema != 1
            || self.name.trim().is_empty()
            || self.name.len() > 128
            || self.name.chars().any(char::is_control)
        {
            return Err("不支持的适配版本或名称".into());
        }
        if self.image.is_none() && self.speech.is_none() && self.chat.is_none() {
            return Err("适配未声明任何能力".into());
        }
        if self.vertex.is_some() != (self.auth == Auth::GoogleService) {
            return Err("服务账号权限与端点声明不一致".into());
        }
        if let Some(v) = &self.vertex {
            relative(&v.root)?;
            if self.chat != Some(Api::Gemini)
                || self.speech.is_some()
                || !v.root.contains("{region}")
                || !v.root.contains("{project}")
            {
                return Err("服务账号只允许指定项目与区域的 Gemini 适配".into());
            }
        }
        if let Some(d) = &self.discovery {
            relative(&d.path)?;
            if d.list.is_some() != d.id.is_some()
                || d.next.is_some() != d.cursor.is_some()
                || d.cursor.as_deref().is_some_and(|s| !safe_field(s))
                || d.list
                    .iter()
                    .chain(d.id.iter())
                    .chain(d.next.iter())
                    .any(|s| !s.is_empty() && !s.starts_with('/'))
            {
                return Err("模型目录应使用 JSON Pointer 路径和完整的分页声明".into());
            }
        }
        for (id, model) in &self.models {
            if id.is_empty() || id.len() > 512 || id.chars().any(char::is_control) {
                return Err("适配中的模型 ID 无效".into());
            }
            model.validate_controls(self.chat)?;
            if model
                .budget
                .is_some_and(|(min, max)| min > max || max == 0 || model.efforts.is_some())
                || model
                    .efforts
                    .as_ref()
                    .is_some_and(|v| v.windows(2).any(|p| p[0] >= p[1]))
                || model.context == Some(0)
                || model.output == Some(0)
            {
                return Err("模型限制无效，思考强度需从低到高排列且不能同时指定预算".into());
            }
            if let Some(alias) = &model.alias {
                model_path(alias)?;
            }
            for (name, value) in &model.parameters {
                if name.split('.').count() > 4
                    || !name.split('.').all(safe_field)
                    || name.split('.').any(|k| {
                        matches!(
                            k,
                            "system"
                                | "messages"
                                | "input"
                                | "contents"
                                | "instructions"
                                | "stream"
                                | "model"
                                | "tools"
                                | "tool_choice"
                                | "store"
                                | "systemInstruction"
                                | "previous_response_id"
                                | "include"
                                | "conversation"
                                | "background"
                                | "metadata"
                                | "user"
                                | "safetySettings"
                        )
                    })
                    || value.is_object()
                    || value.is_array()
                    || value.is_null()
                {
                    return Err(format!("适配不能修改受保护字段 {name} 或设置复合参数"));
                }
            }
        }
        if let Some(i) = &self.image {
            relative(&i.path)?;
            if let Some(path) = &i.edit {
                relative(path)?;
            }
            if i.multipart.as_ref().is_some_and(|field| !safe_field(field)) || (!i.inline && i.result.is_none()) {
                return Err("生图上传或结果字段无效".into());
            }
            let vars = &[
                "model",
                "prompt",
                "pixels",
                "quality_or_default",
                "quality_allowed",
                "supported_format",
                "size",
                "quality",
                "format",
                "aspect",
                "parts",
                "resolution_or_default",
                "resolution_or_quality",
                "lower_resolution",
                "dimensions",
                "one_image",
                "many_images",
                "urls",
                "first_url",
            ];
            check_schema(&i.body, vars)?;
            for v in &i.variants {
                let mut body = i.body.clone();
                for name in &v.omit {
                    body.remove(name);
                }
                body.extend(v.fields.clone());
                check_schema(&body, vars)?;
            }
            for spec in std::iter::once(&i.spec).chain(i.variants.iter().filter_map(|v| v.spec.as_ref())) {
                if !spec.sizes.iter().any(|(size, _)| size == &spec.default_size)
                    || spec
                        .default_resolution
                        .as_ref()
                        .is_some_and(|d| !spec.resolutions.contains(d))
                    || spec.default_format.as_ref().is_some_and(|d| !spec.formats.contains(d))
                    || spec
                        .default_quality
                        .as_ref()
                        .is_some_and(|d| !spec.qualities.iter().any(|(v, _)| v == d))
                    || spec.max_references == Some(0)
                {
                    return Err("生图默认值不在可选范围内".into());
                }
            }
            if let Some(p) = &i.poll {
                relative(&p.poll)?;
                if !p.poll.contains("{id}") || !(250..=30000).contains(&p.interval_ms) || p.success.is_empty() {
                    return Err("任务轮询配置无效".into());
                }
            }
        }
        if let Some(s) = &self.speech {
            if let Some(format) = &s.default_format {
                if !s.formats {
                    return Err("不能给固定音频格式设置可选项".into());
                }
                crate::speech::validate_elevenlabs_format(format)?;
            }
            relative(&s.tts)?;
            relative(&s.upload)?;
            if !safe_field(&s.file)
                || s.speed[0] <= 0.0
                || s.speed[1] < s.speed[0]
                || s.speed[1] > 10.0
                || s.transcript.is_empty()
            {
                return Err("语音参数范围无效".into());
            }
            check_schema(
                &s.body,
                &[
                    "voice",
                    "text",
                    "model",
                    "speed",
                    "language",
                    "detected",
                    "stability",
                    "style",
                    "similarity",
                ],
            )?;
            check_schema(&s.fields, &["model"])?;
            if !s.fields.keys().all(|name| safe_field(name)) {
                return Err("上传字段名无效".into());
            }
            for dir in s.voices.iter().chain(s.models.iter()) {
                relative(&dir.path)?;
            }
            if let Some(a) = &s.alternate {
                // Cross-origin credential transfer is a host policy, not a permission a local manifest can invent.
                if !super::BUNDLE
                    .get(&self.id)
                    .and_then(|p| p.alternate.as_ref())
                    .is_some_and(|grant| grant.target == a.target && a.when.iter().all(|v| grant.when.contains(v)))
                {
                    return Err("未授予跨域语音权限".into());
                }
            }
            if let Some(job) = &s.job {
                relative(&job.start)?;
                relative(&job.fetch)?;
                relative(&job.poll)?;
                if !job.poll.contains("{id}")
                    || !job.fetch.contains("{id}")
                    || !(250..=30000).contains(&job.interval_ms)
                    || job.success.is_empty()
                    || s.upload.contains('?')
                    || job.start.contains('?')
                {
                    return Err("异步转写任务配置无效".into());
                }
                check_schema(&job.body, &["model", "file"])?;
            }
        }
        Ok(())
    }

    pub fn permissions(&self) -> String {
        let mut lines = vec![format!("认证 {:?} · 限已配置的渠道地址", self.auth)];
        if let Some(d) = &self.discovery {
            lines.push(format!("模型目录 · GET {}", d.path));
        }
        if let Some(api) = self.chat {
            lines.push(format!("对话 {api:?} · 仅调整本次请求参数"));
            for (model, rule) in &self.models {
                if let Some(alias) = &rule.alias {
                    lines.push(format!("上游型号 · {model} → {alias}"));
                }
            }
        }
        if let Some(v) = &self.vertex {
            lines.push(format!("服务账号 · {}", v.root));
        }
        if let Some(i) = &self.image {
            lines.push(format!("生图 · POST {}", i.path));
            if let Some(path) = &i.edit {
                lines.push(format!("编辑参考图 · POST {path}"));
            }
            if let Some(p) = &i.poll {
                lines.push(format!("查询进度 · GET {}", p.poll));
            }
        }
        if let Some(s) = &self.speech {
            lines.push(format!("语音合成与识别 · POST {} 和 {}", s.tts, s.upload));
            if let Some(a) = &s.alternate {
                lines.push(format!("官方合成地址 · {:?} → {}", a.when, a.target));
            }
            for dir in s.voices.iter().chain(s.models.iter()) {
                lines.push(format!("读取目录 · GET {}", dir.path));
            }
            if let Some(job) = &s.job {
                lines.push(format!(
                    "POST {} · GET {} 和 {} · DELETE 本次录音与任务",
                    job.start, job.poll, job.fetch
                ));
            }
        }
        lines.join("\n")
    }
}
