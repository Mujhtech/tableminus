//! Binary values: what kind of file a value's bytes hold, what a grid cell
//! shows for them, a hex dump for the details panel, and saving them to a
//! file or loading a file into a cell.

use std::path::Path;

use gpui_kit::*;

use super::toast::{Toast, ToastExt as _};

/// Files larger than this aren't loaded into a cell: the statement that
/// writes one holds its bytes twice over, in hex.
pub const LOAD_LIMIT: u64 = 16 * 1024 * 1024;

/// Values this short show whole, in hex, in a cell: keys and hashes, a
/// UUID as `binary(16)`.
const SHORT: usize = 32;

/// What a value's first bytes say it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Kind {
    pub label: &'static str,
    /// What a saved copy's name ends with.
    pub extension: &'static str,
    /// Set when it can be shown as a picture.
    pub image: Option<ImageFormat>,
}

pub fn kind(bytes: &[u8]) -> Option<Kind> {
    let starts = |magic: &[u8]| bytes.starts_with(magic);
    let image = |label, extension, format| Some(Kind { label, extension, image: Some(format) });
    let file = |label, extension| Some(Kind { label, extension, image: None });
    if starts(b"\x89PNG\r\n\x1a\n") {
        return image("PNG image", "png", ImageFormat::Png);
    }
    if starts(&[0xFF, 0xD8, 0xFF]) {
        return image("JPEG image", "jpg", ImageFormat::Jpeg);
    }
    if starts(b"GIF87a") || starts(b"GIF89a") {
        return image("GIF image", "gif", ImageFormat::Gif);
    }
    if starts(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        return image("WebP image", "webp", ImageFormat::Webp);
    }
    // "BM" and the file's own length, so text that starts "BM" isn't one.
    let length = bytes.get(2..6).map(|n| u32::from_le_bytes(n.try_into().unwrap()) as usize);
    if starts(b"BM") && length == Some(bytes.len()) {
        return image("BMP image", "bmp", ImageFormat::Bmp);
    }
    if starts(b"II*\0") || starts(b"MM\0*") {
        return image("TIFF image", "tiff", ImageFormat::Tiff);
    }
    if starts(b"%PDF-") {
        return file("PDF document", "pdf");
    }
    if starts(b"PK\x03\x04") {
        return file("ZIP archive", "zip");
    }
    if starts(&[0x1F, 0x8B]) {
        return file("gzip data", "gz");
    }
    if starts(b"SQLite format 3\0") {
        return file("SQLite database", "sqlite");
    }
    let text = text_start(bytes)?;
    let head = text.trim_start();
    if head.starts_with("<svg") || (head.starts_with("<?xml") && head.contains("<svg")) {
        return image("SVG image", "svg", ImageFormat::Svg);
    }
    file("Text", "txt")
}

/// The first few kilobytes of `bytes` as text, when they read as UTF-8
/// without control characters other than tabs and line breaks.
fn text_start(bytes: &[u8]) -> Option<&str> {
    let sample = &bytes[..bytes.len().min(4096)];
    let text = match std::str::from_utf8(sample) {
        Ok(text) => text,
        // Cut in the middle of a character at the sample's end.
        Err(err) if err.error_len().is_none() => std::str::from_utf8(&sample[..err.valid_up_to()]).ok()?,
        Err(_) => return None,
    };
    let printable = text.chars().all(|c| !c.is_control() || matches!(c, '\t' | '\n' | '\r'));
    (printable && !text.is_empty()).then_some(text)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02X}")).collect()
}

/// What a cell shows for `bytes`: short values whole, in hex; others what
/// they are and how large, or their first bytes in hex.
pub fn summary(bytes: &[u8]) -> String {
    if bytes.len() <= SHORT {
        return format!("0x{}", hex(bytes));
    }
    let size = super::structure_view::human_bytes(bytes.len() as u64);
    match kind(bytes) {
        Some(kind) => format!("{} · {size}", kind.label),
        None => format!("0x{}… · {size}", hex(&bytes[..16])),
    }
}

/// The first `limit` bytes, eight a line: where the line starts, the bytes
/// in hex, and those that are printable ASCII as characters.
pub fn hex_dump(bytes: &[u8], limit: usize) -> String {
    let width = if bytes.len() > 0xFFFF { 8 } else { 4 };
    let mut out = String::new();
    for (line, chunk) in bytes[..bytes.len().min(limit)].chunks(8).enumerate() {
        let hex: Vec<String> = chunk.iter().map(|b| format!("{b:02x}")).collect();
        let printable = |b: u8| if b.is_ascii_graphic() || b == b' ' { b as char } else { '.' };
        let ascii: String = chunk.iter().map(|&b| printable(b)).collect();
        if line > 0 {
            out.push('\n');
        }
        out.push_str(&format!("{:0width$x}  {:<23}  {ascii}", line * 8, hex.join(" ")));
    }
    out
}

/// Ask where to save `bytes`, suggesting `name` with the extension their
/// kind has, and write them there.
pub fn save(bytes: Vec<u8>, name: &str, window: &mut Window, cx: &mut App) {
    let extension = kind(&bytes).map_or("bin", |kind| kind.extension);
    let name = format!("{}.{extension}", if name.is_empty() { "value" } else { name });
    let path = cx.prompt_for_new_path(&super::export::dirs_downloads(), Some(&name));
    window
        .spawn(cx, async move |cx| {
            let Ok(Ok(Some(path))) = path.await else {
                return;
            };
            let written = cx
                .background_spawn({
                    let path = path.clone();
                    async move { std::fs::write(&path, &bytes) }
                })
                .await;
            let name = file_name(&path);
            cx.update(|window, cx| {
                let toast = match written {
                    Ok(()) => Toast::success(format!("Saved {name}")),
                    Err(err) => Toast::error(format!("Couldn't save {name}: {err}")),
                };
                window.push_toast(toast, cx);
            })
            .ok();
        })
        .detach();
}

/// Ask for a file and hand its bytes to `done`; a file larger than
/// [`LOAD_LIMIT`] is refused.
pub fn load(done: impl FnOnce(Vec<u8>, &mut Window, &mut App) + 'static, window: &mut Window, cx: &mut App) {
    let paths = cx.prompt_for_paths(PathPromptOptions {
        files: true,
        directories: false,
        multiple: false,
        prompt: Some("Load".into()),
    });
    window
        .spawn(cx, async move |cx| {
            let Ok(Ok(Some(paths))) = paths.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let read = cx
                .background_spawn({
                    let path = path.clone();
                    async move { read(&path) }
                })
                .await;
            cx.update(|window, cx| match read {
                Ok(bytes) => done(bytes, window, cx),
                Err(why) => window.push_toast(Toast::error(format!("Couldn't load {}: {why}", file_name(&path))), cx),
            })
            .ok();
        })
        .detach();
}

fn read(path: &Path) -> Result<Vec<u8>, String> {
    let size = std::fs::metadata(path).map_err(|err| err.to_string())?.len();
    if size > LOAD_LIMIT {
        let (size, limit) = (super::structure_view::human_bytes(size), super::structure_view::human_bytes(LOAD_LIMIT));
        return Err(format!("it's {size}, and a cell takes at most {limit}"));
    }
    std::fs::read(path).map_err(|err| err.to_string())
}

fn file_name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| path.display().to_string())
}

#[cfg(test)]
mod tests {
    use super::{ImageFormat, hex_dump, kind, summary};

    #[test]
    fn kinds_by_their_first_bytes() {
        let png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        assert_eq!(kind(&png).map(|k| (k.label, k.image)), Some(("PNG image", Some(ImageFormat::Png))));
        assert_eq!(kind(b"%PDF-1.7 ...").map(|k| k.extension), Some("pdf"));
        assert_eq!(kind(b"<?xml version=\"1.0\"?><svg/>").and_then(|k| k.image), Some(ImageFormat::Svg));
        assert_eq!(kind("plain text, é and all\n".as_bytes()).map(|k| k.label), Some("Text"));
        // "BM" text isn't a bitmap: its length doesn't match.
        assert_eq!(kind(b"BMW owners").map(|k| k.label), Some("Text"));
        assert_eq!(kind(&[0, 1, 2, 3, 0xFF]), None);
    }

    #[test]
    fn cells_show_short_values_in_hex() {
        assert_eq!(summary(&[0xDE, 0xAD, 0xBE, 0xEF]), "0xDEADBEEF");
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.resize(2048, 0);
        assert_eq!(summary(&png), "PNG image · 2.0 KB");
        let noise: Vec<u8> = (0..40).map(|i| (i * 37 % 256) as u8 | 0x80).collect();
        let noisy = summary(&noise);
        assert!(noisy.starts_with("0x80A5CAEF") && noisy.ends_with("… · 40 B"), "{noisy}");
    }

    #[test]
    fn a_hex_dump_has_offsets_and_characters() {
        let dump = hex_dump(b"Hello, world!\x00\x01", 64);
        assert_eq!(dump, "0000  48 65 6c 6c 6f 2c 20 77  Hello, w\n0008  6f 72 6c 64 21 00 01     orld!..");
        assert_eq!(hex_dump(&[0; 100], 16).lines().count(), 2);
    }
}
