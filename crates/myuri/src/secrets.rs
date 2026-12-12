//! Provider API keys, kept in the Windows credential store and nowhere else.
//! Chat, image, and speech providers each have their own credential namespace
//! (`provider`, `image`, `speech`) so deleting or editing one never affects another.

use windows::Win32::Foundation::{ERROR_NOT_FOUND, FILETIME};
use windows::Win32::Security::Credentials::{
    CRED_FLAGS, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredDeleteW, CredFree, CredReadW,
    CredWriteW,
};
use windows::core::{PCWSTR, PWSTR};

use crate::win::wide;
use myuri_core::config;
use sha2::{Digest, Sha256};
use std::sync::Mutex;
use uuid::Uuid;

static MUTATION: Mutex<()> = Mutex::new(());
const PREFIX: &str = "myuri-credential-v2:";
const PART_SIZE: usize = 2400;
const MAX_PARTS: usize = 512;

#[derive(serde::Serialize, serde::Deserialize)]
struct Pointer {
    object: String,
    parts: usize,
    destination: String,
}

fn pointer(raw: &str) -> Result<Option<Pointer>, String> {
    let Some(encoded) = raw.strip_prefix(PREFIX) else {
        return Ok(None);
    };
    let pointer: Pointer = serde_json::from_str(encoded).map_err(|_| "凭据引用无效")?;
    if Uuid::parse_str(&pointer.object).is_err() || !(1..=MAX_PARTS).contains(&pointer.parts) {
        return Err("凭据分段索引无效".into());
    }
    Ok(Some(pointer))
}

fn parts(key: &str) -> Result<Vec<&str>, String> {
    if key.is_empty() || key.len() > MAX_PARTS * PART_SIZE {
        return Err("凭据为空或超过存储上限".into());
    }
    let mut result = Vec::new();
    let mut rest = key;
    while !rest.is_empty() {
        let mut end = rest.len().min(PART_SIZE);
        while !rest.is_char_boundary(end) {
            end -= 1;
        }
        let (part, tail) = rest.split_at(end);
        result.push(part);
        rest = tail;
    }
    if result.len() > MAX_PARTS {
        return Err("凭据分段过多".into());
    }
    Ok(result)
}

fn object_part(pointer: &Pointer, part: usize) -> String {
    format!("{}/{part}", pointer.object)
}

fn discard(pointer: &Pointer) -> Result<(), String> {
    for part in 0..pointer.parts {
        delete_raw("vault", &object_part(pointer, part))?;
    }
    Ok(())
}

fn binding(namespace: &str, id: &str) -> Result<Option<String>, String> {
    if id.starts_with('@') {
        return Ok(Some(id.to_owned()));
    }
    let dir = crate::config_dir();
    let problem = |e: config::Problem| e.to_string();
    Ok(match namespace {
        NS_CHAT => config::load_providers(&dir)
            .map_err(problem)?
            .into_iter()
            .find(|p| p.id == id)
            .map(|p| destination(&p.base_url, p.vertex)),
        NS_IMAGE => config::load_image_providers(&dir)
            .map_err(problem)?
            .into_iter()
            .find(|p| p.id == id)
            .map(|p| destination(&p.base_url, p.vertex)),
        NS_SPEECH => config::load_speech_providers(&dir)
            .map_err(problem)?
            .into_iter()
            .find(|p| p.id == id)
            .map(|p| destination(&p.base_url, false)),
        _ => return Err("凭据用途无效".into()),
    })
}

pub fn destination(url: &str, vertex: bool) -> String {
    format!(
        "{:x}",
        Sha256::digest(format!("{}|{vertex}", url.trim_end_matches('/')))
    )
}

pub use myuri_core::config::{NS_CHAT, NS_IMAGE, NS_SPEECH};

fn target(namespace: &str, provider: &str) -> Vec<u16> {
    wide(&format!("Myuri/{namespace}/{provider}"))
}

/// The key for a chat provider, or `None` when none is stored.
pub fn read(provider: &str) -> Option<String> {
    read_in(NS_CHAT, provider)
}

/// Read a secret from the given namespace (`provider`, `image`, or `speech`).
pub fn read_in(namespace: &str, provider: &str) -> Option<String> {
    try_read_in(namespace, provider).ok().flatten()
}

fn read_raw(namespace: &str, provider: &str) -> Result<Option<String>, String> {
    let target = target(namespace, provider);
    unsafe {
        let mut credential = std::ptr::null_mut();
        if let Err(error) = CredReadW(PCWSTR(target.as_ptr()), CRED_TYPE_GENERIC, 0, &mut credential) {
            if error.code() == ERROR_NOT_FOUND.to_hresult() {
                return Ok(None);
            }
            return Err(error.message());
        }
        let size = (*credential).CredentialBlobSize as usize;
        let ptr = (*credential).CredentialBlob;
        let key = if size == 0 || ptr.is_null() {
            None
        } else {
            let blob = std::slice::from_raw_parts(ptr, size);
            String::from_utf8(blob.to_vec()).ok()
        };
        CredFree(credential.cast());
        key.filter(|key| !key.is_empty())
            .map(Some)
            .ok_or_else(|| "已保存的凭据不可读".into())
    }
}

pub fn try_read_in(namespace: &str, id: &str) -> Result<Option<String>, String> {
    let _lock = MUTATION.lock().unwrap_or_else(|e| e.into_inner());
    let Some(raw) = read_raw(namespace, id)? else {
        return Ok(None);
    };
    let Some(p) = pointer(&raw)? else {
        let expected = read_raw("bindings", &format!("{namespace}/{id}"))?;
        if !id.starts_with('@') && (expected.is_none() || binding(namespace, id)? != expected) {
            return Err("旧凭据的接收方已改变，已暂停使用".into());
        }
        return Ok(Some(raw));
    };
    if binding(namespace, id)?.as_deref() != Some(p.destination.as_str()) {
        return Err("凭据与当前地址或认证类型不匹配，请在渠道设置中重新绑定".into());
    }
    let mut key = String::new();
    for part in 0..p.parts {
        key.push_str(&read_raw("vault", &object_part(&p, part))?.ok_or("凭据内容不完整，请重新绑定")?);
    }
    Ok(Some(key))
}

/// Pin pre-upgrade credentials without changing their value or the legacy secret.
pub fn pin_legacy(namespace: &str, id: &str, url: &str, vertex: bool) -> Result<(), String> {
    let _lock = MUTATION.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(raw) = read_raw(namespace, id)?
        && pointer(&raw)?.is_none()
    {
        let slot = format!("{namespace}/{id}");
        if read_raw("bindings", &slot)?.is_none() {
            write_raw("bindings", &slot, &destination(url, vertex))?;
        }
    }
    Ok(())
}

pub fn pin_chat(dir: &std::path::Path) -> Result<(), String> {
    let _edit = myuri_core::edit::ProfileEdit::begin(dir)?;
    pin_chat_locked(dir)
}

pub fn pin_chat_locked(dir: &std::path::Path) -> Result<(), String> {
    for provider in config::load_providers(dir).map_err(|e| e.to_string())? {
        pin_legacy(NS_CHAT, &provider.id, &provider.base_url, provider.vertex)?;
    }
    Ok(())
}

pub fn pin_profile(dir: &std::path::Path) -> Result<(), String> {
    pin_chat_locked(dir)?;
    for provider in config::load_image_providers(dir).map_err(|e| e.to_string())? {
        pin_legacy(NS_IMAGE, &provider.id, &provider.base_url, provider.vertex)?;
    }
    for provider in config::load_speech_providers(dir).map_err(|e| e.to_string())? {
        pin_legacy(NS_SPEECH, &provider.id, &provider.base_url, false)?;
    }
    Ok(())
}

pub fn has_record(namespace: &str, id: &str) -> Result<bool, String> {
    read_raw(namespace, id).map(|key| key.is_some())
}

pub fn write_in(namespace: &str, id: &str, key: &str) -> Result<(), String> {
    let dest = binding(namespace, id)?.ok_or("请先保存渠道地址，再绑定凭据")?;
    write_bound(namespace, id, key, dest)
}

pub fn write_bound(namespace: &str, id: &str, key: &str, dest: String) -> Result<(), String> {
    let _lock = MUTATION.lock().unwrap_or_else(|e| e.into_inner());
    write_locked(namespace, id, key, dest)
}

fn write_locked(namespace: &str, id: &str, key: &str, dest: String) -> Result<(), String> {
    let previous = read_raw(namespace, id)?.map(|v| pointer(&v)).transpose()?.flatten();
    let chunks = parts(key)?;
    let p = Pointer {
        object: Uuid::new_v4().to_string(),
        parts: chunks.len(),
        destination: dest,
    };
    let index = format!("{PREFIX}{}", serde_json::to_string(&p).map_err(|e| e.to_string())?);
    let result = (|| {
        for (part, chunk) in chunks.iter().enumerate() {
            write_raw("vault", &object_part(&p, part), chunk)?;
        }
        write_raw(namespace, id, &index)
    })();
    if let Err(error) = result {
        discard(&p).map_err(|cleanup| format!("{error}。未能清理新凭据分段，{cleanup}"))?;
        return Err(error);
    }
    if let Some(old) = previous
        && let Err(e) = discard(&old)
    {
        crate::applog::info!("credential storage: old object cleanup failed: {e}");
    }
    Ok(())
}

fn write_raw(namespace: &str, provider: &str, key: &str) -> Result<(), String> {
    let mut target = target(namespace, provider);
    let mut user = wide("myuri");
    let credential = CREDENTIALW {
        Flags: CRED_FLAGS(0),
        Type: CRED_TYPE_GENERIC,
        TargetName: PWSTR(target.as_mut_ptr()),
        Comment: PWSTR::null(),
        LastWritten: FILETIME::default(),
        CredentialBlobSize: key.len() as u32,
        CredentialBlob: key.as_ptr().cast_mut(),
        Persist: CRED_PERSIST_LOCAL_MACHINE,
        AttributeCount: 0,
        Attributes: std::ptr::null_mut(),
        TargetAlias: PWSTR::null(),
        UserName: PWSTR(user.as_mut_ptr()),
    };
    unsafe { CredWriteW(&credential, 0) }.map_err(|error| error.message())
}

pub fn delete_in(namespace: &str, provider: &str) -> Result<bool, String> {
    let _lock = MUTATION.lock().unwrap_or_else(|e| e.into_inner());
    let Some(raw) = read_raw(namespace, provider)? else {
        return Ok(false);
    };
    let previous = pointer(&raw)?;
    let removed = delete_raw(namespace, provider)?;
    // The credential is already gone. A cleanup error cannot roll back its
    // deletion, so it must not ask the caller to resurrect the channel.
    if let Err(error) = delete_raw("bindings", &format!("{namespace}/{provider}")) {
        crate::applog::info!("credential storage: binding cleanup failed: {error}");
    }
    if let Some(old) = previous && let Err(error) = discard(&old) {
        crate::applog::info!("credential storage: deleted object cleanup failed: {error}");
    }
    Ok(removed)
}

fn delete_raw(namespace: &str, provider: &str) -> Result<bool, String> {
    let target = target(namespace, provider);
    match unsafe { CredDeleteW(PCWSTR(target.as_ptr()), CRED_TYPE_GENERIC, 0) } {
        Ok(()) => Ok(true),
        Err(error) if error.code() == ERROR_NOT_FOUND.to_hresult() => Ok(false),
        Err(error) => Err(error.message()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn chunks_preserve_utf8_and_stay_below_windows_limit() {
        let key = "测a".repeat(3000);
        let values = parts(&key).unwrap();
        assert!(values.iter().all(|v| v.len() <= PART_SIZE));
        assert_eq!(values.concat(), key);
        assert!(parts("").is_err());
        assert!(pointer("myuri-credential-v2:bad").is_err());
        assert_ne!(
            destination("https://one.invalid", false),
            destination("https://two.invalid", false)
        );
        assert_ne!(
            destination("https://one.invalid", true),
            destination("https://one.invalid", false)
        );
    }
}
