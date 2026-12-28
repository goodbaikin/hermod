//! Text files as they are on disk: the encoding, the byte order mark and the line ends survive an edit.
use anyhow::{Context, Result, bail, ensure};
use encoding_rs::{Encoding, SHIFT_JIS, UTF_8, UTF_16BE, UTF_16LE};
use std::{fs, io::Write, path::{Path, PathBuf}};

#[derive(Clone, Debug, PartialEq)]
pub struct Format { encoding: &'static Encoding, mark: bool, crlf: bool }

impl Default for Format {
    fn default() -> Self { Format { encoding: UTF_8, mark: false, crlf: false } }
}
impl Format {
    pub fn name(&self) -> String { format!("{}{}{}", self.encoding.name(), if self.mark { " with BOM" } else { "" }, if self.crlf { ", CRLF" } else { "" }) }
}

/// The text with `\n` line ends, or None for binary data.
pub fn decode(raw: &[u8]) -> Option<(String, Format)> {
    let (encoding, mark) = match Encoding::for_bom(raw) {
        Some((e, n)) => (e, n),
        None if raw[..raw.len().min(8192)].contains(&0) => return None,
        None => (UTF_8, 0),
    };
    let body = &raw[mark..];
    let (encoding, text) = match encoding.decode_without_bom_handling_and_without_replacement(body) {
        Some(t) => (encoding, t),
        None if mark == 0 => (SHIFT_JIS, SHIFT_JIS.decode_without_bom_handling_and_without_replacement(body)?),
        None => return None,
    };
    let crlf = text.contains("\r\n");
    let text = if crlf { text.replace("\r\n", "\n") } else { text.into_owned() };
    Some((text, Format { encoding, mark: mark > 0, crlf }))
}

pub fn encode(text: &str, f: &Format) -> Result<Vec<u8>> {
    let text = if f.crlf { text.replace("\r\n", "\n").replace('\n', "\r\n") } else { text.to_string() };
    let mut out = vec![];
    if f.encoding == UTF_16LE || f.encoding == UTF_16BE {
        if f.mark { out.extend(if f.encoding == UTF_16LE { [0xff, 0xfe] } else { [0xfe, 0xff] }) }
        for u in text.encode_utf16() { out.extend(if f.encoding == UTF_16LE { u.to_le_bytes() } else { u.to_be_bytes() }) }
        return Ok(out);
    }
    if f.mark { out.extend([0xef, 0xbb, 0xbf]) }
    let (bytes, _, bad) = f.encoding.encode(&text);
    ensure!(!bad, "the file is {} and the new text has characters it cannot hold", f.encoding.name());
    out.extend(&*bytes);
    Ok(out)
}

pub fn read(path: &Path) -> Result<(String, Format)> {
    if path.is_dir() { bail!("{} is a folder", path.display()) }
    let raw = fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
    decode(&raw).with_context(|| format!("{} is not text (UTF-8, UTF-16 or Shift_JIS)", path.display()))
}

/// Replace a file in one step. A link stays a link, and the permissions stay.
pub fn write(path: &Path, data: &[u8]) -> Result<()> {
    let target = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let folder = target.parent().context("not a file path")?;
    fs::create_dir_all(folder).with_context(|| format!("cannot create {}", folder.display()))?;
    let temp: PathBuf = folder.join(format!(".{}.hermod-{}", target.file_name().context("not a file path")?.to_string_lossy(), std::process::id()));
    let result = (|| {
        let mut f = fs::File::create(&temp)?;
        f.write_all(data)?;
        f.sync_all()?;
        if let Ok(old) = fs::metadata(&target) { fs::set_permissions(&temp, old.permissions())? }
        fs::rename(&temp, &target)
    })();
    if result.is_err() { let _ = fs::remove_file(&temp); }
    result.with_context(|| format!("cannot write {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_keeps_its_bytes_through_a_read_and_a_write() {
        let sjis = SHIFT_JIS.encode("設定\r\n値\r\n").0.into_owned();
        for raw in ["設定\n".as_bytes(), b"\xef\xbb\xbfa\r\nb", &sjis, b"\xff\xfe\x2d\x8a\x0d\x00\x0a\x00", b"\xfe\xff\x8a\x2d", b""] {
            let (text, format) = decode(raw).unwrap();
            assert!(!text.contains('\r'));
            assert_eq!(encode(&text, &format).unwrap(), raw);
        }
        assert_eq!(decode(&sjis).unwrap().0, "設定\n値\n");
        assert!(decode(b"MZ\0\x90").is_none());
    }

    #[test]
    fn text_the_encoding_cannot_hold_is_refused() {
        let (_, sjis) = decode(&SHIFT_JIS.encode("設定").0).unwrap();
        assert!(encode("設定 😀", &sjis).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn writing_through_a_link_changes_its_target_and_keeps_the_mode() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let (file, link) = (d.path().join("f"), d.path().join("l"));
        fs::write(&file, "old").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink(&file, &link).unwrap();
        write(&link, b"new").unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"new");
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o755);
    }
}
