//! Speech requests: text to speech and speech to text for the providers the
//! configuration names. Pure building and parsing; the network lives in the
//! application crate.

use serde_json::{Value, json};

use crate::image::{self, Upload};
use crate::llm::{HttpRequest, url_encode};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TtsOptions {
    pub voice: String,
    pub stability: Option<f32>,
    pub similarity_boost: Option<f32>,
    pub style: Option<f32>,
    pub speed: Option<f32>,
    pub language: String,
    pub output_format: String,
}

/// A voice listing entry: what the API calls it and what we send it as.
#[derive(Clone, Debug, PartialEq)]
pub struct Voice {
    pub id: String,
    pub name: String,
}

/// The audio the services answer with.
#[derive(Clone, Debug, PartialEq)]
pub enum Audio {
    /// A complete WAV file already.
    Wav(Vec<u8>),
    /// Signed 16-bit little-endian mono PCM at `rate` Hz; wrap before playing.
    Pcm {
        rate: u32,
        bytes: Vec<u8>,
    },
    Mp3(Vec<u8>),
}

/// Wrap raw s16le mono PCM in a minimal WAV header.
pub fn wav(rate: u32, pcm: &[u8]) -> Vec<u8> {
    let data = pcm.len() as u32;
    let mut out = Vec::with_capacity(44 + pcm.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes()); // PCM header size
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM format
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * 2).to_le_bytes()); // byte rate
    out.extend_from_slice(&2u16.to_le_bytes()); // block align
    out.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data.to_le_bytes());
    out.extend_from_slice(pcm);
    out
}

/// A multipart/form-data body of simple text fields and one file.
pub fn multipart(fields: &[(&str, &str)], file: (&str, &str, &[u8])) -> (Vec<u8>, String) {
    let (field, filename, bytes) = file;
    image::multipart(
        fields,
        &[Upload {
            field,
            filename,
            mime: "audio/wav",
            bytes,
        }],
    )
}

const ELEVENLABS_PCM: &str = "pcm_24000";

fn explicit_language(language: &str) -> Option<&str> {
    let language = language.trim();
    (!language.is_empty() && !language.eq_ignore_ascii_case("auto")).then_some(language)
}

fn elevenlabs_format(format: &str) -> String {
    let trimmed = format.trim();
    if trimmed.is_empty() {
        ELEVENLABS_PCM.to_string()
    } else {
        trimmed.to_ascii_lowercase()
    }
}

/// Normalize and validate an ElevenLabs `output_format` before sending a request.
pub fn validate_elevenlabs_format(format: &str) -> Result<String, String> {
    let normalized = elevenlabs_format(format);
    match normalized.split('_').next() {
        Some("wav" | "mp3") => Ok(normalized),
        Some("pcm") => {
            normalized
                .strip_prefix("pcm_")
                .and_then(|rate| rate.parse::<u32>().ok())
                .filter(|&rate| rate > 0 && rate <= u32::MAX / 2)
                .ok_or_else(|| "PCM 输出格式缺少有效采样率".to_string())?;
            Ok(normalized)
        }
        _ => Err("语音输出格式只支持 PCM、WAV 和 MP3".into()),
    }
}

fn rounded(value: f32) -> f64 {
    (f64::from(value) * 1000.0).round() / 1000.0
}

use crate::plugins::{Adapter, Directory, Job, render};

impl Adapter {
    pub fn tts_request(
        &self,
        base: &str,
        key: &str,
        model: &str,
        text: &str,
        options: &TtsOptions,
    ) -> Result<HttpRequest, String> {
        let s = self.speech.as_ref().ok_or("此适配没有语音能力")?;
        let base = base.trim_end_matches('/');
        let target = s
            .alternate
            .as_ref()
            .filter(|a| a.when.iter().any(|v| v == base))
            .map_or(base, |a| a.target.as_str());
        let voice = if options.voice.is_empty() {
            &s.voice
        } else {
            &options.voice
        };
        let format = if s.formats {
            validate_elevenlabs_format(if options.output_format.is_empty() {
                s.default_format.as_deref().unwrap_or_default()
            } else {
                &options.output_format
            })?
        } else {
            String::new()
        };
        let path = s
            .tts
            .replace("{voice}", &url_encode(voice))
            .replace("{format}", &url_encode(&format));
        let language = explicit_language(&options.language);
        let wire_model = self
            .models
            .get(model)
            .and_then(|m| m.alias.as_deref())
            .unwrap_or(model);
        let body = render(&s.body, |token| {
            Ok(match token {
                "text" => Some(json!(text)),
                "model" => Some(json!(wire_model)),
                "voice" => Some(json!(voice)),
                "speed" => options
                    .speed
                    .map(|v| json!(rounded(v.clamp(s.speed[0], s.speed[1])))),
                "language" => language.map(|l| json!(l)),
                "detected" => Some(json!(language.unwrap_or_else(|| speech_language(text)))),
                "style" => options.style.map(|v| json!(rounded(v))),
                "stability" => options.stability.map(|v| json!(rounded(v))),
                "similarity" => options.similarity_boost.map(|v| json!(rounded(v))),
                _ => return Err(format!("未知语音参数 {token}")),
            })
        })?;
        Ok(HttpRequest {
            url: crate::plugins::endpoint(target, &path)?,
            headers: self.auth.headers(key),
            body,
        })
    }

    pub fn decode_audio(&self, body: &[u8], format: &str) -> Result<Audio, String> {
        let s = self.speech.as_ref().ok_or("此适配没有语音能力")?;
        if !s.formats || body.starts_with(b"RIFF") {
            return Ok(Audio::Wav(body.to_vec()));
        }
        let normalized = validate_elevenlabs_format(if format.is_empty() {
            s.default_format.as_deref().unwrap_or_default()
        } else {
            format
        })?;
        match normalized.split('_').next() {
            Some("wav") => Ok(Audio::Wav(body.to_vec())),
            Some("mp3") => Ok(Audio::Mp3(body.to_vec())),
            Some("pcm") => {
                let rate = normalized[4..].parse().map_err(|_| "采样率无效")?;
                Ok(Audio::Pcm {
                    rate,
                    bytes: body.to_vec(),
                })
            }
            _ => Err("音频格式无效".into()),
        }
    }

    pub fn stt_upload(
        &self,
        base: &str,
        key: &str,
        model: &str,
        audio: &[u8],
    ) -> Result<(HttpRequest, Vec<u8>), String> {
        let speech = self.speech.as_ref().ok_or("此适配没有语音识别能力")?;
        let model = self
            .models
            .get(model)
            .and_then(|m| m.alias.as_deref())
            .unwrap_or(model);
        let values = render(&speech.fields, |t| {
            if t == "model" {
                Ok(Some(json!(model)))
            } else {
                Err(format!("不支持的上传字段 {t}"))
            }
        })?;
        let fields = values
            .as_object()
            .ok_or("语音参数无效")?
            .iter()
            .map(|(k, v)| {
                v.as_str()
                    .map(|s| (k.as_str(), s))
                    .ok_or("上传参数必须是文本")
            })
            .collect::<Result<Vec<_>, _>>()?;
        let (body, boundary) = multipart(&fields, (&speech.file, "audio.wav", audio));
        let mut headers = self.auth.headers(key);
        headers[1].1 = format!("multipart/form-data; boundary={boundary}");
        let url = crate::plugins::endpoint(base, &speech.upload)?;
        Ok((
            HttpRequest {
                url,
                headers,
                body: Value::Null,
            },
            body,
        ))
    }

    pub fn start_transcription(&self, model: &str, file: &str) -> Result<Value, String> {
        let job = self
            .speech
            .as_ref()
            .and_then(|s| s.job.as_ref())
            .ok_or("适配未声明转写任务")?;
        let model = self
            .models
            .get(model)
            .and_then(|m| m.alias.as_deref())
            .unwrap_or(model);
        render(&job.body, |t| {
            Ok(Some(match t {
                "model" => json!(model),
                "file" => json!(file),
                _ => return Err(format!("不支持的任务字段 {t}")),
            }))
        })
    }

    pub fn transcript(&self, body: &str) -> Result<String, String> {
        let speech = self.speech.as_ref().ok_or("此适配没有语音识别能力")?;
        let reply: Value = serde_json::from_str(body).map_err(|_| "上游的回答不是 JSON")?;
        speech
            .transcript
            .iter()
            .find_map(|field| reply.get(field)?.as_str().map(str::to_string))
            .ok_or_else(|| "上游的转写结果里没有文字".to_string())
    }

    pub fn directory_request(
        &self,
        dir: &Directory,
        base: &str,
        key: &str,
    ) -> Result<HttpRequest, String> {
        Ok(HttpRequest {
            url: crate::plugins::endpoint(base, &dir.path)?,
            headers: self.auth.headers(key),
            body: Value::Null,
        })
    }
}

impl Job {
    pub fn complete(&self, body: &str) -> Result<bool, String> {
        let reply: Value = serde_json::from_str(body).map_err(|_| "上游的回答不是 JSON")?;
        let status = reply[&self.status].as_str().ok_or("任务状态无效")?;
        if self.failure.iter().any(|s| s == status) {
            return Err(reply["error_message"]
                .as_str()
                .unwrap_or("上游转写失败")
                .to_string());
        }
        Ok(self.success.iter().any(|s| s == status))
    }
}

impl Directory {
    fn entries<'a>(&self, reply: &'a Value) -> Result<&'a [Value], String> {
        let list = if self.list.is_empty() {
            reply
        } else {
            &reply[&self.list]
        };
        list.as_array()
            .map(Vec::as_slice)
            .ok_or_else(|| "上游返回的目录格式无效".into())
    }
    pub fn voices(&self, body: &str) -> Result<Vec<Voice>, String> {
        let reply: Value = serde_json::from_str(body).map_err(|_| "音色列表不是 JSON")?;
        Ok(self
            .entries(&reply)?
            .iter()
            .filter_map(|row| {
                Some(Voice {
                    id: row.get(&self.id)?.as_str()?.to_string(),
                    name: row
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                })
            })
            .collect())
    }
    pub fn speech_models(&self, body: &str) -> Result<(Vec<String>, Vec<String>), String> {
        let reply: Value = serde_json::from_str(body).map_err(|_| "模型列表不是 JSON")?;
        let (mut asr, mut tts) = (Vec::new(), Vec::new());
        for row in self.entries(&reply)? {
            let Some(id) = row[&self.id].as_str() else {
                continue;
            };
            if self
                .enabled
                .as_ref()
                .is_some_and(|field| row[field] != true)
            {
                continue;
            }
            let lower = id.to_ascii_lowercase();
            let chosen = if self.recognition.iter().any(|v| lower.contains(v)) {
                &mut asr
            } else if self.synthesis.is_empty() || self.synthesis.iter().any(|v| lower.contains(v))
            {
                &mut tts
            } else {
                continue;
            };
            if !chosen.iter().any(|s| s == id) {
                chosen.push(id.to_string());
            }
        }
        Ok((asr, tts))
    }
}

fn speech_language(text: &str) -> &'static str {
    let mut ideographs = false;
    for c in text.chars() {
        match c as u32 {
            0x3041..=0x3096
            | 0x30a1..=0x30fa
            | 0x31f0..=0x31ff
            | 0xff66..=0xff9d
            | 0x1b000..=0x1b16f => return "ja",
            0x1100..=0x11ff | 0x3131..=0x318e | 0xa960..=0xa97c | 0xac00..=0xd7fb => return "ko",
            0x3007
            | 0x3400..=0x4dbf
            | 0x4e00..=0x9fff
            | 0xf900..=0xfaff
            | 0x20000..=0x2ee5f
            | 0x2f800..=0x2fa1f
            | 0x30000..=0x3347f => ideographs = true,
            _ => {}
        }
    }
    if ideographs { "zh" } else { "en" }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SpeechApi;

    fn fixture(api: SpeechApi) -> std::sync::Arc<Adapter> {
        crate::plugins::resolve(api.as_str()).unwrap()
    }
    fn tts_with_options(
        api: SpeechApi,
        base: &str,
        key: &str,
        model: &str,
        text: &str,
        opts: &TtsOptions,
    ) -> HttpRequest {
        fixture(api)
            .tts_request(base, key, model, text, opts)
            .unwrap()
    }
    fn tts(
        api: SpeechApi,
        base: &str,
        key: &str,
        model: &str,
        voice: &str,
        text: &str,
    ) -> HttpRequest {
        tts_with_options(
            api,
            base,
            key,
            model,
            text,
            &TtsOptions {
                voice: voice.into(),
                ..Default::default()
            },
        )
    }
    fn tts_audio(api: SpeechApi, body: &[u8], format: &str) -> Result<Audio, String> {
        fixture(api).decode_audio(body, format)
    }
    fn models_request(api: SpeechApi, base: &str, key: &str) -> Option<HttpRequest> {
        let p = fixture(api);
        Some(
            p.directory_request(p.speech.as_ref()?.models.as_ref()?, base, key)
                .unwrap(),
        )
    }
    fn parse_models(api: SpeechApi, body: &str) -> Result<(Vec<String>, Vec<String>), String> {
        fixture(api)
            .speech
            .as_ref()
            .unwrap()
            .models
            .as_ref()
            .unwrap()
            .speech_models(body)
    }
    fn stt(
        api: SpeechApi,
        base: &str,
        key: &str,
        model: &str,
        audio: &[u8],
    ) -> (HttpRequest, Vec<u8>, ()) {
        let (request, body) = fixture(api).stt_upload(base, key, model, audio).unwrap();
        (request, body, ())
    }

    #[test]
    fn wav_wraps_pcm() {
        let pcm = vec![1u8, 2, 3, 4];
        let file = wav(24000, &pcm);
        assert_eq!(&file[..4], b"RIFF");
        assert_eq!(&file[8..12], b"WAVE");
        assert_eq!(u32::from_le_bytes(file[24..28].try_into().unwrap()), 24000);
        assert_eq!(u32::from_le_bytes(file[40..44].try_into().unwrap()), 4);
        assert_eq!(&file[44..], [1, 2, 3, 4]);
        assert_eq!(u32::from_le_bytes(file[4..8].try_into().unwrap()), 40);
    }

    #[test]
    fn tts_requests_are_built() {
        let eleven = tts(
            SpeechApi::Elevenlabs,
            "https://api.elevenlabs.io/v1",
            "k",
            "eleven_v4",
            "v1",
            "你好",
        );
        assert!(
            eleven
                .url
                .ends_with("/text-to-speech/v1?output_format=pcm_24000")
        );
        assert!(
            eleven
                .headers
                .iter()
                .any(|(n, v)| n == "xi-api-key" && v == "k")
        );
        assert_eq!(eleven.body["model_id"], "eleven_v4");
        assert_eq!(eleven.body["text"], "你好");

        let soniox = tts(
            SpeechApi::Soniox,
            "https://api.soniox.com/v1",
            "k",
            "tts-v6",
            "",
            "hello",
        );
        assert_eq!(soniox.url, "https://tts-rt.soniox.com/tts");
        assert_eq!(soniox.body["language"], "en");
        let soniox_zh = tts(
            SpeechApi::Soniox,
            "https://api.soniox.com/v1",
            "k",
            "tts-v6",
            "",
            "你好",
        );
        assert_eq!(soniox_zh.body["language"], "zh");

        let audio = tts_audio(SpeechApi::Elevenlabs, b"pcm", "").unwrap();
        assert_eq!(
            audio,
            Audio::Pcm {
                rate: 24000,
                bytes: b"pcm".to_vec()
            }
        );
    }

    #[test]
    fn tts_options_and_selected_audio_format() {
        let base = "https://speech.invalid/v1";
        let mut options = TtsOptions {
            voice: "voice/id?".into(),
            stability: Some(0.3),
            similarity_boost: Some(0.76),
            speed: Some(1.1549),
            language: "ja".into(),
            output_format: "mp3_44100_128".into(),
            ..Default::default()
        };
        let eleven = tts_with_options(
            SpeechApi::Elevenlabs,
            base,
            "fixture-key",
            "model",
            "試聴",
            &options,
        );
        assert_eq!(
            eleven.url,
            format!("{base}/text-to-speech/voice%2Fid%3F?output_format=mp3_44100_128")
        );
        assert_eq!(
            eleven.body["voice_settings"],
            json!({ "stability": 0.3, "similarity_boost": 0.76, "speed": 1.155 })
        );
        assert_eq!(eleven.body["language_code"], "ja");
        assert_eq!(
            tts_audio(SpeechApi::Elevenlabs, b"mp3", &options.output_format),
            Ok(Audio::Mp3(b"mp3".to_vec()))
        );
        assert_eq!(
            tts_audio(SpeechApi::Elevenlabs, b"pcm", "pcm_44100"),
            Ok(Audio::Pcm {
                rate: 44100,
                bytes: b"pcm".to_vec()
            })
        );
        assert!(tts_audio(SpeechApi::Elevenlabs, b"pcm", "pcm").is_err());
        assert_eq!(
            tts_audio(SpeechApi::Elevenlabs, b"wav", "wav_44100"),
            Ok(Audio::Wav(b"wav".to_vec()))
        );

        let openai = tts_with_options(
            SpeechApi::Openai,
            base,
            "fixture-key",
            "model",
            "sample",
            &options,
        );
        assert_eq!(openai.body["speed"], 1.155);
        let soniox = tts_with_options(
            SpeechApi::Soniox,
            base,
            "fixture-key",
            "model",
            "sample",
            &options,
        );
        assert_eq!(soniox.url, format!("{base}/tts"));
        assert_eq!(soniox.body["language"], "ja");
        assert_eq!(soniox.body["speed"], 1.155);
        options.speed = Some(1.5);
        let eleven_clamped = tts_with_options(
            SpeechApi::Elevenlabs,
            base,
            "fixture-key",
            "model",
            "fast",
            &options,
        );
        assert_eq!(eleven_clamped.body["voice_settings"]["speed"], 1.2);
        let soniox_clamped = tts_with_options(
            SpeechApi::Soniox,
            base,
            "fixture-key",
            "model",
            "fast",
            &options,
        );
        assert_eq!(soniox_clamped.body["speed"], 1.3);
        assert_eq!(
            validate_elevenlabs_format("  MP3_44100_128 ").unwrap(),
            "mp3_44100_128"
        );
        assert!(validate_elevenlabs_format("opus_48000_128").is_err());
        options.language = "auto".into();
        let soniox = tts_with_options(
            SpeechApi::Soniox,
            base,
            "fixture-key",
            "model",
            "字 \u{20000}",
            &options,
        );
        assert_eq!(soniox.body["language"], "zh");
        for (text, language) in [
            ("\u{20000}", "zh"),
            ("こんにちは", "ja"),
            ("안녕하세요", "ko"),
        ] {
            assert_eq!(speech_language(text), language);
        }
    }

    #[test]
    fn speech_model_lists_are_filtered() {
        let base = "https://speech.invalid/v1";
        let req = models_request(SpeechApi::Elevenlabs, base, "fixture-key").unwrap();
        assert_eq!(req.url, format!("{base}/models"));
        assert!(models_request(SpeechApi::Soniox, base, "fixture-key").is_none());
        let eleven = r#"[{"model_id":"talk","can_do_text_to_speech":true},{"model_id":"other","can_do_text_to_speech":false}]"#;
        assert_eq!(
            parse_models(SpeechApi::Elevenlabs, eleven),
            Ok((vec![], vec!["talk".into()]))
        );
        let openai = r#"{"data":[{"id":"tts-1"},{"id":"gpt-speech"},{"id":"whisper-1"},{"id":"gpt-transcribe"},{"id":"other"}]}"#;
        assert_eq!(
            parse_models(SpeechApi::Openai, openai),
            Ok((
                vec!["whisper-1".into(), "gpt-transcribe".into()],
                vec!["tts-1".into(), "gpt-speech".into()]
            ))
        );
        assert!(parse_models(SpeechApi::Openai, "{}").is_err());
    }

    #[test]
    fn stt_and_soniox_flow() {
        let (req, body, _) = stt(SpeechApi::Elevenlabs, "https://b", "k", "scribe_v2", b"wav");
        assert!(req.url.ends_with("/speech-to-text"));
        assert!(
            req.headers[1]
                .1
                .starts_with("multipart/form-data; boundary=")
        );
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("name=\"model_id\"") && text.contains("scribe_v2"));

        let (req, body, _) = stt(
            SpeechApi::Soniox,
            "https://api.soniox.com/v1",
            "k",
            "stt",
            b"wav",
        );
        assert_eq!(req.url, "https://api.soniox.com/v1/files");
        assert!(String::from_utf8_lossy(&body).contains("name=\"file\""));

        let plugin = fixture(SpeechApi::Soniox);
        let job = plugin.speech.as_ref().unwrap().job.as_ref().unwrap();
        assert_eq!(
            crate::plugins::resource_id(&json!({"id":"f1"}), &job.file_id),
            Ok("f1".into())
        );
        let start = plugin.start_transcription("stt", "f1").unwrap();
        assert_eq!(start["file_id"], "f1");
        assert_eq!(job.complete("{\"status\":\"completed\"}"), Ok(true));
        assert_eq!(job.complete("{\"status\":\"transcribing\"}"), Ok(false));
        assert!(
            job.complete("{\"status\":\"error\",\"error_message\":\"bad\"}")
                .is_err()
        );
        assert_eq!(plugin.transcript("{\"text\":\"你好\"}").unwrap(), "你好");
    }

    #[test]
    fn voices_are_read() {
        let voices = fixture(SpeechApi::Elevenlabs)
            .speech
            .as_ref()
            .unwrap()
            .voices
            .as_ref()
            .unwrap()
            .voices("{\"voices\":[{\"voice_id\":\"v1\",\"name\":\"Alice\"},{\"voice_id\":\"v2\"}]}")
            .unwrap();
        assert_eq!(voices.len(), 2);
        assert_eq!(voices[0].name, "Alice");
        assert!(voices[1].name.is_empty());
    }
}
