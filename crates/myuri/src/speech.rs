//! Speech: text to speech and speech to text through the providers named in
//! `[speech]`, playback through PlaySoundW and recording through waveIn.
//! Everything that talks to a service blocks; call it off the UI thread.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender, SyncSender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows::Win32::Media::Audio::{
    CALLBACK_NULL, HWAVEIN, PlaySoundW, SND_ASYNC, SND_FLAGS, SND_MEMORY, SND_NODEFAULT, SND_PURGE,
    WAVE_FORMAT_PCM, WAVE_MAPPER, WAVEFORMATEX, WAVEHDR, WHDR_DONE, waveInAddBuffer, waveInClose,
    waveInOpen, waveInPrepareHeader, waveInReset, waveInStart, waveInStop, waveInUnprepareHeader,
};
use windows::Win32::Media::Multimedia::{
    MCI_CLOSE, MCI_FORMAT_MILLISECONDS, MCI_OPEN, MCI_OPEN_ELEMENT, MCI_OPEN_PARMSW, MCI_OPEN_TYPE,
    MCI_PLAY, MCI_PLAY_PARMS, MCI_SET, MCI_SET_PARMS, MCI_SET_TIME_FORMAT, MCI_STATUS,
    MCI_STATUS_ITEM, MCI_STATUS_LENGTH, MCI_STATUS_PARMS, MCI_WAIT, mciSendCommandW,
};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
use windows::core::{PCWSTR, w};

#[cfg(test)]
use myuri_core::config::SpeechApi;
use myuri_core::config::SpeechProvider;
use myuri_core::llm;
use myuri_core::plugins::{self, Adapter};
pub use myuri_core::speech::TtsOptions;
use myuri_core::speech::{self, Audio, Voice};

use crate::{
    net::{self, Abort},
    secrets,
};

/// Maximum wait after accepting a transcription task.
const PATIENCE: Duration = Duration::from_secs(90);

/// Audio ready to write to disk. Raw PCM is wrapped as WAV by `tts`.
pub struct Clip {
    pub bytes: Vec<u8>,
    pub ext: &'static str,
}

pub fn tts_options(provider: &SpeechProvider, overrides: &TtsOptions) -> TtsOptions {
    fn text(typed: &str, saved: &str) -> String {
        if typed.is_empty() { saved } else { typed }.to_string()
    }
    TtsOptions {
        voice: text(&overrides.voice, &provider.voice),
        stability: overrides.stability.or(provider.stability),
        similarity_boost: overrides.similarity_boost.or(provider.similarity_boost),
        style: overrides.style.or(provider.style),
        speed: overrides.speed.or(provider.speed),
        language: text(&overrides.language, &provider.language),
        output_format: text(&overrides.output_format, &provider.output_format),
    }
}

fn with_key<T>(
    provider: &SpeechProvider,
    stored_override: Option<&str>,
    session: Option<&str>,
    mut work: impl FnMut(&str) -> Result<T, (String, bool)>,
) -> Result<T, String> {
    let stored = stored_override
        .map(str::to_string)
        .or_else(|| secrets::read_in(secrets::NS_SPEECH, &provider.id))
        .filter(|stored| !stored.trim().is_empty())
        .ok_or_else(|| format!("语音渠道 {} 还没有密钥", provider.id))?;
    let turn = session.map_or(0, |id| {
        crate::plugins::media_turn(secrets::NS_SPEECH, &provider.id, provider.key_strategy, id)
    });
    let mut failure = "密钥都停用了".to_string();
    for key in provider.keys_to_try(&stored, turn) {
        if session.is_some() {
            ensure_live(provider, key)?;
        }
        match work(key) {
            Ok(value) => return Ok(value),
            Err((reason, try_next)) => {
                failure = reason;
                if !try_next {
                    break;
                }
            }
        }
    }
    Err(failure)
}

fn ensure_live(provider: &SpeechProvider, key: &str) -> Result<(), String> {
    let channels = myuri_core::config::load_speech_providers(&crate::config_dir())
        .map_err(|e| e.to_string())?;
    if !channels.iter().any(|p| p.enabled && p == provider) {
        return Err("语音渠道配置已变化，已停止请求，请重新选择渠道".into());
    }
    let stored = secrets::read_in(secrets::NS_SPEECH, &provider.id).ok_or("语音凭据已不可用")?;
    if !provider.keys_to_try(&stored, 0).contains(&key) {
        return Err("语音凭据已更改或被停用".into());
    }
    Ok(())
}

pub fn tts_with_abort(
    provider: &SpeechProvider,
    model: &str,
    text: &str,
    options: &TtsOptions,
    abort: &Abort,
    session: &str,
) -> Result<Clip, String> {
    tts_internal(
        provider,
        model,
        text,
        options,
        None,
        Some(abort),
        Some(session),
    )
}

/// Use the draft channel and the currently typed key for preview playback.
pub fn tts_draft(
    provider: &SpeechProvider,
    model: &str,
    text: &str,
    options: &TtsOptions,
    stored_override: Option<&str>,
) -> Result<Clip, String> {
    tts_internal(provider, model, text, options, stored_override, None, None)
}

fn tts_internal(
    provider: &SpeechProvider,
    model: &str,
    text: &str,
    options: &TtsOptions,
    stored_override: Option<&str>,
    abort: Option<&Abort>,
    session: Option<&str>,
) -> Result<Clip, String> {
    let options = tts_options(provider, options);
    let plugin = adapter(provider)?;
    with_key(provider, stored_override, session, |key| {
        let request = plugin
            .tts_request(&provider.base_url, key, model, text, &options)
            .map_err(fatal)?;
        let headers = headers(provider, request.headers);
        let body = request.body.to_string();
        plugin.check_enabled().map_err(fatal)?;
        let reply = match abort {
            Some(a) => a.post(&request.url, &headers, body.as_bytes()),
            None => net::post(&request.url, &headers, body.as_bytes()),
        };
        let bytes = response(reply)?;
        let audio = plugin
            .decode_audio(&bytes, &options.output_format)
            .map_err(fatal)?;
        let (bytes, ext) = match audio {
            Audio::Wav(bytes) => (normalize_wav(bytes), "wav"),
            Audio::Pcm { rate, bytes } if bytes.len().is_multiple_of(2) => {
                (speech::wav(rate, &bytes), "wav")
            }
            Audio::Pcm { .. } => return Err(fatal("PCM 音频不完整".into())),
            Audio::Mp3(bytes) => (bytes, "mp3"),
        };
        Ok(Clip { bytes, ext })
    })
}

fn adapter(provider: &SpeechProvider) -> Result<Arc<Adapter>, String> {
    let plugin = plugins::resolve(provider.plugin.as_deref().unwrap_or(provider.api.as_str()))?;
    if plugin.speech.is_none() {
        return Err(format!("{} 不支持语音", plugin.name));
    }
    Ok(plugin)
}

fn headers(provider: &SpeechProvider, mut result: Vec<(String, String)>) -> Vec<(String, String)> {
    for (name, value) in &provider.headers {
        if !matches!(
            name.to_ascii_lowercase().as_str(),
            "authorization"
                | "x-api-key"
                | "x-goog-api-key"
                | "xi-api-key"
                | "cookie"
                | "content-type"
        ) {
            result.push((name.clone(), value.clone()));
        }
    }
    result
}
fn fatal(reason: String) -> (String, bool) {
    (reason, false)
}
fn response(reply: Result<(u16, Vec<u8>), String>) -> Result<Vec<u8>, (String, bool)> {
    let (status, body) = reply.map_err(fatal)?;
    if (200..300).contains(&status) {
        return Ok(body);
    }
    Err((
        llm::describe_failure(status, &String::from_utf8_lossy(&body)),
        matches!(status, 401 | 402 | 403 | 429),
    ))
}

pub struct Transcript {
    pub text: String,
    pub warning: Option<String>,
}

/// Once an upload is accepted, never retry the submission with another credential.
pub fn stt_with_abort(
    provider: &SpeechProvider,
    model: &str,
    audio: &[u8],
    abort: &Abort,
    session: &str,
) -> Result<Transcript, String> {
    let plugin = adapter(provider)?;
    let s = plugin.speech.as_ref().ok_or("此适配不支持转写")?;
    let base = provider.base_url.trim_end_matches('/');
    with_key(provider, None, Some(session), |key| {
        let (upload, body) = plugin.stt_upload(base, key, model, audio).map_err(fatal)?;
        plugin.check_enabled().map_err(fatal)?;
        let first = response(abort.post(&upload.url, &headers(provider, upload.headers), &body))?;
        let Some(job) = &s.job else {
            let text = plugin
                .transcript(&String::from_utf8_lossy(&first))
                .map_err(fatal)?;
            return Ok(Transcript {
                text,
                warning: None,
            });
        };
        let uploaded: serde_json::Value = serde_json::from_slice(&first)
            .map_err(|_| fatal("上传录音的响应无效，未能确认临时文件".into()))?;
        let file = plugins::resource_id(&uploaded, &job.file_id).map_err(fatal)?;
        let mut cleanup = vec![
            plugins::endpoint(base, &format!("{}/{file}", s.upload.trim_end_matches('/')))
                .map_err(fatal)?,
        ];
        let headers = headers(provider, plugin.auth.headers(key));
        let result = (|| -> Result<String, String> {
            let payload = plugin.start_transcription(
                model,
                uploaded[&job.file_id].as_str().ok_or("录音编号无效")?,
            )?;
            plugin.check_enabled()?;
            ensure_live(provider, key)?;
            let created = response(abort.post(
                &plugins::endpoint(base, &job.start)?,
                &headers,
                payload.to_string().as_bytes(),
            ))
            .map_err(|(reason, _)| format!("{reason}。未重复提交转写任务"))?;
            let reply: serde_json::Value =
                serde_json::from_slice(&created).map_err(|_| "无法确认转写任务，未重新提交")?;
            let id = plugins::resource_id(&reply, &job.id)?;
            let query = plugins::endpoint(base, &job.poll.replace("{id}", &id))?;
            cleanup.push(plugins::endpoint(
                base,
                &format!("{}/{id}", job.start.trim_end_matches('/')),
            )?);
            let watch = abort.limited(PATIENCE);
            loop {
                plugin.check_enabled()?;
                ensure_live(provider, key)?;
                let answer = watch.get(&query, &headers)?;
                if job.complete(&String::from_utf8_lossy(&answer))? {
                    plugin.check_enabled()?;
                    ensure_live(provider, key)?;
                    let url = plugins::endpoint(base, &job.fetch.replace("{id}", &id))?;
                    return plugin
                        .transcript(&String::from_utf8_lossy(&watch.get(&url, &headers)?));
                }
                let next = Instant::now() + Duration::from_millis(job.interval_ms);
                while Instant::now() < next {
                    if abort.is_stopped() {
                        return Err("已停止转写".into());
                    }
                    if watch.is_stopped() {
                        return Err("转写超时".into());
                    }
                    std::thread::sleep(Duration::from_millis(40));
                }
            }
        })();
        let mut failed = false;
        for url in cleanup.iter().rev() {
            let deadline = Abort::new().limited(Duration::from_millis(2500));
            if plugin.check_enabled().is_err()
                || ensure_live(provider, key).is_err()
                || deadline.delete(url, &headers).is_err()
            {
                failed = true;
            }
        }
        let warning =
            failed.then(|| "远端录音或转写任务未确认删除，请检查服务商控制台".to_string());
        match result {
            Ok(text) => Ok(Transcript { text, warning }),
            Err(reason) => Err(fatal(if let Some(note) = warning {
                format!("{reason}。{note}")
            } else {
                reason
            })),
        }
    })
}

pub fn voices(provider: &SpeechProvider) -> Result<Vec<Voice>, String> {
    voices_draft(provider, None)
}
pub fn voices_draft(
    provider: &SpeechProvider,
    stored_override: Option<&str>,
) -> Result<Vec<Voice>, String> {
    let plugin = adapter(provider)?;
    let Some(dir) = plugin.speech.as_ref().and_then(|s| s.voices.as_ref()) else {
        return Ok(Vec::new());
    };
    with_key(provider, stored_override, None, |key| {
        let request = plugin
            .directory_request(dir, &provider.base_url, key)
            .map_err(fatal)?;
        plugin.check_enabled().map_err(fatal)?;
        let body = response(net::get_status(
            &request.url,
            &headers(provider, request.headers),
        ))?;
        dir.voices(&String::from_utf8_lossy(&body)).map_err(fatal)
    })
}

pub fn models(
    provider: &SpeechProvider,
    stored_override: Option<&str>,
) -> Result<(Vec<String>, Vec<String>), String> {
    let plugin = adapter(provider)?;
    let dir = plugin
        .speech
        .as_ref()
        .and_then(|s| s.models.as_ref())
        .ok_or("此语音适配没有模型列表")?;
    with_key(provider, stored_override, None, |key| {
        let request = plugin
            .directory_request(dir, &provider.base_url, key)
            .map_err(fatal)?;
        plugin.check_enabled().map_err(fatal)?;
        let body = response(net::get_status(
            &request.url,
            &headers(provider, request.headers),
        ))?;
        dir.speech_models(&String::from_utf8_lossy(&body))
            .map_err(fatal)
    })
}

pub fn folder() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_default()
        .join("Music")
        .join("Myuri")
}

pub fn save(folder: &Path, bytes: &[u8], ext: &str) -> Result<PathBuf, String> {
    fs::create_dir_all(folder).map_err(|error| error.to_string())?;
    let mut stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    loop {
        let path = folder.join(format!("{stamp}.{ext}"));
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut file) => {
                if let Err(error) = file.write_all(bytes) {
                    drop(file);
                    let _ = fs::remove_file(&path);
                    return Err(error.to_string());
                }
                return Ok(path);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => stamp += 1,
            Err(error) => return Err(error.to_string()),
        }
    }
}

/// Streaming WAV responses (such as OpenAI `/audio/speech` with `wav`) often
/// put placeholder sizes (`0xFFFFFFFF` or `0`) in the RIFF and `data` headers.
/// Patch those to actual lengths so `wav_duration` and `PlaySoundW` accept them.
pub fn normalize_wav(mut bytes: Vec<u8>) -> Vec<u8> {
    if bytes.len() < 44 || !bytes.starts_with(b"RIFF") || &bytes[8..12] != b"WAVE" {
        return bytes;
    }
    let riff_size = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
    if !matches!(riff_size, 0 | u32::MAX) {
        return bytes;
    }
    let actual_riff = u32::try_from(bytes.len() - 8).unwrap_or(u32::MAX);
    bytes[4..8].copy_from_slice(&actual_riff.to_le_bytes());
    let mut offset = 12usize;
    while offset + 8 <= bytes.len() {
        let tag = &bytes[offset..offset + 4];
        let size = u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into().unwrap());
        if tag == b"data" && matches!(size, 0 | u32::MAX) {
            let remaining = u32::try_from(bytes.len() - (offset + 8)).unwrap_or(u32::MAX);
            bytes[offset + 4..offset + 8].copy_from_slice(&remaining.to_le_bytes());
            break;
        }
        let step = 8usize
            .saturating_add(size as usize)
            .saturating_add((size as usize) % 2);
        if step == 0 || offset.saturating_add(step) > bytes.len() {
            break;
        }
        offset += step;
    }
    bytes
}

pub fn wav_duration(bytes: &[u8]) -> Result<Duration, String> {
    if bytes.len() < 44 || !bytes.starts_with(b"RIFF") || &bytes[8..12] != b"WAVE" {
        return Err("无效的 WAV 音频".into());
    }
    let raw_riff = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
    let streaming = matches!(raw_riff, 0 | u32::MAX);
    let mut chunks = if streaming {
        &bytes[12..]
    } else {
        bytes[8..]
            .get(4..raw_riff as usize)
            .ok_or("WAV 音频不完整")?
    };
    let mut rate = 0;
    let mut length = None;
    while !chunks.is_empty() {
        let header = chunks.get(..8).ok_or("WAV 音频不完整")?;
        let raw_size = u32::from_le_bytes(header[4..8].try_into().unwrap());
        let (size, data) =
            if streaming && &header[..4] == b"data" && matches!(raw_size, 0 | u32::MAX) {
                (chunks.len() - 8, &chunks[8..])
            } else {
                let size = raw_size as usize;
                (size, chunks[8..].get(..size).ok_or("WAV 音频不完整")?)
            };
        match &header[..4] {
            b"fmt " if data.len() >= 16 => {
                rate = u32::from_le_bytes(data[8..12].try_into().unwrap())
            }
            b"data" => length = Some(data.len()),
            _ => {}
        }
        if streaming && &header[..4] == b"data" && matches!(raw_size, 0 | u32::MAX) {
            break;
        }
        chunks = chunks[8 + size..].get(size % 2..).ok_or("WAV 音频不完整")?;
    }
    let length = length
        .filter(|_| rate > 0)
        .ok_or("WAV 音频缺少格式或数据")?;
    Ok(Duration::from_secs_f64(length as f64 / f64::from(rate)))
}

/// A saved MP3 is played by Windows MCI. PlaySoundW handles WAV only.
struct Mp3Device(u32);

impl Mp3Device {
    fn open(path: &Path) -> Result<Self, String> {
        let path: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut open = MCI_OPEN_PARMSW {
            lpstrDeviceType: w!("mpegvideo"),
            lpstrElementName: PCWSTR(path.as_ptr()),
            ..Default::default()
        };
        let status = unsafe {
            mciSendCommandW(
                0,
                MCI_OPEN,
                (MCI_OPEN_TYPE | MCI_OPEN_ELEMENT | MCI_WAIT) as usize,
                (&mut open as *mut MCI_OPEN_PARMSW) as usize,
            )
        };
        if status != 0 {
            return Err(format!("打不开 MP3 音频（{status}）"));
        }
        Ok(Self(open.wDeviceID))
    }

    fn play(&self) -> Result<(), String> {
        let mut parameters = MCI_PLAY_PARMS::default();
        let status = unsafe {
            mciSendCommandW(
                self.0,
                MCI_PLAY,
                0,
                (&mut parameters as *mut MCI_PLAY_PARMS) as usize,
            )
        };
        if status == 0 {
            Ok(())
        } else {
            Err(format!("播放 MP3 失败（{status}）"))
        }
    }

    fn duration(&self) -> Result<Duration, String> {
        let mut format = MCI_SET_PARMS {
            dwTimeFormat: MCI_FORMAT_MILLISECONDS,
            ..Default::default()
        };
        let status = unsafe {
            mciSendCommandW(
                self.0,
                MCI_SET,
                (MCI_SET_TIME_FORMAT | MCI_WAIT) as usize,
                (&mut format as *mut MCI_SET_PARMS) as usize,
            )
        };
        if status != 0 {
            return Err(format!("读取 MP3 时长失败（{status}）"));
        }
        let mut length = MCI_STATUS_PARMS {
            dwItem: MCI_STATUS_LENGTH as u32,
            ..Default::default()
        };
        let status = unsafe {
            mciSendCommandW(
                self.0,
                MCI_STATUS,
                (MCI_STATUS_ITEM | MCI_WAIT) as usize,
                (&mut length as *mut MCI_STATUS_PARMS) as usize,
            )
        };
        if status == 0 {
            Ok(Duration::from_millis(length.dwReturn as u64))
        } else {
            Err(format!("读取 MP3 时长失败（{status}）"))
        }
    }
}

impl Drop for Mp3Device {
    fn drop(&mut self) {
        unsafe { mciSendCommandW(self.0, MCI_CLOSE, MCI_WAIT as usize, 0) };
    }
}

#[derive(Default)]
struct Playing {
    wav: Vec<u8>,
    mp3: Option<Mp3Device>,
}

impl Playing {
    fn stop(&mut self) -> Result<(), String> {
        self.mp3 = None;
        // Windows versions that no longer implement SND_PURGE stop the
        // currently playing wave when passed a null sound and no flags.
        let stopped = unsafe {
            PlaySoundW(None, None, SND_PURGE).as_bool()
                || PlaySoundW(None, None, SND_FLAGS(0)).as_bool()
        };
        if stopped || self.wav.is_empty() {
            self.wav.clear();
            Ok(())
        } else {
            Err("停止播放失败".into())
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct PlaybackId(u64);

impl PlaybackId {
    pub fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        Self(NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
    }

    pub fn stop(self) {
        let _ = send_playback(PlaybackCommand::Stop(self));
    }
}

enum PlaybackCommand {
    PlayWav(PlaybackId, Vec<u8>, SyncSender<Result<(), String>>),
    PlaySaved(
        PlaybackId,
        PathBuf,
        async_channel::Sender<Result<(), String>>,
    ),
    Stop(PlaybackId),
}

impl Playing {
    fn play_wav(&mut self, bytes: Vec<u8>) -> Result<(), String> {
        self.stop()?;
        let bytes = normalize_wav(bytes);
        wav_duration(&bytes)?;
        self.wav = bytes;
        let started = unsafe {
            PlaySoundW(
                PCWSTR(self.wav.as_ptr().cast()),
                None,
                SND_MEMORY | SND_ASYNC | SND_NODEFAULT,
            )
            .as_bool()
        };
        if started {
            Ok(())
        } else {
            Err("播放 WAV 失败".into())
        }
    }

    fn play_saved(&mut self, path: &Path) -> Result<(), String> {
        if is_mp3(path) {
            self.stop()?;
            let device = Mp3Device::open(path)?;
            device.play()?;
            self.mp3 = Some(device);
            Ok(())
        } else {
            self.play_wav(fs::read(path).map_err(|error| error.to_string())?)
        }
    }
}

fn is_mp3(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("mp3"))
}

/// MCI devices are bound to the thread that opened them; keep all playback
/// operations on one STA worker thread so open, play, and close always match.
fn playback_worker() -> &'static Mutex<Sender<PlaybackCommand>> {
    static WORKER: OnceLock<Mutex<Sender<PlaybackCommand>>> = OnceLock::new();
    WORKER.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<PlaybackCommand>();
        let _ = std::thread::Builder::new()
            .name("myuri-audio".into())
            .spawn(move || {
                unsafe {
                    let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
                }
                let mut slot = Playing::default();
                let mut owner = None;
                for command in rx {
                    match command {
                        PlaybackCommand::PlayWav(id, bytes, reply) => {
                            let result = slot.play_wav(bytes);
                            owner = result.is_ok().then_some(id);
                            let _ = reply.send(result);
                        }
                        PlaybackCommand::PlaySaved(id, path, reply) => {
                            let result = slot.play_saved(&path);
                            owner = result.is_ok().then_some(id);
                            let _ = reply.send_blocking(result);
                        }
                        PlaybackCommand::Stop(id) => {
                            if owner == Some(id) && slot.stop().is_ok() {
                                owner = None;
                            }
                        }
                    }
                }
            });
        Mutex::new(tx)
    })
}

fn send_playback(command: PlaybackCommand) -> Result<(), String> {
    playback_worker()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .send(command)
        .map_err(|_| "音频播放线程已停止".to_string())
}

/// Preview a WAV clip. A new playback takes ownership of the audio slot.
pub fn play(bytes: Vec<u8>) -> Result<(), String> {
    play_owned(PlaybackId(0), bytes)
}

pub fn play_owned(id: PlaybackId, bytes: Vec<u8>) -> Result<(), String> {
    let (tx, rx) = mpsc::sync_channel(1);
    send_playback(PlaybackCommand::PlayWav(id, bytes, tx))?;
    rx.recv().map_err(|_| "音频播放线程已停止".to_string())?
}

/// Queue playback of a saved WAV or MP3 on the dedicated audio thread without
/// blocking the caller, preserving FIFO order with the owning playback stop.
pub fn play_saved_owned(
    id: PlaybackId,
    path: PathBuf,
) -> async_channel::Receiver<Result<(), String>> {
    let (tx, rx) = async_channel::bounded(1);
    if let Err(reason) = send_playback(PlaybackCommand::PlaySaved(id, path, tx.clone())) {
        let _ = tx.send_blocking(Err(reason));
    }
    rx
}

pub fn duration_saved(path: &Path) -> Result<Duration, String> {
    if is_mp3(path) {
        Mp3Device::open(path)?.duration()
    } else {
        wav_duration(&fs::read(path).map_err(|error| error.to_string())?)
    }
}

/// 16 kHz mono s16le — what speech models ask for.
const RATE: u32 = 16000;
const BUFFER: usize = (RATE as usize) * 2 / 10;

/// An open microphone recording; `stop` returns a WAV file's bytes.
pub struct Recorder {
    device: HWAVEIN,
    /// Memory the prepared headers point into; only kept alive here.
    _buffers: Vec<Box<[u8]>>,
    /// Each header is boxed so its address stays pinned for Win32 `waveIn`.
    #[allow(clippy::vec_box)]
    headers: Vec<Box<WAVEHDR>>,
    recorded: Arc<Mutex<Vec<u8>>>,
    halt: Arc<AtomicBool>,
    worker: Option<JoinHandle<usize>>,
    /// When it started, for the elapsed read-out.
    pub started: Instant,
}

/// Start recording. The poller thread collects finished buffers.
pub fn record() -> Result<Recorder, String> {
    let format = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: 1,
        nSamplesPerSec: RATE,
        nAvgBytesPerSec: RATE * 2,
        nBlockAlign: 2,
        wBitsPerSample: 16,
        cbSize: 0,
    };
    unsafe {
        let mut device = HWAVEIN::default();
        if waveInOpen(Some(&mut device), WAVE_MAPPER, &format, 0, 0, CALLBACK_NULL) != 0 {
            return Err("打不开麦克风".into());
        }
        let mut buffers = Vec::new();
        let mut headers: Vec<Box<WAVEHDR>> = Vec::new();
        for _ in 0..4 {
            let mut buffer = vec![0u8; BUFFER].into_boxed_slice();
            let header = Box::new(WAVEHDR {
                lpData: windows::core::PSTR(buffer.as_mut_ptr()),
                dwBufferLength: BUFFER as u32,
                ..Default::default()
            });
            buffers.push(buffer);
            headers.push(header);
        }
        let mut prepared = 0usize;
        let cleanup = |headers: &mut [Box<WAVEHDR>], prepared: usize, message: &str| -> String {
            waveInReset(device);
            for header in &mut headers[..prepared] {
                waveInUnprepareHeader(device, &mut **header, size_of::<WAVEHDR>() as u32);
            }
            waveInClose(device);
            message.to_string()
        };
        for index in 0..headers.len() {
            if waveInPrepareHeader(device, &mut *headers[index], size_of::<WAVEHDR>() as u32) != 0 {
                return Err(cleanup(&mut headers, prepared, "麦克风准备录音缓冲失败"));
            }
            prepared += 1;
            if waveInAddBuffer(device, &mut *headers[index], size_of::<WAVEHDR>() as u32) != 0 {
                return Err(cleanup(&mut headers, prepared, "麦克风加录音缓冲失败"));
            }
        }
        if waveInStart(device) != 0 {
            return Err(cleanup(&mut headers, prepared, "麦克风开录失败"));
        }
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let halt = Arc::new(AtomicBool::new(false));
        let worker = {
            let device = device.0 as usize;
            let header_ptrs: Vec<usize> = headers
                .iter()
                .map(|header| &**header as *const WAVEHDR as usize)
                .collect();
            let recorded = recorded.clone();
            let halt = halt.clone();
            std::thread::spawn(move || {
                let mut next = 0usize;
                while !halt.load(Ordering::Acquire) {
                    let mut drained = false;
                    while !halt.load(Ordering::Acquire) {
                        let header = &mut *(header_ptrs[next] as *mut WAVEHDR);
                        if header.dwFlags & WHDR_DONE == 0 {
                            break;
                        }
                        drained = true;
                        let len = (header.dwBytesRecorded as usize).min(BUFFER);
                        if len > 0 {
                            let data = std::slice::from_raw_parts(header.lpData.0, len);
                            recorded
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner())
                                .extend_from_slice(data);
                        }
                        // Hand the buffer back to the driver.
                        waveInUnprepareHeader(
                            HWAVEIN(device as _),
                            header,
                            size_of::<WAVEHDR>() as u32,
                        );
                        header.dwBytesRecorded = 0;
                        header.dwFlags = 0;
                        waveInPrepareHeader(
                            HWAVEIN(device as _),
                            header,
                            size_of::<WAVEHDR>() as u32,
                        );
                        waveInAddBuffer(HWAVEIN(device as _), header, size_of::<WAVEHDR>() as u32);
                        next = (next + 1) % header_ptrs.len();
                    }
                    if !drained {
                        std::thread::sleep(Duration::from_millis(12));
                    }
                }
                next
            })
        };
        Ok(Recorder {
            device,
            _buffers: buffers,
            headers,
            recorded,
            halt,
            worker: Some(worker),
            started: Instant::now(),
        })
    }
}

impl Recorder {
    /// Stop recording and wrap what was captured as a WAV file.
    pub fn stop(mut self) -> Vec<u8> {
        self.finish();
        let pcm = std::mem::take(
            &mut *self
                .recorded
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        );
        speech::wav(RATE, &pcm)
    }

    fn finish(&mut self) {
        self.halt.store(true, Ordering::Release);
        let next = self
            .worker
            .take()
            .and_then(|worker| worker.join().ok())
            .unwrap_or(0);
        unsafe {
            waveInStop(self.device);
            waveInReset(self.device);
        }
        // Drain any completed buffers and the final partially filled tail returned by waveInStop/waveInReset.
        {
            let mut recorded = self
                .recorded
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            collect_done_headers(&self.headers, next, &mut recorded);
        }
        unsafe {
            for header in self.headers.iter_mut() {
                waveInUnprepareHeader(self.device, &mut **header, size_of::<WAVEHDR>() as u32);
            }
            waveInClose(self.device);
        }
    }
}

/// Drain `WHDR_DONE` buffers that have recorded bytes in FIFO ring order starting from `next`.
fn collect_done_headers(headers: &[Box<WAVEHDR>], next: usize, out: &mut Vec<u8>) {
    let count = headers.len();
    for offset in 0..count {
        let header = &*headers[(next + offset) % count];
        if header.dwFlags & WHDR_DONE != 0 && header.dwBytesRecorded > 0 {
            let len = (header.dwBytesRecorded as usize)
                .min(header.dwBufferLength as usize)
                .min(BUFFER);
            let data = unsafe { std::slice::from_raw_parts(header.lpData.0, len) };
            out.extend_from_slice(data);
        }
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        if self.worker.is_some() {
            self.finish();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The WAV plumbing a Recorder relies on, without touching hardware.
    #[test]
    fn wav_wraps_pcm() {
        let wav = speech::wav(16000, &[1, 0, 255, 255]);
        assert_eq!(&wav[..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[24..28], &(16000u32).to_le_bytes());
        assert_eq!(&wav[44..], &[1, 0, 255, 255]);
    }

    #[test]
    fn wav_duration_checks_chunk_bounds() {
        let wav = speech::wav(16_000, &[0; 32]);
        assert_eq!(wav_duration(&wav), Ok(Duration::from_millis(1)));
        assert!(wav_duration(&wav[..75]).is_err());
        let mut malformed = wav.clone();
        malformed[40..44].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(wav_duration(&malformed).is_err());

        // OpenAI streaming WAV uses 0xFFFFFFFF placeholders in both RIFF and data sizes.
        let mut streaming = wav;
        streaming[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        streaming[40..44].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(wav_duration(&streaming), Ok(Duration::from_millis(1)));
        let patched = normalize_wav(streaming);
        assert_eq!(u32::from_le_bytes(patched[4..8].try_into().unwrap()), 68);
        assert_eq!(u32::from_le_bytes(patched[40..44].try_into().unwrap()), 32);
        assert_eq!(wav_duration(&patched), Ok(Duration::from_millis(1)));
    }

    #[test]
    fn voices_unsupported_needs_no_credentials() {
        let provider = SpeechProvider {
            api: SpeechApi::Soniox,
            ..Default::default()
        };
        assert_eq!(voices_draft(&provider, Some("")), Ok(Vec::new()));
    }

    #[test]
    fn collect_done_headers_preserves_partial_tail_in_ring_order() {
        let mut raw = [
            vec![10u8, 11, 12, 13],
            vec![20u8, 21, 22, 23],
            vec![30u8, 31, 32, 33],
            vec![40u8, 41, 42, 43],
        ];
        let headers = [
            // Slot 0: newer partially filled tail flushed by waveInReset (only 2 bytes recorded).
            Box::new(WAVEHDR {
                lpData: windows::core::PSTR(raw[0].as_mut_ptr()),
                dwBufferLength: raw[0].len() as u32,
                dwBytesRecorded: 2,
                dwFlags: WHDR_DONE,
                ..Default::default()
            }),
            // Slot 1: queued empty buffer returned by waveInReset.
            Box::new(WAVEHDR {
                lpData: windows::core::PSTR(raw[1].as_mut_ptr()),
                dwBufferLength: raw[1].len() as u32,
                dwBytesRecorded: 0,
                dwFlags: WHDR_DONE,
                ..Default::default()
            }),
            // Slot 2: not marked WHDR_DONE, must be ignored.
            Box::new(WAVEHDR {
                lpData: windows::core::PSTR(raw[2].as_mut_ptr()),
                dwBufferLength: raw[2].len() as u32,
                dwBytesRecorded: 4,
                dwFlags: 0,
                ..Default::default()
            }),
            // Slot 3: older completed buffer (ring cursor starts at next = 3).
            Box::new(WAVEHDR {
                lpData: windows::core::PSTR(raw[3].as_mut_ptr()),
                dwBufferLength: raw[3].len() as u32,
                dwBytesRecorded: 4,
                dwFlags: WHDR_DONE,
                ..Default::default()
            }),
        ];
        let mut out = Vec::new();
        collect_done_headers(&headers, 3, &mut out);
        assert_eq!(out, [40, 41, 42, 43, 10, 11]);
    }
}
