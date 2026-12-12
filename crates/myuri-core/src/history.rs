//! Saved conversations: one JSON file each in `history\`, plus an index of
//! their summaries so that listing them does not read every file.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use serde::{Deserialize, Serialize};

use crate::config::{ImageProvider, ModelRef, Provider, Purpose, SpeechProvider};

pub const HISTORY_DIR: &str = "history";
const INDEX_FILE: &str = "index.json";
static WRITES: Mutex<()> = Mutex::new(());
static NEXT_PARTIAL: AtomicU64 = AtomicU64::new(0);

fn lock_writes() -> MutexGuard<'static, ()> {
    WRITES.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Native editor launches and the tray app have separate writer threads.
/// Keep a single file lock while comparing revisions and updating both files.
fn acquire_directory(dir: &Path) -> io::Result<fs::File> {
    let root = folder(dir);
    fs::create_dir_all(&root)?;
    let file = fs::OpenOptions::new()
        .create(true).truncate(false).read(true).write(true)
        .open(root.join(".writer.lock"))?;
    file.lock()?;
    Ok(file)
}

// An interrupted writer must leave either a matching index or no index. The
// latter is rebuilt from the authoritative conversation files under the lock.
fn invalidate_index(dir: &Path) -> io::Result<()> {
    match fs::remove_file(folder(dir).join(INDEX_FILE)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Batch restore publishes many files under this one lock, then rebuilds.
pub(crate) fn lock_directory(dir: &Path) -> io::Result<fs::File> {
    let lock = acquire_directory(dir)?;
    invalidate_index(dir)?;
    Ok(lock)
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// "user" or "assistant".
    pub role: String,
    /// Always assigned on submit, never inferred from a neighbouring reply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<Receipt>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub thoughts: String,
    /// Pictures sent with a user message, as MIME type and base64 data.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pictures: Vec<(String, String)>,
    /// Files of pictures the assistant generated.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shots: Vec<String>,
    /// Tools the assistant called in this message.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub calls: Vec<SavedCall>,
    /// Synthesized audio card produced in direct speech mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<SavedAudio>,
}

/// The destination is an opaque identity, never a URL, token or header.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Receipt {
    pub operation: u64,
    pub purpose: Option<Purpose>,
    pub source: String,
    pub model: String,
    pub destination: String,
    pub reasoning: Option<crate::config::Reasoning>,
    pub status: Status,
    pub usage: Option<Usage>,
    pub edited: bool,
    pub excluded: bool,
    pub instruction: String,
    pub new_material: bool,
    /// A material sequence has its own scope even if its first message is deleted.
    pub scope: u64,
    pub assistant_revision: String,
    pub parameters: String,
    pub estimated_tokens: Option<u64>,
    pub input_count: usize,
    pub tool_count: usize,
    pub picture_count: usize,
    pub timings: Timing,
}

/// Monotonic durations relative to submit. No absolute times or payloads.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Timing {
    pub dispatched_ms: Option<u64>,
    pub first_event_ms: Option<u64>,
    pub first_text_ms: Option<u64>,
    pub finished_ms: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Usage {
    /// USD per million tokens, frozen at generation time. Old messages with
    /// no recorded rates must never inherit today's catalog prices.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rates: Option<ReferenceRates>,
    pub cache_write: Option<u64>,
    pub thinking: Option<u64>,
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub cached: Option<u64>,
    pub model: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReferenceRates {
    // Decimal strings preserve the original catalog precision in saved history.
    pub input: String,
    pub output: String,
}

impl ReferenceRates {
    pub fn from_info(info: &crate::catalog::ModelInfo) -> Option<Self> {
        let (input, output) = (info.cost_in?, info.cost_out?);
        if !input.is_finite() || !output.is_finite() || input < 0. || output < 0. {
            return None;
        }
        Some(Self { input: input.to_string(), output: output.to_string() })
    }
}

impl Receipt {
    pub fn estimated_usd(&self) -> Option<f64> {
        let usage = self.usage.as_ref()?;
        let rates = usage.rates.as_ref()?;
        if self.picture_count != 0 || usage.cached.unwrap_or(0) != 0 || usage.cache_write.unwrap_or(0) != 0 {
            return None;
        }
        let input = rates.input.parse::<f64>().ok()?;
        let output = rates.output.parse::<f64>().ok()?;
        let total = (usage.input? as f64 * input
            + usage.output?.checked_add(usage.thinking.unwrap_or(0))? as f64 * output) / 1e6;
        (input >= 0. && output >= 0. && total.is_finite()).then_some(total)
    }
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    #[default]
    Unconfirmed,
    Complete,
    Stopped,
    Failed,
    Partial,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Self::Complete => "已完成",
            Self::Stopped => "已停止等待",
            Self::Failed => "未完成",
            Self::Partial => "部分结果",
            Self::Unconfirmed => "结果待确认",
        }
    }
}

/// A saved direct-TTS audio card.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedAudio {
    pub path: String,
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub summary: String,
}

/// A tool call and how it ended.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SavedCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub echo: Option<String>,
    /// What went back to the model.
    #[serde(default)]
    pub result: String,
    #[serde(default)]
    pub failed: bool,
    #[serde(default)]
    pub unknown: bool,
    #[serde(default)]
    pub denied: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Conversation {
    pub id: String,
    pub assistant: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assistant_id: Option<String>,
    #[serde(default)]
    pub revision: u64,
    /// `provider/model` it was last answered by.
    #[serde(default)]
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purpose: Option<Purpose>,
    /// Seconds since 1970.
    pub created: u64,
    pub updated: u64,
    pub messages: Vec<Entry>,
}

/// What a list of conversations shows.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Summary {
    pub id: String,
    pub assistant: String,
    #[serde(default)]
    pub model: String,
    pub title: String,
    pub updated: u64,
    pub messages: usize,
}

impl Conversation {
    /// Resolve a saved reference in its original channel list.
    pub fn resume_model(
        &self,
        chat: &[Provider],
        images: &[ImageProvider],
        speech: &[SpeechProvider],
    ) -> Option<(Purpose, ModelRef)> {
        let reference = ModelRef::parse(&self.model)?;
        let chat = chat.iter().find(|p| p.enabled && p.id == reference.provider);
        let has_image = images.iter().any(|p| {
            p.enabled && p.id == reference.provider && p.models.contains(&reference.model)
        });
        let purpose = self.purpose.unwrap_or_else(|| {
            let image_reply = self.messages.iter().rev().find(|entry| entry.role == "assistant")
                .is_some_and(|entry| !entry.shots.is_empty());
            if image_reply || (has_image && chat.is_none_or(|p| !p.models.contains(&reference.model))) {
                Purpose::Images
            } else {
                Purpose::Chat
            }
        });
        let exists = match purpose {
            Purpose::Chat => chat.is_some(),
            Purpose::Images => has_image,
            Purpose::Speech => speech.iter().any(|p| {
                p.enabled && p.id == reference.provider && p.tts_models.contains(&reference.model)
            }),
        };
        exists.then_some((purpose, reference))
    }

    /// The first thing the user said, cut to one short line.
    pub fn title(&self) -> String {
        let first = self.messages.iter().find(|entry| entry.role == "user");
        let line = first.map(|entry| entry.text.trim()).unwrap_or_default();
        let line = line.lines().next().unwrap_or_default().trim();
        if line.is_empty() {
            return if first.is_some_and(|entry| !entry.pictures.is_empty()) { "图片".into() } else { "对话".into() };
        }
        let mut chars = line.chars();
        let mut title: String = chars.by_ref().take(48).collect();
        if chars.next().is_some() {
            title.push('…');
        }
        title
    }

    pub fn summary(&self) -> Summary {
        Summary {
            id: self.id.clone(),
            assistant: self.assistant.clone(),
            model: self.model.clone(),
            title: self.title(),
            updated: self.updated,
            messages: self.messages.len(),
        }
    }
}

/// An id that sorts by time and is safe as a file name.
pub fn new_id(millis: u128) -> String {
    format!("{millis:014}")
}

/// Keep the readable timestamp prefix and disambiguate concurrent creations.
pub fn unique_id() -> String {
    use chacha20poly1305::aead::{OsRng, rand_core::RngCore};
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default().as_millis();
    format!("{}-{:016x}", new_id(millis), OsRng.next_u64())
}

fn folder(dir: &Path) -> PathBuf {
    dir.join(HISTORY_DIR)
}

pub fn valid_id(id: &str) -> bool {
    if id.is_empty() || id.len() > 128 || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        return false;
    }
    let lower = id.to_ascii_lowercase();
    !matches!(lower.as_str(), "index" | "con" | "nul" | "prn" | "aux")
        && !matches!(lower.as_bytes(), [b'c', b'o', b'm', b'0'..=b'9'] | [b'l', b'p', b't', b'0'..=b'9'])
}

fn file(dir: &Path, id: &str) -> Option<PathBuf> {
    valid_id(id).then(|| folder(dir).join(format!("{id}.json")))
}

fn read_index(dir: &Path) -> Option<BTreeMap<String, Summary>> {
    let text = fs::read_to_string(folder(dir).join(INDEX_FILE)).ok()?;
    serde_json::from_str(&text).ok()
}

fn write_index(dir: &Path, index: &BTreeMap<String, Summary>) -> io::Result<()> {
    replace(&folder(dir).join(INDEX_FILE), serde_json::to_string(index)?.as_bytes())
}

/// Write through a temporary file, so a crash never leaves half a file.
fn replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let (partial, mut output) = loop {
        let sequence = NEXT_PARTIAL.fetch_add(1, Ordering::Relaxed);
        let partial = path.with_extension(format!("{}.{sequence}.tmp", std::process::id()));
        match fs::OpenOptions::new().write(true).create_new(true).open(&partial) {
            Ok(output) => break (partial, output),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    };
    let written = output.write_all(bytes);
    drop(output);
    let result = written.and_then(|()| fs::rename(&partial, path));
    if result.is_err() {
        let _ = fs::remove_file(&partial);
    }
    result
}

/// Summaries rebuilt from the conversation files themselves.
fn scan(dir: &Path) -> BTreeMap<String, Summary> {
    let Ok(entries) = fs::read_dir(folder(dir)) else { return BTreeMap::new() };
    entries
        .flatten()
        .filter(|entry| entry.file_name() != INDEX_FILE)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("json")))
        .filter_map(|path| load(dir, path.file_stem()?.to_str()?))
        .map(|conversation| (conversation.id.clone(), conversation.summary()))
        .collect()
}

/// Rebuild from the actual contents of the merged directory after an import.
pub fn rebuild_index(dir: &Path) -> io::Result<()> {
    let _guard = lock_writes();
    if !folder(dir).try_exists()? { return Ok(()); }
    let _directory = lock_directory(dir)?;
    rebuild_locked(dir)
}

/// Caller holds the directory lock from before the first imported write.
pub(crate) fn rebuild_locked(dir: &Path) -> io::Result<()> {
    write_index(dir, &scan(dir))
}

pub fn save(dir: &Path, conversation: &Conversation) -> io::Result<()> {
    if !valid_id(&conversation.id) {return Err(io::ErrorKind::InvalidInput.into());}
    let _guard = lock_writes();
    let _directory = acquire_directory(dir)?;
    persist(dir, conversation)
}

fn persist(dir: &Path, conversation: &Conversation) -> io::Result<()> {
    let path = file(dir, &conversation.id).ok_or(io::ErrorKind::InvalidInput)?;
    if path.with_extension("deleted").try_exists()? {
        return Err(io::Error::new(io::ErrorKind::NotFound, "对话已删除，未再次保存"));
    }
    let bytes = serde_json::to_vec(conversation)?;
    let summary = conversation.summary();
    let index = read_index(dir);
    if index.as_ref().and_then(|items| items.get(&conversation.id)) == Some(&summary) {
        return replace(&path, &bytes);
    }
    let mut index = index.unwrap_or_else(|| scan(dir));
    index.insert(conversation.id.clone(), summary);
    invalidate_index(dir)?;
    replace(&path, &bytes)?;
    write_index(dir, &index)
}

/// Compare and write in one critical section. An independent editor gets a
/// new file on conflict, never an implicit overwrite of the other window.
pub fn commit(dir: &Path, conversation: &mut Conversation) -> io::Result<()> {
    let _guard = lock_writes();
    let path = file(dir, &conversation.id).ok_or(io::ErrorKind::InvalidInput)?;
    let _directory = acquire_directory(dir)?;
    if path.with_extension("deleted").try_exists()? {
        return Err(io::Error::new(io::ErrorKind::NotFound, "对话已删除，未再次保存"));
    }
    if path.try_exists()? {
        let previous = load(dir, &conversation.id).ok_or(io::ErrorKind::InvalidData)?;
        if previous.revision != conversation.revision {
            conversation.id = unique_id();
            conversation.revision = 0;
        }
    } else if conversation.revision != 0 {
        return Err(io::Error::new(io::ErrorKind::NotFound, "原会话已移除，未再次保存"));
    }
    conversation.revision = conversation.revision.checked_add(1).ok_or(io::ErrorKind::InvalidData)?;
    persist(dir, conversation)
}

#[cfg(test)]
thread_local! { static BODY_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

pub fn load(dir: &Path, id: &str) -> Option<Conversation> {
    let path = file(dir, id)?;
    if path.with_extension("deleted").try_exists().ok()? { return None; }
    let text = fs::read_to_string(path).ok()?;
    #[cfg(test)]
    BODY_READS.set(BODY_READS.get() + 1);
    serde_json::from_str::<Conversation>(&text).ok().filter(|saved| saved.id == id)
}

pub fn delete(dir: &Path, id: &str) -> io::Result<()> {
    let _guard = lock_writes();
    let path = file(dir, id).ok_or(io::ErrorKind::InvalidInput)?;
    let _directory = acquire_directory(dir)?;
    let mut index = read_index(dir).unwrap_or_else(|| scan(dir));
    let marker = path.with_extension("deleted");
    let existed = marker.try_exists()?;
    invalidate_index(dir)?;
    if !existed { replace(&marker, b"")?; }
    if let Err(error) = fs::remove_file(&path)
        && error.kind() != io::ErrorKind::NotFound {
        if !existed { fs::remove_file(marker)?; }
        return Err(error);
    }
    index.remove(id);
    write_index(dir, &index)
}

/// Every saved conversation, newest first.
pub fn list(dir: &Path) -> Vec<Summary> {
    let index = read_index(dir).unwrap_or_else(|| {
        let _guard = lock_writes();
        if !folder(dir).exists() { return BTreeMap::new(); }
        let Ok(_directory) = acquire_directory(dir) else { return scan(dir); };
        read_index(dir).unwrap_or_else(|| {
            let index = scan(dir);
            let _ = write_index(dir, &index);
            index
        })
    });
    let mut summaries: Vec<Summary> = index.into_values().collect();
    summaries.sort_by(|a, b| b.updated.cmp(&a.updated).then_with(|| b.id.cmp(&a.id)));
    summaries
}

/// How long ago `then` was, in words.
pub fn ago(now: u64, then: u64) -> String {
    let seconds = now.saturating_sub(then);
    match seconds {
        0..60 => "刚刚".into(),
        60..3600 => format!("{} 分钟前", seconds / 60),
        3600..86_400 => format!("{} 小时前", seconds / 3600),
        86_400..172_800 => "昨天".into(),
        172_800..2_592_000 => format!("{} 天前", seconds / 86_400),
        2_592_000..31_536_000 => format!("{} 个月前", seconds / 2_592_000),
        _ => format!("{} 年前", seconds / 31_536_000),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimates_keep_the_recorded_rates_and_omit_unpriced_components() {
        let mut receipt = Receipt {
            usage: Some(Usage {
                input: Some(1000), output: Some(80), thinking: Some(20),
                rates: Some(ReferenceRates { input: "1".into(), output: "10".into() }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let saved = serde_json::to_vec(&receipt).unwrap();
        assert_eq!(serde_json::from_slice::<Receipt>(&saved).unwrap().estimated_usd(), Some(0.002));
        receipt.picture_count = 1;
        assert_eq!(receipt.estimated_usd(), None);
        receipt.picture_count = 0;
        receipt.usage.as_mut().unwrap().cache_write = Some(1);
        assert_eq!(receipt.estimated_usd(), None);
        let old: Receipt = serde_json::from_str(r#"{"usage":{"input":25,"output":100}}"#).unwrap();
        assert_eq!(old.estimated_usd(), None);
    }

    fn sample(id: &str, updated: u64, text: &str) -> Conversation {
        Conversation {
            id: id.into(),
            assistant: "翻译".into(),
            assistant_id: None,
            revision: 0,
            model: "a/b".into(),
            purpose: None,
            created: updated,
            updated,
            messages: vec![
                Entry { role: "user".into(), text: text.into(), ..Default::default() },
                Entry { role: "assistant".into(), text: "好".into(), thoughts: "想".into(), ..Default::default() },
            ],
        }
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("myuri-history-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn listing_ten_thousand_summaries_reads_no_transcript_until_selection() {
        use std::time::Instant;
        let dir = scratch("summary-scale");
        fs::create_dir_all(folder(&dir)).unwrap();
        let mut long = sample("selected", 10_000, "");
        long.messages = (0..1_000).map(|i| Entry {
            role: if i % 2 == 0 { "user" } else { "assistant" }.into(),
            text: "样".repeat(200),
            ..Default::default()
        }).collect();
        let body = serde_json::to_vec(&long).unwrap();
        replace(&file(&dir, "selected").unwrap(), &body).unwrap();
        let mut index: BTreeMap<_, _> = (0..9_999).map(|n| {
            let summary = sample(&new_id(n), n as u64, "摘要").summary();
            (summary.id.clone(), summary)
        }).collect();
        index.insert(long.id.clone(), long.summary());
        write_index(&dir, &index).unwrap();
        let index_bytes = fs::metadata(folder(&dir).join(INDEX_FILE)).unwrap().len();
        BODY_READS.set(0);
        let started = Instant::now();
        let listed = list(&dir);
        let summaries_us = started.elapsed().as_micros();
        assert_eq!(listed.len(), 10_000);
        assert_eq!(listed[0].id, "selected");
        assert_eq!(BODY_READS.get(), 0);
        let started = Instant::now();
        let loaded = load(&dir, &listed[0].id).unwrap();
        let selection_us = started.elapsed().as_micros();
        assert_eq!(loaded, long);
        assert_eq!(BODY_READS.get(), 1);
        eprintln!("history: 10000 summaries, {index_bytes} B, {summaries_us} us, 0 body reads; select 500 turns/200000 chars, {} B, {selection_us} us, 1 body read", body.len());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn interrupted_publication_recovers_updates_and_honors_tombstones() {
        let dir = scratch("interrupted");
        save(&dir, &sample("one", 1, "initial")).unwrap();
        save(&dir, &sample("two", 2, "deleted")).unwrap();
        {
            let _lock = lock_directory(&dir).unwrap();
            assert!(!folder(&dir).join(INDEX_FILE).exists());
            replace(&file(&dir, "one").unwrap(), &serde_json::to_vec(&sample("one", 3, "updated")).unwrap()).unwrap();
            replace(&folder(&dir).join("two.deleted"), b"").unwrap();
            // Simulated process exit before unlink of the second body or index publication.
        }
        assert!(load(&dir, "two").is_none());
        let after = list(&dir);
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].title, "updated");
        assert_eq!(read_index(&dir).unwrap(), scan(&dir));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn deleting_before_first_save_rejects_the_late_writer() {
        let dir = scratch("delete-first");
        delete(&dir, "pending").unwrap();
        let mut late = sample("pending", 1, "late");
        assert_eq!(commit(&dir, &mut late).unwrap_err().kind(), io::ErrorKind::NotFound);
        assert!(list(&dir).is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn old_writer_cannot_resurrect_a_deleted_conversation_or_overwrite_a_newer_edit() {
        let dir = scratch("revision");
        let mut original = sample(&unique_id(), 1, "one");
        commit(&dir, &mut original).unwrap();
        let mut branch = original.clone();
        original.messages[0].text = "two".into();
        commit(&dir, &mut original).unwrap();
        branch.messages[0].text = "other".into();
        commit(&dir, &mut branch).unwrap();
        assert_ne!(original.id, branch.id);
        assert_eq!(load(&dir, &original.id).unwrap().title(), "two");
        delete(&dir, &original.id).unwrap();
        assert_eq!(commit(&dir, &mut original).unwrap_err().kind(), io::ErrorKind::NotFound);
        assert!(load(&dir, &original.id).is_none());
        assert_eq!(list(&dir)[0].title, "other");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn conversations_round_trip_and_list_newest_first() {
        let dir = scratch("roundtrip");
        save(&dir, &sample("00000000000001", 10, "first\nsecond line")).unwrap();
        save(&dir, &sample("00000000000002", 30, "later")).unwrap();
        assert_eq!(load(&dir, "00000000000001").unwrap(), sample("00000000000001", 10, "first\nsecond line"));
        let listed = list(&dir);
        assert_eq!(listed.iter().map(|s| s.title.as_str()).collect::<Vec<_>>(), ["later", "first"]);
        assert_eq!(listed[0].messages, 2);
        // Saving again replaces, it does not add.
        save(&dir, &sample("00000000000001", 40, "first")).unwrap();
        assert_eq!(list(&dir).len(), 2);
        assert_eq!(list(&dir)[0].id, "00000000000001");
        delete(&dir, "00000000000002").unwrap();
        delete(&dir, "00000000000002").unwrap();
        assert_eq!(list(&dir).len(), 1);
        assert!(load(&dir, "00000000000002").is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_lost_index_is_rebuilt() {
        let dir = scratch("index");
        save(&dir, &sample("00000000000001", 10, "kept")).unwrap();
        fs::write(folder(&dir).join(INDEX_FILE), "not json").unwrap();
        assert_eq!(list(&dir)[0].title, "kept");
        fs::remove_file(folder(&dir).join(INDEX_FILE)).unwrap();
        let partial = serde_json::to_vec(&sample("partial", 30, "uncommitted")).unwrap();
        fs::write(folder(&dir).join("partial.1.tmp"), partial).unwrap();
        assert_eq!(list(&dir).len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_creates_and_deletes_keep_the_index_complete() {
        const COUNT: u64 = 12;
        let dir = scratch("concurrent");
        for n in 0..COUNT {
            save(&dir, &sample(&format!("old-{n}"), n, "old")).unwrap();
        }
        let start = std::sync::Barrier::new(COUNT as usize * 2);
        std::thread::scope(|scope| {
            for n in 0..COUNT {
                let (dir, start) = (&dir, &start);
                scope.spawn(move || {
                    start.wait();
                    save(dir, &sample(&format!("new-{n}"), n, "new")).unwrap();
                });
                scope.spawn(move || {
                    start.wait();
                    delete(dir, &format!("old-{n}")).unwrap();
                });
            }
        });
        assert_eq!(read_index(&dir).unwrap(), scan(&dir));
        let index = list(&dir);
        assert_eq!(index.len(), COUNT as usize);
        assert!(index.iter().all(|entry| entry.id.starts_with("new-")));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ids_cannot_leave_the_folder() {
        let dir = scratch("ids");
        assert!(load(&dir, "../config").is_none());
        assert!(!valid_id("Index"));
        assert!(!valid_id("NUL"));
        assert!(!valid_id("com1"));
        assert!(valid_id(&unique_id()));
        assert!(save(&dir, &sample("..\\x", 1, "x")).is_err());
        assert_eq!(new_id(1_763_568_000_123), "01763568000123");
    }

    #[test]
    fn titles_and_ages_read_naturally() {
        let long = "字".repeat(60);
        assert_eq!(sample("1", 1, &long).title().chars().count(), 49);
        let mut picture = sample("1", 1, "");
        picture.messages[0].pictures.push(("image/png".into(), "x".into()));
        assert_eq!(picture.title(), "图片");
        assert_eq!(ago(100, 90), "刚刚");
        assert_eq!(ago(4000, 100), "1 小时前");
        assert_eq!(ago(200_000, 100), "2 天前");
    }

    #[test]
    fn reopening_history_keeps_same_id_channels_independent() {
        let mut history = sample("1", 1, "prompt");
        let chat = crate::config::parse_providers("[[provider]]\nid = 'a'\nbase_url = 'https://example.test'\nmodels = ['b']").unwrap();
        let image = [ImageProvider {
            id: "a".into(), models: vec!["b".into()], ..ImageProvider::default()
        }];
        let speech = [SpeechProvider {
            id: "a".into(), tts_models: vec!["b".into()], ..SpeechProvider::default()
        }];
        let reference = ModelRef { provider: "a".into(), model: "b".into() };
        let json = serde_json::to_string(&history).unwrap();
        let legacy: Conversation = serde_json::from_str(&json).unwrap();
        assert_eq!(legacy.purpose, None);
        assert_eq!(legacy.resume_model(&chat, &image, &speech), Some((Purpose::Chat, reference.clone())));
        history.messages[1].shots.push("sample.png".into());
        assert_eq!(history.resume_model(&chat, &image, &speech), Some((Purpose::Images, reference.clone())));
        assert!(history.resume_model(&chat, &[], &speech).is_none());
        history.purpose = Some(Purpose::Speech);
        let saved: Conversation = serde_json::from_str(&serde_json::to_string(&history).unwrap()).unwrap();
        assert_eq!(saved.resume_model(&chat, &image, &speech), Some((Purpose::Speech, reference)));
        assert!(saved.resume_model(&chat, &image, &[]).is_none());
    }
}
