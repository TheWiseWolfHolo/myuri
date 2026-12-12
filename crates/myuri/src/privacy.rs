//! Device policy. This lives outside the backup file list, so restoring a
//! different account's settings can never lift the local network restriction.
use std::{fs, io, net::IpAddr, path::Path};

const POLICY: &str = "network-policy";
const ONLY: &[u8] = b"loopback-only\n";
const NORMAL: &[u8] = b"configured-destinations\n";
const DENIED: &str = "仅允许本机连接。请选择使用 127.0.0.1 或 [::1] 的渠道";

fn read(dir: &Path) -> Result<Option<bool>, String> {
    let path = dir.join(POLICY);
    match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Ok(meta) if meta.is_file() && meta.len() < 64 && !meta.is_symlink() => {}
        _ => return Err("网络限制文件不可读，已限制外部连接".into()),
    }
    match fs::read(path).as_deref() {
        Ok(ONLY) => Ok(Some(true)),
        Ok(NORMAL) => Ok(Some(false)),
        _ => Err("无法识别网络限制文件，已限制外部连接".into()),
    }
}

pub fn local_only() -> bool {
    read(&crate::config_dir()).map_or(true, |state| state.unwrap_or(false))
}

pub fn set(dir: &Path, expected: bool, value: bool) -> Result<(), String> {
    let current = read(dir)?;
    if current.unwrap_or(false) != expected {
        return Err("网络限制已在别处更改，请重新打开设置".into());
    }
    let bytes = |flag| if flag { ONLY } else { NORMAL };
    myuri_core::edit::publish(
        dir,
        &[myuri_core::edit::Change {
            name: POLICY,
            before: current.map(bytes),
            after: bytes(value),
        }],
    )
}

pub fn loopback(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|parsed| {
        matches!(parsed.scheme(), "http" | "https")
            && parsed.username().is_empty()
            && parsed.password().is_none()
            && parsed.host_str().is_some_and(|host| {
                host.trim_matches(['[', ']'])
                    .parse::<IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
            })
    })
}

pub fn check(url: &str) -> Result<(), String> {
    if !loopback(url) && local_only() {
        return Err(DENIED.into());
    }
    Ok(())
}

pub fn check_connection(loopback: bool) -> Result<(), String> {
    if !loopback && local_only() {
        return Err(DENIED.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn restored_settings_cannot_unlock_a_local_policy() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&dir).unwrap();
        assert_eq!(read(&dir).unwrap(), None);
        set(&dir, false, true).unwrap();
        fs::write(dir.join("config.toml"), "").unwrap();
        assert_eq!(read(&dir).unwrap(), Some(true));
        assert!(set(&dir, false, false).is_err());
        set(&dir, true, false).unwrap();
        assert_eq!(read(&dir).unwrap(), Some(false));
        fs::write(dir.join(POLICY), b"?").unwrap();
        assert!(read(&dir).is_err());
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn no_hostname_or_authority_tricks_in_local_mode() {
        assert!(loopback("http://127.0.0.1:8080/api"));
        assert!(loopback("https://[::1]/api"));
        for address in [
            "http://localhost",
            "http://127.0.0.1.invalid/",
            "https://127.0.0.1@remote.invalid",
            "http://10.0.0.1",
            "file:///",
        ] {
            assert!(!loopback(address));
        }
    }
}
