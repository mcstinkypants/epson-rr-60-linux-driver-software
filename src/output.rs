//! Turning scanned pages into pictures and files (PDF, JPEG, PNG, TIFF).

use crate::driver::{ColorMode, RawPage};
use image::{DynamicImage, GrayImage, RgbImage};
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Clone)]
pub struct Page {
    pub image: DynamicImage,
    pub dpi: u32,
    pub color: ColorMode,
    pub back_side: bool,
}

pub fn decode(p: &RawPage) -> Result<Page, String> {
    let image = if p.jpeg {
        let img = image::load_from_memory_with_format(&p.bytes, image::ImageFormat::Jpeg)
            .map_err(|e| format!("could not read the page picture: {e}"))?;
        // processPageEndInfo sets the image to the #pen size: cut off anything the scanner
        // sent past the real end of the paper.
        let w = if p.width > 0 { (p.width as u32).min(img.width()) } else { img.width() };
        let h = if p.height > 0 { (p.height as u32).min(img.height()) } else { img.height() };
        if w < img.width() || h < img.height() {
            img.crop_imm(0, 0, w, h)
        } else {
            img
        }
    } else {
        let (w, h) = (p.width as u32, p.height as u32);
        match p.color {
            ColorMode::Color => DynamicImage::ImageRgb8(
                RgbImage::from_raw(w, h, p.bytes.clone()).ok_or("page data is the wrong size")?,
            ),
            ColorMode::Gray => DynamicImage::ImageLuma8(
                GrayImage::from_raw(w, h, p.bytes.clone()).ok_or("page data is the wrong size")?,
            ),
            ColorMode::BlackWhite => {
                let bpr = (p.width + 7) / 8;
                let mut g = GrayImage::new(w, h);
                for y in 0..p.height {
                    for x in 0..p.width {
                        let byte = p.bytes.get(y * bpr + x / 8).copied().unwrap_or(0);
                        let black = byte & (0x80 >> (x % 8)) != 0;
                        g.put_pixel(x as u32, y as u32, image::Luma([if black { 0 } else { 255 }]));
                    }
                }
                DynamicImage::ImageLuma8(g)
            }
        }
    };
    // Black & white sent as JPEG greyscale: make it crisp.
    let image = if p.color == ColorMode::BlackWhite && p.jpeg {
        let mut g = image.to_luma8();
        for px in g.pixels_mut() {
            px.0[0] = if px.0[0] < 128 { 0 } else { 255 };
        }
        DynamicImage::ImageLuma8(g)
    } else {
        image
    };
    Ok(Page { image, dpi: p.dpi, color: p.color, back_side: p.back_side })
}

pub fn rotate(img: &DynamicImage, quarter_turns: u32) -> DynamicImage {
    match quarter_turns % 4 {
        1 => img.rotate90(),
        2 => img.rotate180(),
        3 => img.rotate270(),
        _ => img.clone(),
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FileType {
    Pdf,
    Jpeg,
    Png,
    Tiff,
}

impl FileType {
    pub const ALL: [FileType; 4] = [FileType::Pdf, FileType::Jpeg, FileType::Png, FileType::Tiff];
    pub fn label(self) -> &'static str {
        match self {
            FileType::Pdf => "PDF (all pages in one file)",
            FileType::Jpeg => "JPEG (one file per page)",
            FileType::Png => "PNG (one file per page)",
            FileType::Tiff => "TIFF (one file per page)",
        }
    }
    pub fn ext(self) -> &'static str {
        match self {
            FileType::Pdf => "pdf",
            FileType::Jpeg => "jpg",
            FileType::Png => "png",
            FileType::Tiff => "tif",
        }
    }
}

fn jpeg_bytes(img: &DynamicImage, quality: u8) -> Result<(Vec<u8>, bool), String> {
    let mut buf = std::io::Cursor::new(Vec::new());
    let enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, quality);
    let gray = matches!(img, DynamicImage::ImageLuma8(_) | DynamicImage::ImageLuma16(_));
    if gray {
        img.to_luma8().write_with_encoder(enc).map_err(|e| e.to_string())?;
    } else {
        img.to_rgb8().write_with_encoder(enc).map_err(|e| e.to_string())?;
    }
    Ok((buf.into_inner(), gray))
}

/// Pick a path that does not overwrite anything: base.ext, base_2.ext, …
pub fn free_path(folder: &Path, base: &str, ext: &str) -> PathBuf {
    let first = folder.join(format!("{base}.{ext}"));
    if !first.exists() {
        return first;
    }
    for i in 2.. {
        let p = folder.join(format!("{base}_{i}.{ext}"));
        if !p.exists() {
            return p;
        }
    }
    unreachable!()
}

/// Save pages; returns the files written.
pub fn save(pages: &[DynamicImage], dpis: &[u32], kind: FileType, folder: &Path, base: &str, quality: u8) -> Result<Vec<PathBuf>, String> {
    if pages.is_empty() {
        return Err("there are no pages to save".into());
    }
    std::fs::create_dir_all(folder).map_err(|e| format!("cannot create {}: {e}", folder.display()))?;
    let mut written = vec![];
    match kind {
        FileType::Pdf => {
            let path = free_path(folder, base, "pdf");
            write_pdf(&path, pages, dpis, quality)?;
            written.push(path);
        }
        _ => {
            for (i, p) in pages.iter().enumerate() {
                let name = if pages.len() == 1 { base.to_string() } else { format!("{base}_{:03}", i + 1) };
                let path = free_path(folder, &name, kind.ext());
                match kind {
                    FileType::Jpeg => {
                        let (b, _) = jpeg_bytes(p, quality)?;
                        std::fs::write(&path, b).map_err(|e| e.to_string())?;
                    }
                    FileType::Png => p.save_with_format(&path, image::ImageFormat::Png).map_err(|e| e.to_string())?,
                    FileType::Tiff => p.save_with_format(&path, image::ImageFormat::Tiff).map_err(|e| e.to_string())?,
                    FileType::Pdf => unreachable!(),
                }
                written.push(path);
            }
        }
    }
    Ok(written)
}

/// A minimal PDF: one JPEG image per page, page size from pixels and dpi.
pub fn write_pdf(path: &Path, pages: &[DynamicImage], dpis: &[u32], quality: u8) -> Result<(), String> {
    let mut out: Vec<u8> = Vec::new();
    let mut offsets: Vec<usize> = Vec::new();
    out.extend_from_slice(b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n");
    let n = pages.len();
    // Object numbers: 1 catalog, 2 pages, then per page: page, image, contents.
    let page_obj = |i: usize| 3 + i * 3;
    let obj = |out: &mut Vec<u8>, offsets: &mut Vec<usize>, num: usize, body: &[u8]| {
        while offsets.len() < num {
            offsets.push(0);
        }
        offsets[num - 1] = out.len();
        out.extend_from_slice(format!("{num} 0 obj\n").as_bytes());
        out.extend_from_slice(body);
        out.extend_from_slice(b"\nendobj\n");
    };
    obj(&mut out, &mut offsets, 1, b"<< /Type /Catalog /Pages 2 0 R >>");
    let kids: Vec<String> = (0..n).map(|i| format!("{} 0 R", page_obj(i))).collect();
    obj(&mut out, &mut offsets, 2, format!("<< /Type /Pages /Kids [{}] /Count {n} >>", kids.join(" ")).as_bytes());
    for (i, img) in pages.iter().enumerate() {
        let dpi = dpis.get(i).copied().unwrap_or(300).max(1) as f64;
        let (w, h) = (img.width(), img.height());
        let (pw, ph) = (w as f64 * 72.0 / dpi, h as f64 * 72.0 / dpi);
        let (jpg, gray) = jpeg_bytes(img, quality)?;
        let p = page_obj(i);
        obj(
            &mut out,
            &mut offsets,
            p,
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {pw:.2} {ph:.2}] /Resources << /XObject << /Im0 {} 0 R >> >> /Contents {} 0 R >>",
                p + 1,
                p + 2
            )
            .as_bytes(),
        );
        let mut body = format!(
            "<< /Type /XObject /Subtype /Image /Width {w} /Height {h} /ColorSpace /{} /BitsPerComponent 8 /Filter /DCTDecode /Length {} >>\nstream\n",
            if gray { "DeviceGray" } else { "DeviceRGB" },
            jpg.len()
        )
        .into_bytes();
        body.extend_from_slice(&jpg);
        body.extend_from_slice(b"\nendstream");
        obj(&mut out, &mut offsets, p + 1, &body);
        let content = format!("q {pw:.2} 0 0 {ph:.2} 0 0 cm /Im0 Do Q");
        let mut body = format!("<< /Length {} >>\nstream\n", content.len()).into_bytes();
        body.extend_from_slice(content.as_bytes());
        body.extend_from_slice(b"\nendstream");
        obj(&mut out, &mut offsets, p + 2, &body);
    }
    let xref = out.len();
    let count = offsets.len() + 1;
    out.extend_from_slice(format!("xref\n0 {count}\n0000000000 65535 f \n").as_bytes());
    for o in &offsets {
        out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(format!("trailer\n<< /Size {count} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n").as_bytes());
    let mut f = std::fs::File::create(path).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    f.write_all(&out).map_err(|e| e.to_string())?;
    Ok(())
}


/// Non-destructive edits for one page, applied in order: rotate, crop, colour.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Edits {
    pub rotation: u32,
    /// Crop rectangle as fractions (x0, y0, x1, y1) of the rotated page.
    pub crop: Option<[f32; 4]>,
    /// -100..100
    pub brightness: f32,
    /// -100..100
    pub contrast: f32,
    /// -100..100 (-100 = greyscale)
    pub saturation: f32,
    /// 0.3..3.0, 1 = unchanged
    pub gamma: f32,
}

impl Default for Edits {
    fn default() -> Self {
        Self { rotation: 0, crop: None, brightness: 0.0, contrast: 0.0, saturation: 0.0, gamma: 1.0 }
    }
}

impl Edits {
    pub fn has_colour_change(&self) -> bool {
        self.brightness != 0.0 || self.contrast != 0.0 || self.saturation != 0.0 || (self.gamma - 1.0).abs() > 1e-3
    }
}

/// Cut a fraction rectangle out of an image.
pub fn crop_fraction(img: &DynamicImage, c: [f32; 4]) -> DynamicImage {
    let (w, h) = (img.width() as f32, img.height() as f32);
    let x0 = (c[0].clamp(0.0, 1.0) * w).floor() as u32;
    let y0 = (c[1].clamp(0.0, 1.0) * h).floor() as u32;
    let x1 = ((c[2].clamp(0.0, 1.0) * w).ceil() as u32).min(img.width());
    let y1 = ((c[3].clamp(0.0, 1.0) * h).ceil() as u32).min(img.height());
    if x1 <= x0 + 1 || y1 <= y0 + 1 {
        return img.clone();
    }
    img.crop_imm(x0, y0, x1 - x0, y1 - y0)
}

/// Brightness / contrast / saturation / gamma through a lookup table.
pub fn adjust(img: &DynamicImage, e: &Edits) -> DynamicImage {
    if !e.has_colour_change() {
        return img.clone();
    }
    let c = ((100.0 + e.contrast.clamp(-99.0, 100.0)) / 100.0).powi(2);
    let b = e.brightness.clamp(-100.0, 100.0) * 1.28;
    let g = 1.0 / e.gamma.clamp(0.1, 5.0);
    let mut lut = [0u8; 256];
    for (i, v) in lut.iter_mut().enumerate() {
        let x = (i as f32 / 255.0).powf(g);
        let y = ((x - 0.5) * c + 0.5) * 255.0 + b;
        *v = y.round().clamp(0.0, 255.0) as u8;
    }
    let sat = 1.0 + e.saturation.clamp(-100.0, 100.0) / 100.0;
    match img {
        DynamicImage::ImageLuma8(_) | DynamicImage::ImageLuma16(_) | DynamicImage::ImageLumaA8(_) => {
            let mut g8 = img.to_luma8();
            for p in g8.pixels_mut() {
                p.0[0] = lut[p.0[0] as usize];
            }
            DynamicImage::ImageLuma8(g8)
        }
        _ => {
            let mut rgb = img.to_rgb8();
            for p in rgb.pixels_mut() {
                let [r, gg, bb] = p.0;
                let (mut r, mut gg, mut bb) = (r as f32, gg as f32, bb as f32);
                if sat != 1.0 {
                    let l = 0.299 * r + 0.587 * gg + 0.114 * bb;
                    r = l + (r - l) * sat;
                    gg = l + (gg - l) * sat;
                    bb = l + (bb - l) * sat;
                }
                p.0 = [
                    lut[r.round().clamp(0.0, 255.0) as usize],
                    lut[gg.round().clamp(0.0, 255.0) as usize],
                    lut[bb.round().clamp(0.0, 255.0) as usize],
                ];
            }
            DynamicImage::ImageRgb8(rgb)
        }
    }
}

/// Rotate, crop and colour-adjust a page.
pub fn apply_edits(img: &DynamicImage, e: &Edits) -> DynamicImage {
    let r = rotate(img, e.rotation);
    let r = match e.crop {
        Some(c) => crop_fraction(&r, c),
        None => r,
    };
    adjust(&r, e)
}

/// Find the paper inside the scanner's dark background: the fraction rectangle that
/// remains after removing dark rows/columns from every edge. None when nothing to trim.
pub fn find_dark_edges(img: &DynamicImage) -> Option<[f32; 4]> {
    // Work on a small copy for speed.
    let small = if img.width().max(img.height()) > 800 { img.thumbnail(800, 800) } else { img.clone() };
    let g = small.to_luma8();
    let (w, h) = (g.width() as usize, g.height() as usize);
    if w < 8 || h < 8 {
        return None;
    }
    let px = |x: usize, y: usize| g.get_pixel(x as u32, y as u32).0[0];
    // A line is background when nearly all of it is dark.
    let dark_row = |y: usize, x0: usize, x1: usize| {
        let n = x1 - x0;
        let dark = (x0..x1).filter(|&x| px(x, y) < 70).count();
        dark * 100 >= n * 96
    };
    let dark_col = |x: usize, y0: usize, y1: usize| {
        let n = y1 - y0;
        let dark = (y0..y1).filter(|&y| px(x, y) < 70).count();
        dark * 100 >= n * 96
    };
    let (mut x0, mut y0, mut x1, mut y1) = (0usize, 0usize, w, h);
    for _ in 0..2 {
        while y1 > y0 + 4 && dark_row(y1 - 1, x0, x1) {
            y1 -= 1;
        }
        while y0 + 4 < y1 && dark_row(y0, x0, x1) {
            y0 += 1;
        }
        while x1 > x0 + 4 && dark_col(x1 - 1, y0, y1) {
            x1 -= 1;
        }
        while x0 + 4 < x1 && dark_col(x0, y0, y1) {
            x0 += 1;
        }
    }
    if x0 == 0 && y0 == 0 && x1 == w && y1 == h {
        return None;
    }
    // The page is entirely dark: leave it alone.
    if (x1 - x0) * (y1 - y0) * 50 < w * h {
        return None;
    }
    Some([x0 as f32 / w as f32, y0 as f32 / h as f32, x1 as f32 / w as f32, y1 as f32 / h as f32])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trims_black_tail() {
        let mut g = GrayImage::from_pixel(100, 400, image::Luma([0]));
        for y in 0..250 {
            for x in 10..90 {
                g.put_pixel(x, y, image::Luma([240]));
            }
        }
        let c = find_dark_edges(&DynamicImage::ImageLuma8(g)).unwrap();
        assert!((c[3] - 250.0 / 400.0).abs() < 0.02, "{c:?}");
        assert!((c[0] - 0.1).abs() < 0.03 && (c[2] - 0.9).abs() < 0.03, "{c:?}");
    }

    #[test]
    fn decode_cuts_to_page_end_size() {
        let img = RgbImage::from_pixel(40, 100, image::Rgb([255, 255, 255]));
        let mut buf = std::io::Cursor::new(Vec::new());
        img.write_to(&mut buf, image::ImageFormat::Jpeg).unwrap();
        let raw = RawPage { back_side: false, width: 40, height: 60, color: ColorMode::Color, dpi: 100, jpeg: true, bytes: buf.into_inner() };
        assert_eq!(decode(&raw).unwrap().image.height(), 60);
    }

    #[test]
    fn adjust_brightens() {
        let img = DynamicImage::ImageRgb8(RgbImage::from_pixel(2, 2, image::Rgb([100, 100, 100])));
        let e = Edits { brightness: 50.0, ..Default::default() };
        assert!(adjust(&img, &e).to_rgb8().get_pixel(0, 0).0[0] > 150);
        let e = Edits { saturation: -100.0, ..Default::default() };
        let c = DynamicImage::ImageRgb8(RgbImage::from_pixel(1, 1, image::Rgb([200, 20, 20])));
        let p = adjust(&c, &e).to_rgb8().get_pixel(0, 0).0;
        assert_eq!(p[0], p[1]);
    }
}
