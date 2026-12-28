//! Pictures for the model.
use crate::pb::Picture;
use anyhow::{Context, Result, ensure};
use std::path::Path;

/// Models refuse larger ones.
const MAX: usize = 3_500_000;
/// A picture larger than this is sent as JPEG.
const LARGE: usize = 500_000;

fn kind(data: &[u8]) -> Option<&'static str> {
    Some(match data {
        [0x89, b'P', b'N', b'G', ..] => "image/png",
        [0xff, 0xd8, 0xff, ..] => "image/jpeg",
        [b'G', b'I', b'F', b'8', ..] => "image/gif",
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => "image/webp",
        _ => return None,
    })
}

pub fn new(data: Vec<u8>) -> Result<Picture> {
    let mut kind = kind(&data).context("not a PNG, JPEG, GIF or WebP picture")?;
    let data = if kind == "image/png" && data.len() > LARGE && let Ok(j) = jpeg(&data) && j.len() < data.len() { kind = "image/jpeg"; j } else { data };
    ensure!(data.len() <= MAX, "the picture is too large ({} MB)", data.len() >> 20);
    Ok(Picture { r#type: kind.into(), data })
}

/// The file as a picture, if it is one.
pub fn read(path: &Path) -> Option<Result<Picture>> {
    let extension = path.extension()?.to_string_lossy().to_lowercase();
    if !["png", "jpg", "jpeg", "gif", "webp"].contains(&&*extension) { return None }
    let data = std::fs::read(path).ok()?;
    kind(&data)?;
    Some(new(data))
}

fn jpeg(data: &[u8]) -> Result<Vec<u8>> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(data));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info()?;
    let mut pixels = vec![0; reader.output_buffer_size().context("too large")?];
    let info = reader.next_frame(&mut pixels)?;
    let color = match info.color_type {
        png::ColorType::Rgb => jpeg_encoder::ColorType::Rgb,
        png::ColorType::Rgba => jpeg_encoder::ColorType::Rgba,
        png::ColorType::Grayscale => jpeg_encoder::ColorType::Luma,
        other => anyhow::bail!("{other:?}"),
    };
    let mut out = vec![];
    jpeg_encoder::Encoder::new(&mut out, 85).encode(&pixels[..info.buffer_size()], info.width.try_into()?, info.height.try_into()?, color)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_large_png_becomes_a_jpeg_and_other_files_are_left_alone() {
        let (w, h) = (800, 600);
        let mut seed = 1u32;
        let noise: Vec<u8> = (0..w * h * 3).map(|_| { seed = seed.wrapping_mul(1664525).wrapping_add(1013904223); (seed >> 24) as u8 }).collect();
        let mut data = vec![];
        let mut e = png::Encoder::new(&mut data, w, h);
        e.set_color(png::ColorType::Rgb);
        e.write_header().unwrap().write_image_data(&noise).unwrap();
        let p = new(data.clone()).unwrap();
        assert!(p.r#type == "image/jpeg" && kind(&p.data) == Some("image/jpeg") && p.data.len() < data.len());
        let d = tempfile::tempdir().unwrap();
        let file = d.path().join("a.PNG");
        std::fs::write(&file, &data).unwrap();
        assert!(read(&file).unwrap().is_ok());
        std::fs::write(&file, "text").unwrap();
        assert!(read(&file).is_none() && read(&d.path().join("a.rs")).is_none());
    }
}
