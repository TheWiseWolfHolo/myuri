//! Windows PDF and OCR run locally on a worker. The renderer consumes the
//! same byte snapshot as text extraction, never a second open of the path.
use windows::Data::Pdf::{PdfDocument, PdfPageRenderOptions};
use windows::Graphics::Imaging::{
    BitmapAlphaMode, BitmapDecoder, BitmapEncoder, BitmapPixelFormat,
};
use windows::Media::Ocr::OcrEngine;
use windows::Storage::Streams::{DataReader, DataWriter, InMemoryRandomAccessStream};
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};

use myuri_core::documents;

struct Runtime;
impl Runtime {
    fn enter() -> Result<Self, String> {
        unsafe { RoInitialize(RO_INIT_MULTITHREADED) }
            .map_err(|_| "无法初始化 Windows 本地 PDF 组件")?;
        Ok(Self)
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        unsafe { RoUninitialize() };
    }
}

struct Pdf {
    document: PdfDocument,
    _stream: InMemoryRandomAccessStream,
}

fn dimensions(width: f32, height: f32, max_side: u32) -> Option<(u32, u32)> {
    if !width.is_finite() || !height.is_finite() || width <= 0.0 || height <= 0.0 || max_side == 0 {
        return None;
    }
    let scale = max_side.min(3000) as f32 / width.max(height);
    let (x, y) = (
        (width * scale).round() as u32,
        (height * scale).round() as u32,
    );
    (x > 0 && y > 0 && x <= max_side && y <= max_side).then_some((x, y))
}

impl Pdf {
    fn load(bytes: &[u8]) -> windows::core::Result<Self> {
        let stream = InMemoryRandomAccessStream::new()?;
        let writer = DataWriter::CreateDataWriter(&stream.GetOutputStreamAt(0)?)?;
        writer.WriteBytes(bytes)?;
        if writer.StoreAsync()?.get()? as usize != bytes.len() || !writer.FlushAsync()?.get()? {
            return Err(windows::core::Error::from(
                windows::Win32::Foundation::E_FAIL,
            ));
        }
        writer.DetachStream()?;
        stream.Seek(0)?;
        let document = PdfDocument::LoadFromStreamAsync(&stream)?.get()?;
        Ok(Self {
            document,
            _stream: stream,
        })
    }

    fn page(
        &self,
        number: u32,
        max_side: u32,
    ) -> windows::core::Result<InMemoryRandomAccessStream> {
        let page = self.document.GetPage(
            number
                .checked_sub(1)
                .ok_or(windows::Win32::Foundation::E_INVALIDARG)?,
        )?;
        let size = page.Size()?;
        let (width, height) = dimensions(size.Width, size.Height, max_side)
            .ok_or(windows::Win32::Foundation::E_INVALIDARG)?;
        let options = PdfPageRenderOptions::new()?;
        options.SetDestinationWidth(width)?;
        options.SetDestinationHeight(height)?;
        options.SetBitmapEncoderId(BitmapEncoder::PngEncoderId()?)?;
        let target = InMemoryRandomAccessStream::new()?;
        page.RenderWithOptionsToStreamAsync(&target, &options)?
            .get()?;
        page.Close()?;
        target.Seek(0)?;
        Ok(target)
    }

    fn recognize(
        &self,
        number: u32,
        engine: &OcrEngine,
        tabular: bool,
    ) -> windows::core::Result<String> {
        let stream = self.page(number, OcrEngine::MaxImageDimension()?)?;
        let decoder = BitmapDecoder::CreateAsync(&stream)?.get()?;
        let bitmap = decoder
            .GetSoftwareBitmapConvertedAsync(BitmapPixelFormat::Bgra8, BitmapAlphaMode::Ignore)?
            .get()?;
        let result = engine.RecognizeAsync(&bitmap)?.get()?;
        bitmap.Close()?;
        let lines = result.Lines()?;
        if tabular {
            let mut cells = Vec::new();
            for i in 0..lines.Size()? {
                let words = lines.GetAt(i)?.Words()?;
                for j in 0..words.Size()? {
                    let word = words.GetAt(j)?;
                    let bounds = word.BoundingRect()?;
                    cells.push(Word {
                        x: bounds.X,
                        y: bounds.Y + bounds.Height / 2.0,
                        width: bounds.Width,
                        height: bounds.Height,
                        text: word.Text()?.to_string_lossy(),
                    });
                }
            }
            return Ok(table(cells));
        }
        let mut text = String::new();
        for i in 0..lines.Size()? {
            if i != 0 {
                text.push('\n');
            }
            text.push_str(&lines.GetAt(i)?.Text()?.to_string_lossy());
        }
        Ok(text)
    }
}

#[derive(Clone, Debug)]
struct Word {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    text: String,
}

// Row grouping and column gaps are a local draft, not a claim of OCR
// confidence. Preserve the entire recognized token, including punctuation.
fn table(mut words: Vec<Word>) -> String {
    words.sort_by(|a, b| a.y.total_cmp(&b.y));
    let mut lines: Vec<Vec<Word>> = Vec::new();
    for word in words {
        if let Some(row) = lines.last_mut()
            && let Some(first) = row.first()
            && (first.y - word.y).abs() <= first.height.min(word.height) * 0.5
        {
            row.push(word);
        } else {
            lines.push(vec![word]);
        }
    }
    let mut output = String::new();
    for row in &mut lines {
        if !output.is_empty() {
            output.push('\n');
        }
        row.sort_by(|a, b| a.x.total_cmp(&b.x));
        let mut last: Option<&Word> = None;
        for word in row.iter() {
            if let Some(previous) = last {
                let gap = word.x - previous.x - previous.width;
                if gap > previous.height.max(word.height) {
                    output.push('\t');
                } else if gap > word.height * 0.12 {
                    output.push(' ');
                }
            }
            output.push_str(&word.text);
            last = Some(word);
        }
    }
    output
}

pub(super) fn extract(
    path: &std::path::Path,
    label: char,
    spec: &str,
    cancelled: impl Fn() -> bool,
    language: &str,
    tabular: bool,
) -> Result<documents::Review, String> {
    let _runtime = Runtime::enter()?;
    let engine = if language.is_empty() {
        OcrEngine::TryCreateFromUserProfileLanguages()
            .map_err(|_| "当前 Windows 语言没有可用的本地 OCR，请检查语言包")?
    } else {
        let language = windows::Globalization::Language::CreateLanguage(&language.into())
            .map_err(|_| "OCR 语言标签无效，请使用 zh-Hans 或 en-US 等语言标签")?;
        OcrEngine::TryCreateFromLanguage(&language)
            .map_err(|_| "此语言未安装本地 OCR，请核对 Windows 语言包")?
    };
    if cancelled() {
        return Err("已停止识别".into());
    }
    let bytes = documents::read_local(path)?;
    if cancelled() {
        return Err("已停止识别".into());
    }
    let pdf = Pdf::load(&bytes).map_err(|_| "Windows 无法读取 PDF，请检查文件或密码保护")?;
    if pdf
        .document
        .IsPasswordProtected()
        .map_err(|_| "无法核对 PDF 加密状态")?
    {
        return Err("PDF 有密码保护，未识别内容".into());
    }
    let count = pdf.document.PageCount().map_err(|_| "无法读取总页数")?;
    let mode = if tabular {
        " · OCR 表格草稿"
    } else {
        " · OCR"
    };
    documents::pages(path, label, &bytes, count, spec, mode, |number| {
        if cancelled() {
            return Err("已停止识别".into());
        }
        pdf.recognize(number, &engine, tabular)
            .map_err(|_| "识别失败，请核对原页与 OCR 语言".into())
    })
}

pub(super) fn page_image(bytes: &[u8], number: u32) -> Result<Vec<u8>, String> {
    let _runtime = Runtime::enter()?;
    let load = || -> windows::core::Result<Vec<u8>> {
        let stream = Pdf::load(bytes)?.page(number, 2400)?;
        let size = stream.Size()?;
        if size == 0 || size > 32 * 1024 * 1024 {
            return Err(windows::Win32::Foundation::E_FAIL.into());
        }
        let reader = DataReader::CreateDataReader(&stream.GetInputStreamAt(0)?)?;
        if reader.LoadAsync(size as u32)?.get()? != size as u32 {
            return Err(windows::Win32::Foundation::E_FAIL.into());
        }
        let mut png = vec![0; size as usize];
        reader.ReadBytes(&mut png)?;
        Ok(png)
    };
    load().map_err(|_| format!("无法显示第 {number} 页原图"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inferred_table_retains_exact_tokens_and_orders_rows_locally() {
        let word = |x, y, token: &str| Word {
            x,
            y,
            width: 10.,
            height: 12.,
            text: token.to_owned(),
        };
        assert_eq!(
            table(vec![
                word(60., 25., "001"),
                word(0., 24., "甲"),
                word(0., 4., "名称"),
                word(60., 4., "代码")
            ]),
            "名称\t代码\n甲\t001"
        );
    }

    #[test]
    fn page_bitmap_budget_respects_both_engine_and_local_cap() {
        assert_eq!(dimensions(600., 800., 4096), Some((2250, 3000)));
        assert_eq!(dimensions(800., 600., 1600), Some((1600, 1200)));
        for width in [0.0, -1.0, f32::NAN, f32::INFINITY] {
            assert!(dimensions(width, 10., 1000).is_none());
        }
    }
}
