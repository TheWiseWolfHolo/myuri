//! Picture generation. Every service has its own request and reply; this
//! module turns one description of what is wanted into each of them, and
//! reads the replies back into pictures or a task to wait for.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use chacha20poly1305::aead::OsRng;
use chacha20poly1305::aead::rand_core::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::llm::HttpRequest;

/// Which service's picture API a provider speaks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageApi {
    /// `POST /images/generations` as OpenAI defines it.
    #[default]
    Openai,
    /// xAI: the same path, with aspect ratio and resolution instead of size.
    Xai,
    /// Google's `generateContent` method.
    Gemini,
    /// EvoLink: a task is created, then asked about until it is done.
    Evolink,
    /// WaveSpeed: one address per model, then a prediction to ask about.
    Wavespeed,
}

impl ImageApi {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Openai => "openai",
            Self::Xai => "xai",
            Self::Gemini => "gemini",
            Self::Evolink => "evolink",
            Self::Wavespeed => "wavespeed",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReferenceImage {
    pub mime: String,
    pub bytes: Vec<u8>,
}

impl ReferenceImage {
    pub fn from_bytes(bytes: Vec<u8>) -> Option<Self> {
        let mime = match extension(&bytes) {
            "png" => "image/png",
            "jpg" => "image/jpeg",
            "webp" => "image/webp",
            "gif" => "image/gif",
            "bmp" => "image/bmp",
            "svg" => "image/svg+xml",
            _ => return None,
        };
        Some(Self {
            mime: mime.into(),
            bytes,
        })
    }

    fn data_url(&self) -> String {
        format!("data:{};base64,{}", self.mime, STANDARD.encode(&self.bytes))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ImageSpec {
    pub sizes: Vec<(String, String)>,
    pub default_size: String,
    pub resolutions: Vec<String>,
    pub default_resolution: Option<String>,
    pub qualities: Vec<(String, String)>,
    pub default_quality: Option<String>,
    pub formats: Vec<String>,
    pub default_format: Option<String>,
    pub supports_edit: bool,
    pub max_references: Option<usize>,
}

impl ImageSpec {
    pub fn for_model(api: ImageApi, model: &str) -> Self {
        Self::for_plugin(api, model, None)
    }
    /// An unavailable adapter exposes no controls. Submission always resolves
    /// it again and reports the exact problem before reading a credential.
    pub fn for_plugin(api: ImageApi, model: &str, id: Option<&str>) -> Self {
        crate::plugins::for_display(id.unwrap_or(api.as_str()))
            .and_then(|plugin| plugin.image.as_ref().map(|image| image.spec(model).clone()))
            .unwrap_or_default()
    }
}

pub struct ImageRequest<'a> {
    pub model: &'a str,
    pub prompt: &'a str,
    /// An aspect ratio such as `16:9`, or pixels such as `1536x1024`.
    pub size: Option<&'a str>,
    /// Model-specific resolution tier, such as `2K`.
    pub resolution: Option<&'a str>,
    /// `low`, `medium`, `high` and whatever else the model takes.
    pub quality: Option<&'a str>,
    /// `png`, `jpeg`, `webp`, and for models that can, `gif` or `svg`.
    pub format: Option<&'a str>,
    pub references: &'a [ReferenceImage],
}

pub enum ImageWire {
    Json(HttpRequest),
    Multipart {
        url: String,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    },
}

/// A picture as a service hands it over.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Picture {
    Base64(String),
    Url(String),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    Done(Vec<Picture>),
    /// Not ready: ask again at this address.
    Wait {
        url: String,
        headers: Vec<(String, String)>,
    },
}

pub(crate) struct Upload<'a> {
    pub field: &'a str,
    pub filename: &'a str,
    pub mime: &'a str,
    pub bytes: &'a [u8],
}

pub(crate) fn multipart(fields: &[(&str, &str)], files: &[Upload<'_>]) -> (Vec<u8>, String) {
    let boundary = format!("myuri-{:016x}{:016x}", OsRng.next_u64(), OsRng.next_u64());
    let mut body = Vec::new();
    for (name, value) in fields {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
            .as_bytes(),
        );
    }
    for file in files {
        let Upload {
            field,
            filename,
            mime,
            bytes,
        } = file;
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{field}\"; filename=\"{filename}\"\r\nContent-Type: {mime}\r\n\r\n").as_bytes(),
        );
        body.extend_from_slice(bytes);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    (body, boundary)
}

/// Pick the nearest declared pixel shape for a ratio; preserve explicit pixels.
fn pixels<'a>(input: &'a str, spec: &'a ImageSpec) -> &'a str {
    let Some((w, h)) = input
        .split_once(':')
        .and_then(|(w, h)| Some((w.parse::<f32>().ok()?, h.parse::<f32>().ok()?)))
    else {
        return input;
    };
    let shape = |w: f32, h: f32| {
        if w > h * 1.1 {
            1
        } else if h > w * 1.1 {
            -1
        } else {
            0
        }
    };
    spec.sizes
        .iter()
        .find_map(|(value, _)| {
            let (x, y) = value.split_once('x')?;
            (shape(x.parse().ok()?, y.parse().ok()?) == shape(w, h)).then_some(value.as_str())
        })
        .unwrap_or(&spec.default_size)
}

impl crate::plugins::Adapter {
    pub fn image_wire(
        &self,
        base_url: &str,
        key: &str,
        request: &ImageRequest,
    ) -> Result<ImageWire, String> {
        use crate::plugins::{model_path, render};
        let i = self.image.as_ref().ok_or("适配不支持生图")?;
        let spec = i.spec(request.model);
        let refs = request.references;
        if !refs.is_empty() && !spec.supports_edit {
            return Err("这个模型不支持参考图".into());
        }
        if let Some(limit) = spec.max_references
            && refs.len() > limit
        {
            return Err(format!("最多使用 {limit} 张参考图，请先移除多余的图片"));
        }
        let model = self
            .models
            .get(request.model)
            .and_then(|m| m.alias.as_deref())
            .unwrap_or(request.model);
        let path = if refs.is_empty() {
            &i.path
        } else {
            i.edit.as_ref().unwrap_or(&i.path)
        };
        let path = path.replace(
            "{model}",
            &model_path(model.strip_prefix("models/").unwrap_or(model))?,
        );
        let url = crate::plugins::endpoint(base_url, &path)?;
        let mut fields = i.body.clone();
        if let Some(variant) = i.variant(request.model) {
            for field in &variant.omit {
                fields.remove(field);
            }
            fields.extend(variant.fields.clone());
        }
        let non_auto = |v: &&str| !v.is_empty() && *v != "auto";
        let resolution = request.resolution.filter(non_auto);
        let size = request.size.filter(non_auto);
        let quality = request.quality.filter(non_auto);
        let allowed = |v: &&str| spec.qualities.iter().any(|(q, _)| q == *v);
        let image = |pic: &ReferenceImage| json!({"url":pic.data_url(),"type":"image_url"});
        let body = render(&fields, |token| {
            let scalar = match token {
                "prompt" => Some(request.prompt),
                "model" => Some(model),
                "pixels" => {
                    let value = request
                        .size
                        .filter(|s| !s.is_empty())
                        .map(|s| pixels(s, spec));
                    value
                        .filter(|v| spec.supports_edit || spec.sizes.iter().any(|(s, _)| s == *v))
                        .or(Some(&spec.default_size))
                }
                "quality_or_default" => request
                    .quality
                    .filter(|s| !s.is_empty() && (spec.supports_edit || allowed(s)))
                    .or(spec.default_quality.as_deref()),
                "quality_allowed" => quality.filter(allowed),
                "supported_format" => request
                    .format
                    .filter(|v| !v.is_empty() && !spec.formats.is_empty()),
                "size" => size,
                "quality" => quality,
                "format" => request.format.filter(non_auto),
                "aspect" => size.filter(|s| s.contains(':')),
                "resolution_or_default" => resolution.or(spec.default_resolution.as_deref()),
                "resolution_or_quality" => resolution.or(quality),
                "lower_resolution" => {
                    return Ok(resolution.map(|s| Value::String(s.to_ascii_lowercase())));
                }
                "dimensions" => {
                    return Ok(size
                        .filter(|s| s.contains('x'))
                        .map(|s| Value::String(s.replace('x', "*"))));
                }
                "one_image" => return Ok((refs.len() == 1).then(|| image(&refs[0]))),
                "many_images" => {
                    return Ok(
                        (refs.len() > 1).then(|| Value::Array(refs.iter().map(image).collect()))
                    );
                }
                "first_url" => return Ok(refs.first().map(|img| Value::String(img.data_url()))),
                "urls" => {
                    return Ok((!refs.is_empty()).then(|| {
                        Value::Array(refs.iter().map(|p| Value::String(p.data_url())).collect())
                    }));
                }
                "parts" => {
                    let mut parts:Vec<_>=refs.iter().map(|img| json!({"inlineData":{"mimeType":img.mime,"data":STANDARD.encode(&img.bytes)}})).collect();
                    parts.push(json!({"text":request.prompt}));
                    return Ok(Some(json!([{"role":"user","parts":parts}])));
                }
                _ => return Err(format!("不支持的图像字段 {token}")),
            };
            Ok(scalar.map(|s| Value::String(s.to_string())))
        })?;
        let mut headers = self.auth.headers(key);
        if let Some(field) = i.multipart.as_ref().filter(|_| !refs.is_empty()) {
            let field = if refs.len() > 1 {
                format!("{field}[]")
            } else {
                field.to_string()
            };
            let names: Vec<_> = refs
                .iter()
                .enumerate()
                .map(|(index, p)| {
                    let ext = match extension(&p.bytes) {
                        "" => "bin",
                        ext => ext,
                    };
                    format!("reference-{}.{ext}", index + 1)
                })
                .collect();
            let files: Vec<_> = refs
                .iter()
                .zip(&names)
                .map(|(pic, name)| Upload {
                    field: &field,
                    filename: name,
                    mime: if pic.mime.starts_with("image/")
                        && pic
                            .mime
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"/+-.".contains(&b))
                    {
                        &pic.mime
                    } else {
                        "application/octet-stream"
                    },
                    bytes: &pic.bytes,
                })
                .collect();
            let fields = body
                .as_object()
                .ok_or("生图参数无效")?
                .iter()
                .filter_map(|(k, v)| v.as_str().map(|v| (k.as_str(), v)))
                .collect::<Vec<_>>();
            let (body, boundary) = multipart(&fields, &files);
            headers[1].1 = format!("multipart/form-data; boundary={boundary}");
            Ok(ImageWire::Multipart { url, headers, body })
        } else {
            Ok(ImageWire::Json(HttpRequest { url, headers, body }))
        }
    }

    pub fn image_reply(&self, base_url: &str, key: &str, body: &str) -> Result<Step, String> {
        let image = self.image.as_ref().ok_or("适配不支持生图")?;
        let value: Value = serde_json::from_str(body).map_err(|_| "生图服务返回的不是 JSON")?;
        let data = image
            .envelope
            .as_deref()
            .and_then(|s| value.get(s))
            .filter(|v| v.is_object())
            .unwrap_or(&value);
        let failure = |v: &Value| {
            v["error"]["message"]
                .as_str()
                .or(v["error"].as_str())
                .or(v["message"].as_str())
                .map(str::to_string)
        };
        if let Some(p) = &image.poll {
            let status = data[&p.status]
                .as_str()
                .ok_or_else(|| failure(&value).unwrap_or("服务未返回任务状态".into()))?;
            if p.failure.iter().any(|s| s == status) {
                return Err(failure(data)
                    .or_else(|| failure(&value))
                    .unwrap_or_else(|| "生图任务失败".into()));
            }
            if !p.success.iter().any(|s| s == status) {
                let id = crate::plugins::resource_id(data, &p.id)?;
                return Ok(Step::Wait {
                    url: crate::plugins::endpoint(base_url, &p.poll.replace("{id}", &id))?,
                    headers: self.auth.headers(key),
                });
            }
        }
        let pictures = if image.inline {
            let mut found = Vec::new();
            inline_pictures(data, &mut found);
            found
        } else {
            let field = image.result.as_deref().ok_or("缺少生图结果字段")?;
            let list = if field.starts_with('/') {
                data.pointer(field).unwrap_or(&Value::Null)
            } else {
                &data[field]
            };
            entries(
                list,
                image.url_field.as_deref().unwrap_or("url"),
                image.data_field.as_deref().unwrap_or("b64_json"),
            )
        };
        if pictures.is_empty() {
            Err(failure(data)
                .or_else(|| failure(&value))
                .unwrap_or_else(|| "生图服务没有返回图片".into()))
        } else {
            Ok(Step::Done(pictures))
        }
    }
}

pub fn read(api: ImageApi, base_url: &str, key: &str, body: &str) -> Result<Step, String> {
    crate::plugins::resolve(api.as_str())?.image_reply(base_url, key, body)
}

/// Pictures in a list whose items are links, or objects holding a link or
/// base64 data.
fn entries(list: &Value, url: &str, data: &str) -> Vec<Picture> {
    let one = |item: &Value| {
        let link = item.as_str().or(item[url].as_str());
        match item[data].as_str() {
            Some(data) => Some(Picture::Base64(data.to_string())),
            None => link.map(|link| Picture::Url(link.to_string())),
        }
    };
    list.as_array()
        .into_iter()
        .flatten()
        .filter_map(one)
        .collect()
}

/// Read the inline image parts from generateContent and older Interactions replies.
fn inline_pictures(value: &Value, found: &mut Vec<Picture>) {
    match value {
        Value::Object(map) => {
            if map.get("thought") == Some(&Value::Bool(true)) {
                return;
            }
            if let Some(inline) = map.get("inlineData").or_else(|| map.get("inline_data")) {
                let mime = inline
                    .get("mimeType")
                    .or_else(|| inline.get("mime_type"))
                    .and_then(Value::as_str);
                let is_image =
                    mime.is_none_or(|mime| mime.to_ascii_lowercase().starts_with("image/"));
                if is_image
                    && let Some(data) = inline["data"].as_str().filter(|data| !data.is_empty())
                {
                    found.push(Picture::Base64(data.to_string()));
                }
            }
            if let (Some("image"), Some(data)) = (
                map.get("type").and_then(Value::as_str),
                map.get("data")
                    .and_then(Value::as_str)
                    .filter(|data| !data.is_empty()),
            ) {
                found.push(Picture::Base64(data.to_string()));
            }
            map.values().for_each(|inner| inline_pictures(inner, found));
        }
        Value::Array(items) => items.iter().for_each(|inner| inline_pictures(inner, found)),
        _ => {}
    }
}

/// The file extension for recognizable picture bytes, or empty if unknown.
pub fn extension(bytes: &[u8]) -> &'static str {
    match bytes {
        [0x89, b'P', b'N', b'G', ..] => "png",
        [0xFF, 0xD8, ..] => "jpg",
        [b'G', b'I', b'F', ..] => "gif",
        [b'B', b'M', ..] => "bmp",
        [
            b'R',
            b'I',
            b'F',
            b'F',
            _,
            _,
            _,
            _,
            b'W',
            b'E',
            b'B',
            b'P',
            ..,
        ] => "webp",
        _ if svg_root(bytes) => "svg",
        _ => "",
    }
}

fn svg_root(bytes: &[u8]) -> bool {
    let mut start = bytes
        .strip_prefix(b"\xef\xbb\xbf")
        .unwrap_or(bytes)
        .trim_ascii_start();
    if start.starts_with(b"<?xml") {
        let Some(index) = start.windows(2).position(|part| part == b"?>") else {
            return false;
        };
        start = start[index + 2..].trim_ascii_start();
    }
    start
        .strip_prefix(b"<svg")
        .and_then(|rest| rest.first())
        .is_some_and(|byte| byte.is_ascii_whitespace() || matches!(byte, b'>' | b'/'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_wire(api: ImageApi, base: &str, key: &str, request: &ImageRequest) -> ImageWire {
        crate::plugins::resolve(api.as_str())
            .unwrap()
            .image_wire(base, key, request)
            .unwrap()
    }

    fn build(api: ImageApi, base: &str, key: &str, request: &ImageRequest) -> HttpRequest {
        match build_wire(api, base, key, request) {
            ImageWire::Json(http) => http,
            _ => panic!("expected a JSON request"),
        }
    }
    fn openai_size(size: &str, legacy: bool) -> String {
        let spec = ImageSpec::for_model(ImageApi::Openai, if legacy { "dall-e-3" } else { "m" });
        pixels(size, &spec).to_string()
    }

    fn request<'a>() -> ImageRequest<'a> {
        ImageRequest {
            model: "m",
            prompt: "a fox",
            size: Some("16:9"),
            resolution: None,
            quality: Some("high"),
            format: Some("webp"),
            references: &[],
        }
    }

    #[test]
    fn each_service_gets_its_own_request() {
        let openai = build(ImageApi::Openai, "https://o.test/v1/", "k", &request());
        assert_eq!(openai.url, "https://o.test/v1/images/generations");
        assert_eq!(
            openai.body,
            json!({ "model": "m", "prompt": "a fox", "size": "1536x1024", "quality": "high", "output_format": "webp", "n": 1 })
        );
        let xai = build(ImageApi::Xai, "https://x.test/v1", "k", &request());
        assert_eq!(
            xai.body,
            json!({ "model": "m", "prompt": "a fox", "aspect_ratio": "16:9", "response_format": "b64_json" })
        );
        let gemini = build(ImageApi::Gemini, "https://g.test/v1beta", "k", &request());
        assert_eq!(gemini.url, "https://g.test/v1beta/models/m:generateContent");
        assert_eq!(
            gemini.body["generationConfig"]["imageConfig"],
            json!({ "imageSize": "1K", "aspectRatio": "16:9" })
        );
        assert_eq!(gemini.body["contents"][0]["parts"][0]["text"], "a fox");
        let wave = build(
            ImageApi::Wavespeed,
            "https://w.test/api/v3",
            "k",
            &request(),
        );
        assert_eq!(wave.url, "https://w.test/api/v3/m");
        assert_eq!(
            wave.body,
            json!({ "prompt": "a fox", "aspect_ratio": "16:9", "output_format": "webp" })
        );
        let plain = ImageRequest {
            size: Some("auto"),
            quality: None,
            format: None,
            ..request()
        };
        assert_eq!(
            build(ImageApi::Evolink, "https://e.test/v1", "k", &plain).body,
            json!({ "model": "m", "prompt": "a fox", "n": 1 })
        );
        assert_eq!(openai_size("9:16", false), "1024x1536");
        assert_eq!(openai_size("1:1", false), "1024x1024");
        assert_eq!(openai_size("1536x864", false), "1536x864");
    }

    #[test]
    fn openai_defaults_follow_the_model() {
        let request = ImageRequest {
            size: None,
            quality: None,
            format: Some("webp"),
            ..request()
        };
        let current = build(ImageApi::Openai, "https://o.test/v1", "k", &request);
        assert_eq!(current.body["size"], "1024x1024");
        assert_eq!(current.body["quality"], "medium");
        assert_eq!(current.body["output_format"], "webp");

        let legacy = ImageRequest {
            model: "prefix/DALL-E-3",
            size: Some("16:9"),
            ..request
        };
        assert!(!ImageSpec::for_model(ImageApi::Openai, legacy.model).supports_edit);
        let legacy = build(ImageApi::Openai, "https://o.test/v1", "k", &legacy);
        assert_eq!(legacy.body["size"], "1792x1024");
        assert_eq!(legacy.body["quality"], "standard");
        assert!(legacy.body.get("output_format").is_none());
    }

    #[test]
    fn openai_edits_upload_reference_files() {
        let png = ReferenceImage::from_bytes(vec![0x89, b'P', b'N', b'G', 0]).unwrap();
        let jpg = ReferenceImage::from_bytes(vec![0xFF, 0xD8, 0xFF]).unwrap();
        let expected = [
            ("image", "reference-1.png", "image/png"),
            ("image[]", "reference-2.jpg", "image/jpeg"),
        ];
        let images = [png, jpg];
        for (index, (field, filename, mime)) in expected.into_iter().enumerate() {
            let request = ImageRequest {
                references: &images[..=index],
                quality: None,
                ..request()
            };
            let ImageWire::Multipart { url, headers, body } =
                build_wire(ImageApi::Openai, "https://o.test/v1/", "k", &request)
            else {
                panic!("expected multipart")
            };
            assert_eq!(url, "https://o.test/v1/images/edits");
            let boundary = headers[1]
                .1
                .strip_prefix("multipart/form-data; boundary=")
                .unwrap();
            let text = String::from_utf8_lossy(&body);
            assert!(text.starts_with(&format!("--{boundary}\r\n")));
            assert!(text.ends_with(&format!("--{boundary}--\r\n")));
            assert!(text.contains("name=\"quality\"\r\n\r\nmedium\r\n"));
            assert!(text.contains(&format!(
                "name=\"{field}\"; filename=\"{filename}\"\r\nContent-Type: {mime}\r\n"
            )));
            assert!(
                body.windows(images[index].bytes.len())
                    .any(|part| part == images[index].bytes)
            );
        }
    }

    #[test]
    fn edits_carry_the_reference_and_options_in_each_json_dialect() {
        let references = [ReferenceImage {
            mime: "image/png".into(),
            bytes: vec![1, 2, 3],
        }];
        let request = ImageRequest {
            model: "nano-banana",
            resolution: Some("4K"),
            size: Some("auto"),
            references: &references,
            ..request()
        };
        let gemini = build(ImageApi::Gemini, "https://g.test/v1beta/", "k", &request);
        assert_eq!(
            gemini.body["generationConfig"]["imageConfig"],
            json!({ "imageSize": "4K" })
        );
        assert_eq!(
            gemini.body["contents"][0]["parts"],
            json!([
                { "inlineData": { "mimeType": "image/png", "data": "AQID" } }, { "text": "a fox" }
            ])
        );
        let xai = build(ImageApi::Xai, "https://x.test/v1", "k", &request);
        let url = "data:image/png;base64,AQID";
        assert_eq!(xai.url, "https://x.test/v1/images/edits");
        assert_eq!(xai.body["image"]["url"], url);
        let evo = build(ImageApi::Evolink, "https://e.test/v1", "k", &request);
        assert_eq!(evo.body["image_urls"], json!([url]));
        assert_eq!(evo.body["quality"], "4K");
        let wave = build(ImageApi::Wavespeed, "https://w.test/v1", "k", &request);
        assert_eq!(wave.body["images"], json!([url]));
        assert_eq!(wave.body["image"], url);
        assert_eq!(wave.body["resolution"], "4k");
    }

    #[test]
    fn replies_are_read() {
        let read = |api, body: &str| super::read(api, "https://s.test/v1", "k", body);
        assert_eq!(
            read(
                ImageApi::Openai,
                r#"{"data":[{"b64_json":"QUJD"},{"url":"https://p.test/a.png"}]}"#
            ),
            Ok(Step::Done(vec![
                Picture::Base64("QUJD".into()),
                Picture::Url("https://p.test/a.png".into())
            ]))
        );
        assert_eq!(
            read(ImageApi::Openai, r#"{"error":{"message":"blocked"}}"#),
            Err("blocked".into())
        );
        assert!(read(ImageApi::Openai, r#"{"data":[]}"#).is_err());
        assert_eq!(
            read(
                ImageApi::Gemini,
                r#"{"outputs":[{"type":"text","text":"hi"},{"content":[{"type":"image","data":"QQ=="}]}]}"#
            ),
            Ok(Step::Done(vec![Picture::Base64("QQ==".into())]))
        );
        assert_eq!(
            read(
                ImageApi::Gemini,
                r#"{"candidates":[{"content":{"parts":[{"text":"hi"},{"inlineData":{"mimeType":"image/png","data":"QUJD"}}]}}]}"#
            ),
            Ok(Step::Done(vec![Picture::Base64("QUJD".into())]))
        );
        let waiting = read(ImageApi::Evolink, r#"{"id":"t1","status":"processing"}"#).unwrap();
        assert!(
            matches!(waiting, Step::Wait { ref url, .. } if url == "https://s.test/v1/tasks/t1")
        );
        assert_eq!(
            read(
                ImageApi::Evolink,
                r#"{"status":"completed","results":["https://p.test/b.png"]}"#
            ),
            Ok(Step::Done(vec![Picture::Url(
                "https://p.test/b.png".into()
            )]))
        );
        assert_eq!(
            read(
                ImageApi::Evolink,
                r#"{"status":"failed","error":{"message":"no credit"}}"#
            ),
            Err("no credit".into())
        );
        let waiting = read(
            ImageApi::Wavespeed,
            r#"{"code":200,"data":{"id":"p9","status":"created"}}"#,
        )
        .unwrap();
        assert!(
            matches!(waiting, Step::Wait { ref url, .. } if url == "https://s.test/v1/predictions/p9/result")
        );
        assert_eq!(
            read(
                ImageApi::Wavespeed,
                r#"{"data":{"status":"completed","outputs":["https://p.test/c.webp"]}}"#
            ),
            Ok(Step::Done(vec![Picture::Url(
                "https://p.test/c.webp".into()
            )]))
        );
        assert!(read(ImageApi::Wavespeed, "<html>").is_err());
        for status in ["cancelled", "canceled", "expired", "error"] {
            let result = json!({ "status": status, "id": "task", "error": "terminated" });
            assert_eq!(
                read(ImageApi::Evolink, &result.to_string()),
                Err("terminated".into())
            );
            assert_eq!(
                read(ImageApi::Wavespeed, &json!({ "data": result }).to_string()),
                Err("terminated".into())
            );
        }
    }

    #[test]
    fn extensions_come_from_the_bytes() {
        assert_eq!(extension(&[0x89, b'P', b'N', b'G', 1]), "png");
        assert_eq!(extension(&[0xFF, 0xD8, 0xFF]), "jpg");
        assert_eq!(extension(b"GIF89a"), "gif");
        assert_eq!(extension(b"RIFF\0\0\0\0WEBPVP8 "), "webp");
        assert_eq!(extension(b"  <svg xmlns"), "svg");
        assert_eq!(extension(b"<?xml version=\"1.0\"?>\n<svg/>"), "svg");
        assert_eq!(extension(b"<html><svg/></html>"), "");
        assert!(ReferenceImage::from_bytes(b"<html>Bad Gateway</html>".to_vec()).is_none());
    }

    #[test]
    fn edge_cases_for_gemini_xai_dalle3_and_auto_prompt() {
        let refs = [
            ReferenceImage {
                mime: "image/png".into(),
                bytes: vec![1, 2, 3],
            },
            ReferenceImage {
                mime: "image/jpeg".into(),
                bytes: vec![4, 5, 6],
            },
        ];
        // xAI multi-reference uses `images` with `type: image_url`.
        let xai_multi = build(
            ImageApi::Xai,
            "https://x.test/v1",
            "k",
            &ImageRequest {
                prompt: "auto",
                references: &refs,
                ..request()
            },
        );
        assert_eq!(xai_multi.url, "https://x.test/v1/images/edits");
        assert_eq!(xai_multi.body["prompt"], "auto");
        assert_eq!(xai_multi.body["images"][0]["type"], "image_url");
        assert_eq!(
            xai_multi.body["images"][1]["url"],
            "data:image/jpeg;base64,BAUG"
        );

        // Gemini 2.5 Flash Image omits imageSize; Gemini thought drafts are skipped.
        let g25 = build(
            ImageApi::Gemini,
            "https://g.test/v1beta",
            "k",
            &ImageRequest {
                model: "gemini-2.5-flash-image",
                size: Some("16:9"),
                resolution: Some("2K"),
                ..request()
            },
        );
        assert!(
            g25.body["generationConfig"]["imageConfig"]
                .get("imageSize")
                .is_none()
        );
        assert_eq!(
            g25.body["generationConfig"]["imageConfig"]["aspectRatio"],
            "16:9"
        );

        let reply = r#"{"candidates":[{"content":{"parts":[
            {"thought":true,"inlineData":{"mimeType":"image/png","data":"RFJBRlQ="}},
            {"inlineData":{"mimeType":"audio/wav","data":"QVVESU8="}},
            {"inlineData":{"mimeType":"image/png","data":""}},
            {"inlineData":{"mimeType":"image/png","data":"RklOQUw="}}
        ]}}]}"#;
        assert_eq!(
            super::read(ImageApi::Gemini, "https://g.test/v1beta", "k", reply),
            Ok(Step::Done(vec![Picture::Base64("RklOQUw=".into())]))
        );

        // DALL-E 3 coerces invalid size/quality back to valid defaults.
        let dalle = build(
            ImageApi::Openai,
            "https://o.test/v1",
            "k",
            &ImageRequest {
                model: "dall-e-3",
                size: Some("auto"),
                quality: Some("high"),
                ..request()
            },
        );
        assert_eq!(dalle.body["size"], "1024x1024");
        assert_eq!(dalle.body["quality"], "standard");
    }
}
