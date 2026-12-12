//! Publish related changes as one recoverable edit. Only the previous bytes read
//! by the caller may be replaced. A concurrent external edit invalidates the plan.
use std::{
    fs,
    io::{self, Write},
    path::{Component, Path, PathBuf},
};

pub struct Change<'a> {
    pub name: &'a str,
    pub before: Option<&'a [u8]>,
    pub after: &'a [u8],
}

fn read(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

fn destination(root: &Path, name: &str) -> Result<PathBuf, String> {
    let name = Path::new(name);
    if !name.components().all(|c| matches!(c, Component::Normal(_))) || name.as_os_str().is_empty() {
        return Err("不能写到配置目录之外".into());
    }
    let path = root.join(name);
    let mut at = root.to_path_buf();
    for component in name.components() {
        at.push(component);
        if let Ok(meta) = fs::symlink_metadata(&at) {
            if meta.is_symlink() {
                return Err("配置文件不能指向链接".into());
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                if meta.file_attributes() & 0x400 != 0 {
                    return Err("不支持重解析点".into());
                }
            }
        }
    }
    Ok(path)
}

#[derive(Default)]
struct Staged(Vec<PathBuf>);
impl Drop for Staged {
    fn drop(&mut self) {
        for file in &self.0 {
            let _ = fs::remove_file(file);
        }
    }
}
fn stage(staged: &mut Staged, path: &Path, contents: &[u8]) -> Result<PathBuf, String> {
    let temp = path.with_file_name(format!(".myuri-{}.tmp", uuid::Uuid::new_v4()));
    let mut handle = fs::File::create_new(&temp).map_err(|e| e.to_string())?;
    staged.0.push(temp.clone());
    handle
        .write_all(contents)
        .and_then(|_| handle.sync_all())
        .map_err(|e| e.to_string())?;
    Ok(temp)
}

pub fn publish(dir: &Path, files: &[Change<'_>]) -> Result<(), String> {
    ProfileEdit::begin(dir)?.publish(files)
}

/// Keep file and credential changes in one critical section, including rollback.
/// Each process takes this lock before reading the expected credential revision.
pub struct ProfileEdit {
    root: PathBuf,
    _lock: fs::File,
}

impl ProfileEdit {
    pub fn begin(dir: &Path) -> Result<Self, String> {
        let root = dir.canonicalize().map_err(|e| e.to_string())?;
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(destination(&root, ".edit.lock")?)
            .map_err(|e| e.to_string())?;
        lock.try_lock().map_err(|_| "其他窗口正在保存配置，请稍后重试")?;
        Ok(Self { root, _lock: lock })
    }

    pub fn publish(&self, files: &[Change<'_>]) -> Result<(), String> {
        let root = &self.root;
        let mut staged = Staged::default();
        let mut pending = Vec::new();
        for file in files {
            let path = destination(root, file.name)?;
            if read(&path)?.as_deref() != file.before {
                return Err("配置已在别处修改，已保留原文件。请重新打开后再编辑".into());
            }
            if file.before == Some(file.after) {
                continue;
            }
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            let next = stage(&mut staged, &path, file.after)?;
            let previous = match file.before {
                Some(bytes) => Some(stage(&mut staged, &path, bytes)?),
                None => None,
            };
            pending.push((path, next, previous, file));
        }
        for (index, (path, next, _, file)) in pending.iter().enumerate() {
            let result = read(path).and_then(|current| {
                if current.as_deref() != file.before {
                    return Err("保存时发现新版本，未覆盖".to_string());
                }
                fs::rename(next, path).map_err(|e| e.to_string())
            });
            if let Err(reason) = result {
                let mut failed = Vec::new();
                for (dest, _, backup, applied) in pending[..index].iter().rev() {
                    let restored = match read(dest) {
                        Ok(Some(value)) if value == applied.after => match backup {
                            Some(saved) => fs::rename(saved, dest).is_ok(),
                            None => fs::remove_file(dest).is_ok(),
                        },
                        _ => false,
                    };
                    if !restored {
                        if let Some(old) = backup {
                            staged.0.retain(|p| p != old);
                        }
                        failed.push(applied.name);
                    }
                }
                if !failed.is_empty() {
                    return Err(format!(
                        "{reason}。以下文件需人工核对，已保留恢复副本 {}",
                        failed.join("、")
                    ));
                }
                return Err(reason);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unpublished_pair_never_overwrites_newer_edits() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("a"), "old").unwrap();
        fs::write(dir.join("b"), "external").unwrap();
        let pair = [
            Change {
                name: "a",
                before: Some(b"old"),
                after: b"next",
            },
            Change {
                name: "b",
                before: Some(b"old"),
                after: b"next",
            },
        ];
        let edit = ProfileEdit::begin(&dir).unwrap();
        assert!(publish(&dir, &pair[..1]).is_err());
        assert!(edit.publish(&pair).is_err());
        assert!(ProfileEdit::begin(&dir).is_err());
        drop(edit);
        assert!(publish(&dir, &pair).is_err());
        assert_eq!(fs::read(dir.join("a")).unwrap(), b"old");
        assert_eq!(fs::read(dir.join("b")).unwrap(), b"external");
        publish(&dir, &pair[..1]).expect("an unrelated profile must not block this write");
        assert_eq!(fs::read(dir.join("a")).unwrap(), b"next");
        fs::remove_dir_all(dir).unwrap();
    }
}
