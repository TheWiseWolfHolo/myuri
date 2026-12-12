//! Local sources are identified by letters. Only reviewed excerpts cross the request boundary.
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fs,
    io::Read,
    path::{Path, PathBuf},
};

const MAX_BYTES: u64 = 32 * 1024 * 1024;
pub const MAX_CHARS: usize = 100_000;

#[derive(Clone)]
pub struct Excerpt {
    pub id: String,
    pub path: PathBuf,
    pub digest: [u8; 32],
    pub text: String,
    pub source: String,
}

impl Excerpt {
    pub fn unchanged(&self) -> bool {
        read_local(&self.path)
            .is_ok_and(|bytes| self.digest == <[u8; 32]>::from(Sha256::digest(bytes)))
    }
}

pub fn read_local(path: &Path) -> Result<Vec<u8>, String> {
    let meta = fs::symlink_metadata(path).map_err(|_| "无法取得文件信息")?;
    if !meta.is_file() || meta.is_symlink() {
        return Err("只读取选定的普通文件，不读取目录或链接".into());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & (0x400 | 0x1000 | 0x40000 | 0x400000) != 0 {
            return Err("未读取链接或云端占位文件，请先在本机选择本地副本".into());
        }
    }
    if meta.len() > MAX_BYTES {
        return Err("单个文件超过 32 MiB，请先选取较小的部分".into());
    }
    let mut body = Vec::new();
    fs::File::open(path)
        .map_err(|_| "文件无法打开")?
        .take(MAX_BYTES + 1)
        .read_to_end(&mut body)
        .map_err(|_| "文件读取失败")?;
    if body.len() as u64 > MAX_BYTES {
        return Err("文件读取期间大小超过限制".into());
    }
    Ok(body)
}

pub fn ranges(spec: &str, count: u32, limit: usize) -> Result<BTreeSet<u32>, String> {
    let mut indices = BTreeSet::new();
    if spec.len() > 2048 {
        return Err("选取范围表达式过长".into());
    }
    if count == 0 {
        return Err("文件中没有可读取的内容".into());
    }
    for term in spec.split([',', '，']) {
        let (a, b) = term.split_once('-').unwrap_or((term, term));
        let parse = |s: &str| {
            s.trim()
                .parse::<u32>()
                .map_err(|_| "请填写范围，比如 1-3,5")
        };
        let (first, last) = if term.trim() == "*" {
            (1, count)
        } else {
            (parse(a)?, parse(b)?)
        };
        if first == 0 || last < first || last > count {
            return Err(format!("可用范围为 1 到 {count}"));
        }
        if (last - first) as usize >= limit {
            return Err(format!("一次最多选 {limit} 项"));
        }
        indices.extend(first..=last);
        if indices.len() > limit {
            return Err(format!("一次最多选 {limit} 项"));
        }
    }
    Ok(indices)
}

pub struct Review {
    pub items: Vec<Excerpt>,
    pub issues: Vec<String>,
    /// Include failed requested pages so a stale success from another mode
    /// cannot stay checked when the reader saw a failure.
    pub requested: BTreeSet<String>,
}

pub fn pages(
    path: &Path,
    label: char,
    bytes: &[u8],
    count: u32,
    spec: &str,
    mode: &str,
    mut extract: impl FnMut(u32) -> Result<String, String>,
) -> Result<Review, String> {
    let digest: [u8; 32] = Sha256::digest(bytes).into();
    let mut batch = Review {
        items: Vec::new(),
        issues: Vec::new(),
        requested: BTreeSet::new(),
    };
    let mut remaining = MAX_CHARS;
    for page in ranges(spec, count, 20)? {
        let id = format!("{label}{page}");
        batch.requested.insert(id.clone());
        let source = format!("{label} 第 {page}/{count} 页{mode}");
        let text = match extract(page) {
            Err(reason) => {
                batch.issues.push(format!("{source} {reason}"));
                continue;
            }
            Ok(text) if text.trim().is_empty() => {
                let help = if mode.is_empty() {
                    "未读到文字，可试本地 OCR"
                } else {
                    "未识别到文字，请核对原页"
                };
                batch.issues.push(format!("{source} {help}"));
                continue;
            }
            Ok(text) => text,
        };
        remaining = remaining
            .checked_sub(text.chars().count())
            .ok_or("内容超过 10 万字，请缩小范围")?;
        batch.items.push(Excerpt {
            id,
            path: path.to_owned(),
            digest,
            text,
            source,
        });
    }
    Ok(batch)
}

struct PageText(String);
impl std::io::Write for PageText {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if data.len() + self.0.len() > MAX_CHARS * 4 {
            return Err(std::io::ErrorKind::FileTooLarge.into());
        }
        self.0
            .push_str(std::str::from_utf8(data).map_err(|_| std::io::ErrorKind::InvalidData)?);
        Ok(data.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub fn select(
    path: &Path,
    label: char,
    spec: &str,
    cancelled: impl Fn() -> bool,
) -> Result<Review, String> {
    let bytes = read_local(path)?;
    if cancelled() {
        return Err("已停止".into());
    }
    if path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"))
    {
        // The parser uses panicking conversions in several unsupported PDF
        // operators. A bad page must not destroy the user's other excerpts.
        let (doc, count) = std::panic::catch_unwind(|| {
            let doc = pdf_extract::Document::load_mem(&bytes)
                .map_err(|_| "PDF 无法解析，请检查文件和密码保护")?;
            if doc.is_encrypted() {
                return Err("文件已加密，未读取正文");
            }
            let count = doc.get_pages().len() as u32;
            Ok((doc, count))
        })
        .map_err(|_| "无法解析 PDF 结构，可尝试本地 OCR")??;
        return pages(path, label, &bytes, count, spec, "", |page| {
            if cancelled() {
                return Err("已停止".into());
            }
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut content = PageText(String::new());
                let mut output =
                    pdf_extract::PlainTextOutput::new(&mut content as &mut dyn std::io::Write);
                pdf_extract::output_doc_page(&doc, &mut output, page)
                    .map_err(|_| "文本层解析失败，可改用本地 OCR".to_string())?;
                Ok(content.0)
            }))
            .map_err(|_| "文本层不受支持，可改用本地 OCR".to_string())?
        });
    }
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| "此文件不是 UTF-8 文字或 PDF，未读取正文")?
        .trim_start_matches('\u{feff}');
    if text.contains('\0') {
        return Err("二进制文件不能作为正文".into());
    }
    let chosen = ranges(spec, text.split_inclusive('\n').count() as u32, 50_000)?;
    let digest: [u8; 32] = Sha256::digest(&bytes).into();
    let mut batch = Review {
        items: Vec::new(),
        issues: Vec::new(),
        requested: BTreeSet::new(),
    };
    let mut start = 0;
    let mut prev = 0;
    let mut current = String::new();
    let mut chars = 0;
    let mut append = |start: u32, prev: u32, text: String| -> Result<(), String> {
        if batch.items.len() >= 200 {
            return Err("一次最多预览 200 个独立片段".into());
        }
        let id = format!("{label}{start}");
        batch.requested.insert(id.clone());
        batch.items.push(Excerpt {
            id,
            path: path.to_owned(),
            digest,
            text,
            source: format!("{label} 第 {start}–{prev} 行"),
        });
        Ok(())
    };
    let mut lines = text.split_inclusive('\n');
    for line in chosen {
        if cancelled() {
            return Err("已停止".into());
        }
        let part = lines.nth((line - prev - 1) as usize).ok_or("行号已失效")?;
        if start > 0 && prev + 1 != line {
            append(start, prev, std::mem::take(&mut current))?;
            start = 0;
        }
        if start == 0 {
            start = line;
        }
        chars += part.chars().count();
        if chars > MAX_CHARS {
            return Err("内容超过 10 万字，请缩小范围".into());
        }
        current.push_str(part);
        prev = line;
    }
    append(start, prev, current)?;
    if batch.items.iter().all(|item| item.text.trim().is_empty()) {
        return Err("所选行没有正文".into());
    }
    Ok(batch)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn failed_and_blank_pages_are_visible_but_never_in_material() {
        let result = pages(
            Path::new("local.pdf"),
            'A',
            b"synthetic",
            5,
            "1-3",
            "",
            |n| match n {
                1 => Ok("  line  ".to_owned()),
                2 => Ok("".to_owned()),
                3 => Err("无法读取".to_owned()),
                _ => panic!("unselected page"),
            },
        )
        .unwrap();
        assert_eq!(result.items.len(), 1);
        assert_eq!(result.items[0].text, "  line  ");
        assert_eq!(result.issues.len(), 2);
        assert_eq!(result.requested.len(), 3);
    }

    #[test]
    fn selected_lines_keep_spacing_and_do_not_take_adjacent_lines() {
        let path = std::env::temp_dir().join(format!("{}.txt", uuid::Uuid::new_v4()));
        fs::write(&path, "skip\n  second  \r\n  third\nskip\nlast").unwrap();
        let result = select(&path, 'B', "2-3,5", || false).unwrap();
        fs::remove_file(&path).unwrap();
        assert_eq!(result.items.len(), 2);
        assert_eq!(result.items[0].text, "  second  \r\n  third\n");
        assert_eq!(result.items[1].text, "last");
        assert!(!result.items[0].unchanged());
    }

    #[test]
    fn ranges_are_bounded_and_never_silently_truncated() {
        assert_eq!(ranges("3,1-2,3", 4, 3).unwrap(), BTreeSet::from([1, 2, 3]));
        for spec in ["0", "2-1", "1-4", "*", "5", ""] {
            assert!(ranges(spec, 4, 3).is_err());
        }
    }
}
