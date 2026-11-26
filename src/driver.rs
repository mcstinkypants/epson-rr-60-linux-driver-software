//! RR-60 driver: ESC/I-2 command sequence on top of a byte transport.

use crate::esci2::{self, Builder, ReplyHeader, Tokens, ACK};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// Moves bytes to and from the scanner (USB, or the built-in test scanner).
pub trait Transport: Send {
    fn write(&mut self, data: &[u8]) -> Result<(), String>;
    /// Read exactly `len` bytes.
    fn read(&mut self, len: usize) -> Result<Vec<u8>, String>;
    #[allow(dead_code)]
    fn describe(&self) -> String;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorMode {
    Color,
    Gray,
    BlackWhite,
}

impl ColorMode {
    pub fn code(self) -> &'static str {
        match self {
            ColorMode::Color => "C024",
            ColorMode::Gray => "M008",
            ColorMode::BlackWhite => "M001",
        }
    }
    pub fn bits(self) -> usize {
        match self {
            ColorMode::Color => 24,
            ColorMode::Gray => 8,
            ColorMode::BlackWhite => 1,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            ColorMode::Color => "Colour",
            ColorMode::Gray => "Greyscale",
            ColorMode::BlackWhite => "Black & White",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
#[allow(dead_code)]
pub enum PaperSize {
    /// Full width, scanner stops at the end of the paper (receipts, long paper).
    Auto,
    Letter,
    A4,
    A5,
    BusinessCard,
    /// Width × height in inches.
    Custom(f32, f32),
}

impl PaperSize {
    pub fn label(self) -> String {
        match self {
            PaperSize::Auto => "Auto detect (receipts / any length)".into(),
            PaperSize::Letter => "Letter 8.5 × 11 in".into(),
            PaperSize::A4 => "A4 210 × 297 mm".into(),
            PaperSize::A5 => "A5 148 × 210 mm".into(),
            PaperSize::BusinessCard => "Business card 3.5 × 2 in".into(),
            PaperSize::Custom(w, h) => format!("Custom {w:.2} × {h:.2} in"),
        }
    }
    /// Size in inches, or None for auto.
    pub fn inches(self) -> Option<(f64, f64)> {
        match self {
            PaperSize::Auto => None,
            PaperSize::Letter => Some((8.5, 11.0)),
            PaperSize::A4 => Some((210.0 / 25.4, 297.0 / 25.4)),
            PaperSize::A5 => Some((148.0 / 25.4, 210.0 / 25.4)),
            PaperSize::BusinessCard => Some((3.5, 2.0)),
            PaperSize::Custom(w, h) => Some((w as f64, h as f64)),
        }
    }
}

#[derive(Clone, Debug)]
pub struct ScanSettings {
    pub dpi: u32,
    pub color: ColorMode,
    pub paper: PaperSize,
    pub duplex: bool,
    /// Ask the scanner for JPEG pages (smaller, no line padding) instead of raw pixels.
    pub jpeg_transfer: bool,
    pub jpeg_quality: u32,
    pub threshold: u32,
}

impl Default for ScanSettings {
    fn default() -> Self {
        Self {
            dpi: 300,
            color: ColorMode::Color,
            paper: PaperSize::Auto,
            duplex: false,
            jpeg_transfer: true,
            jpeg_quality: 85,
            threshold: 128,
        }
    }
}

/// What the scanner said about itself.
#[derive(Clone, Debug, Default)]
pub struct DeviceInfo {
    pub product: String,
    pub serial: String,
    pub firmware: String,
    pub has_duplex: bool,
    /// Max ADF area in inches.
    pub max_width_in: f64,
    pub max_height_in: f64,
    /// Paper guide: LEFT, CNTR or RIGT.
    pub alignment: String,
    pub resolutions: Vec<u32>,
    pub has_job: bool,
    pub info: Tokens,
    pub caps: Tokens,
}

/// A finished page as the scanner sent it.
#[derive(Clone)]
pub struct RawPage {
    pub back_side: bool,
    pub width: usize,
    pub height: usize,
    pub color: ColorMode,
    pub dpi: u32,
    /// JPEG file bytes, or packed pixels (rows of bytes_per_row).
    pub jpeg: bool,
    pub bytes: Vec<u8>,
}

pub enum ScanEvent {
    Status(String),
    Page(RawPage),
}

pub struct Scanner {
    t: Box<dyn Transport>,
    pub info: DeviceInfo,
    pub log: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    Control,
    Inquiry,
}

impl Scanner {
    pub fn new(t: Box<dyn Transport>) -> Self {
        Self { t, info: DeviceInfo::default(), log: vec![] }
    }

    fn note(&mut self, s: String) {
        if self.log.len() > 400 {
            self.log.drain(0..100);
        }
        self.log.push(s);
    }

    fn enter(&mut self, mode: Mode) -> Result<(), String> {
        let bytes: [u8; 2] = match mode {
            Mode::Control => [0x1C, 0x58],
            Mode::Inquiry => [0x1C, 0x59],
        };
        self.t.write(&bytes)?;
        let r = self.t.read(1)?;
        self.note(format!("> FS {} < {:02X}", bytes[1] as char, r[0]));
        if r[0] != ACK {
            return Err(format!(
                "the scanner refused to switch mode (answer 0x{:02X}); it may be busy with another program",
                r[0]
            ));
        }
        Ok(())
    }

    /// Send one request and read its reply header and data block.
    fn request(&mut self, cmd: &[u8; 4], payload: &[u8]) -> Result<(ReplyHeader, Vec<u8>), String> {
        let mut tries = 0;
        loop {
            let mut msg = esci2::request_header(cmd, payload.len());
            if !payload.is_empty() {
                // Header and payload go as two writes, like sendRequest:paramBlock:.
                self.t.write(&msg)?;
                self.t.write(payload)?;
            } else {
                self.t.write(&msg)?;
            }
            let raw = self.t.read(esci2::REPLY_HEADER_LEN)?;
            let hdr = esci2::parse_reply_header(&raw)?;
            let data = if hdr.data_len > 0 { self.t.read(hdr.data_len)? } else { vec![] };
            msg.truncate(4);
            self.note(format!(
                "> {} ({} bytes) < {} {:?} +{} bytes",
                String::from_utf8_lossy(&msg),
                payload.len(),
                hdr.code,
                hdr.tokens.0.iter().map(|t| format!("{}{:?}", t.key, t.values)).collect::<Vec<_>>(),
                data.len()
            ));
            if let Some(nrd) = hdr.tokens.code("#nrd") {
                if (nrd == "BUSY" || nrd == "WUP ") && tries < 600 {
                    tries += 1;
                    std::thread::sleep(Duration::from_micros(0x10000));
                    continue;
                }
                if nrd == "RSVD" {
                    return Err("the scanner is reserved by another computer".into());
                }
            }
            return Ok((hdr, data));
        }
    }

    fn check_err(hdr: &ReplyHeader) -> Result<(), String> {
        if let Some(t) = hdr.tokens.get("#err") {
            let parts: Vec<String> = t
                .values
                .iter()
                .map(|v| match v {
                    esci2::Value::Code(c) => c.trim().to_string(),
                    esci2::Value::Num(n) => n.to_string(),
                    esci2::Value::Data(_) => String::new(),
                })
                .collect();
            return Err(explain_error(&parts.join(" ")));
        }
        Ok(())
    }

    /// Read INFO and CAPA (inquiry mode), then leave the mode.
    pub fn open(&mut self) -> Result<(), String> {
        self.enter(Mode::Inquiry)?;
        let (h, data) = self.request(b"INFO", &[])?;
        Self::check_err(&h)?;
        let info = esci2::parse_tokens(&data);
        let (h, data) = self.request(b"CAPA", &[])?;
        Self::check_err(&h)?;
        let caps = esci2::parse_tokens(&data);
        let _ = self.request(b"FIN ", &[]);

        let text = |k: &str| {
            info.data(k)
                .map(|d| String::from_utf8_lossy(d).trim_matches(|c: char| c == '\0' || c.is_whitespace()).to_string())
                .unwrap_or_default()
        };
        let area = info.sub_nums("#ADF", "AREA");
        let mut resolutions: Vec<u32> = caps.nums("#RSM").into_iter().filter(|v| *v > 0).map(|v| v as u32).collect();
        if caps.lists("#RSM", "RANG") && resolutions.len() >= 2 {
            let (lo, hi) = (resolutions[0], resolutions[1]);
            resolutions = [75u32, 100, 150, 200, 240, 300, 400, 600, 1200]
                .into_iter()
                .filter(|r| *r >= lo && *r <= hi)
                .collect();
        }
        if resolutions.is_empty() {
            resolutions = vec![100, 150, 200, 300, 400, 600];
        }
        resolutions.sort();
        resolutions.dedup();
        self.info = DeviceInfo {
            product: if text("#PRD").is_empty() { "EPSON RR-60".into() } else { text("#PRD") },
            serial: text("#S/N"),
            firmware: text("#VER"),
            has_duplex: info.lists("#ADF", "DPLX"),
            max_width_in: area.first().map(|v| *v as f64 / 100.0).unwrap_or(8.5),
            max_height_in: area.get(1).map(|v| *v as f64 / 100.0).unwrap_or(72.0),
            alignment: info.sub_code("#ADF", "ALGN").unwrap_or_else(|| "LEFT".into()),
            resolutions,
            has_job: info.has("#JOB"),
            info,
            caps,
        };
        Ok(())
    }

    /// Build the PARA block for these settings.
    pub fn parameters(&self, s: &ScanSettings) -> Vec<u8> {
        let caps = &self.info.caps;
        let has = |k: &str| caps.0.is_empty() || caps.has(k);
        let mut b = Builder::new();
        b.code("#ADF");
        if s.duplex {
            b.code("DPLX");
        }
        if s.paper == PaperSize::Auto && (caps.0.is_empty() || caps.lists("#ADF", "PEDT")) {
            b.code("PEDT");
        }
        b.code("#RSM").int(s.dpi as i64);
        b.code("#RSS").int(s.dpi as i64);
        b.code("#COL").code(s.color.code());
        b.code("#FMT").code(if s.jpeg_transfer { "JPG " } else { "RAW " });
        if s.jpeg_transfer && has("#JPG") {
            b.code("#JPG").dec(s.jpeg_quality);
        }
        if s.color == ColorMode::BlackWhite && has("#THR") {
            b.code("#THR").dec(s.threshold);
        }
        if s.color != ColorMode::BlackWhite && has("#GMM") {
            b.code("#GMM").code("UG18");
        }
        // Scan area in pixels.
        let max_w = self.info.max_width_in.max(1.0);
        let max_h = self.info.max_height_in.max(1.0);
        let (w_in, h_in) = s.paper.inches().unwrap_or((max_w, max_h));
        let (w_in, h_in) = (w_in.min(max_w), h_in.min(max_h));
        let dpi = s.dpi as f64;
        let x_in = match self.info.alignment.as_str() {
            "CNTR" => (max_w - w_in) * 0.5,
            "RIGT" => max_w - w_in,
            _ => 0.0,
        };
        b.code("#ACQ")
            .int((x_in * dpi).round() as i64)
            .int(0)
            .int((w_in * dpi).round() as i64)
            .int((h_in * dpi).round() as i64);
        if has("#BSZ") {
            b.code("#BSZ").int(262_144);
        }
        b.into_bytes()
    }

    /// Feed and scan until the scanner has no more paper. Calls `on_event` per page.
    pub fn scan(
        &mut self,
        s: &ScanSettings,
        cancel: &Arc<AtomicBool>,
        on_event: &mut dyn FnMut(ScanEvent),
    ) -> Result<usize, String> {
        on_event(ScanEvent::Status("Connecting to the scanner…".into()));
        self.enter(Mode::Control)?;
        let job = self.info.has_job;
        if job {
            let mut b = Builder::new();
            b.code("#STD");
            let _ = self.request(b"JOB ", b.bytes());
        }
        let result = self.scan_inner(s, cancel, on_event);
        if job {
            let mut b = Builder::new();
            b.code("#END");
            let _ = self.request(b"JOB ", b.bytes());
        }
        let _ = self.request(b"FIN ", &[]);
        result
    }

    fn scan_inner(
        &mut self,
        s: &ScanSettings,
        cancel: &Arc<AtomicBool>,
        on_event: &mut dyn FnMut(ScanEvent),
    ) -> Result<usize, String> {
        let para = self.parameters(s);
        let (h, _) = self.request(b"PARA", &para)?;
        Self::check_err(&h)?;
        match h.tokens.code("#par") {
            Some("OK  ") | None => {}
            Some(other) => return Err(format!("the scanner rejected these settings ({})", other.trim())),
        }
        on_event(ScanEvent::Status("Feeding paper…".into()));
        let (h, _) = self.request(b"TRDT", &[])?;
        Self::check_err(&h)?;

        struct Partial {
            width: usize,
            height: usize,
            dummy: usize,
            bytes: Vec<u8>,
        }
        let mut sides: [Option<Partial>; 2] = [None, None];
        let mut pages = 0usize;
        let mut idle = 0usize;
        let mut stop_after_page = false;
        loop {
            if cancel.load(Ordering::Relaxed) {
                let _ = self.request(b"CAN ", &[]);
                return Err("Scan cancelled.".into());
            }
            let (h, data) = self.request(b"IMG ", &[])?;
            if let Err(e) = Self::check_err(&h) {
                // transferImage: an error after at least one page (paper ran out) ends the
                // job normally; before any page it is a real error.
                if pages > 0 && sides.iter().all(|s| s.is_none()) {
                    self.note(format!("transfer ended by scanner: {e}"));
                    break;
                }
                return Err(e);
            }
            // #sus: the scanner suspends the job after this page (transferImage).
            if h.tokens.has("#sus") {
                stop_after_page = true;
            }
            if h.tokens.code("#atn") == Some("CAN ") {
                return Err("Scan cancelled on the scanner.".into());
            }
            let back = h.tokens.code("#typ") == Some("IMGB");
            let idx = back as usize;
            if h.tokens.has("#pst") {
                let v = h.tokens.nums("#pst");
                let width = v.first().copied().unwrap_or(0).max(0) as usize;
                let dummy = v.get(1).copied().unwrap_or(0).max(0) as usize;
                let height = v.get(2).copied().unwrap_or(0).max(0) as usize;
                sides[idx] = Some(Partial { width, height, dummy, bytes: Vec::new() });
                on_event(ScanEvent::Status(format!(
                    "Scanning page {} ({} side)…",
                    pages + 1,
                    if back { "back" } else { "front" }
                )));
            }
            if !data.is_empty() {
                let p = sides[idx].get_or_insert(Partial { width: 0, height: 0, dummy: 0, bytes: Vec::new() });
                p.bytes.extend_from_slice(&data);
            }
            if h.tokens.has("#pen") {
                let v = h.tokens.nums("#pen");
                if let Some(mut p) = sides[idx].take() {
                    if let Some(w) = v.first() {
                        if *w > 0 {
                            p.width = *w as usize;
                        }
                    }
                    if let Some(hh) = v.get(1) {
                        if *hh > 0 {
                            p.height = *hh as usize;
                        }
                    }
                    let page = finish_page(p.width, p.height, p.dummy, p.bytes, s, back);
                    pages += 1;
                    on_event(ScanEvent::Page(page));
                }
            }
            let between_pages = sides.iter().all(|s| s.is_none());
            if let Some(left) = h.tokens.nums("#lft").first() {
                if *left == 0 && between_pages {
                    break;
                }
            }
            if stop_after_page && between_pages {
                break;
            }
            if h.code != "IMG " && data.is_empty() && h.tokens.0.is_empty() {
                break;
            }
            // Guard: a scanner that keeps answering with nothing has finished.
            if data.is_empty() && !h.tokens.has("#pst") && !h.tokens.has("#pen") {
                idle += 1;
                if idle > 200 && between_pages {
                    self.note("no more data from the scanner; ending transfer".into());
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            } else {
                idle = 0;
            }
        }
        Ok(pages)
    }
}

fn finish_page(width: usize, height: usize, dummy: usize, bytes: Vec<u8>, s: &ScanSettings, back: bool) -> RawPage {
    if s.jpeg_transfer {
        return RawPage { back_side: back, width, height, color: s.color, dpi: s.dpi, jpeg: true, bytes };
    }
    // RAW: drop the per-line padding at the end of each line (ESCI2ImageHandle writeData:).
    let bpr = esci2::bytes_per_row(width, s.color.bits());
    let stride = bpr + dummy;
    let mut out = Vec::with_capacity(bpr * height);
    if stride > 0 {
        for line in bytes.chunks(stride) {
            if line.len() < bpr {
                break;
            }
            out.extend_from_slice(&line[..bpr]);
        }
    }
    // processPageEndInfo: the page is cut to the #pen size (real paper length).
    if height > 0 && out.len() > bpr * height {
        out.truncate(bpr * height);
    }
    let real_h = if bpr > 0 { out.len() / bpr } else { 0 };
    RawPage { back_side: back, width, height: real_h, color: s.color, dpi: s.dpi, jpeg: false, bytes: out }
}

/// Turn the scanner's error words into a sentence a person can act on.
pub fn explain_error(code: &str) -> String {
    let c = code.to_uppercase();
    let what = if c.contains("PE") && c.contains("ADF") {
        "No paper: put a sheet or receipt into the feeder and try again."
    } else if c.contains("PJ") {
        "Paper jam: open the scanner, remove the sheet and try again."
    } else if c.contains("DFED") || c.contains("DF") {
        "Two sheets went in at once: feed one sheet at a time."
    } else if c.contains("OPN") || c.contains("OPEN") {
        "The scanner cover is open: close it and try again."
    } else if c.contains("PRTC") {
        "The scanner stopped to protect the paper."
    } else if c.contains("LOCK") {
        "The scanner is locked by an administrator."
    } else {
        "The scanner reported an error."
    };
    format!("{what} (scanner code: {})", code.trim())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sim::SimTransport;

    #[test]
    fn full_scan_against_test_scanner() {
        let mut sc = Scanner::new(Box::new(SimTransport::new(2)));
        sc.open().unwrap();
        assert_eq!(sc.info.max_width_in, 8.5);
        assert!(sc.info.has_duplex);
        let cancel = Arc::new(AtomicBool::new(false));
        let mut pages = vec![];
        let n = sc
            .scan(&ScanSettings { dpi: 100, ..Default::default() }, &cancel, &mut |e| {
                if let ScanEvent::Page(p) = e {
                    pages.push(p)
                }
            })
            .unwrap();
        assert_eq!(n, 2);
        assert!(pages[0].jpeg);
        // Auto size on the test scanner: receipt on black; the trim finds the paper.
        let page = crate::output::decode(&pages[0]).unwrap();
        let c = crate::output::find_dark_edges(&page.image).expect("dark edges found");
        assert!(c[3] < 0.85 && c[0] > 0.2 && c[2] < 0.8, "{c:?}");
        assert!(image::load_from_memory(&pages[0].bytes).is_ok());
    }

    #[test]
    fn raw_scan_strips_padding() {
        let mut sc = Scanner::new(Box::new(SimTransport::new(1)));
        sc.open().unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let mut pages = vec![];
        let s = ScanSettings { dpi: 50, jpeg_transfer: false, color: ColorMode::Gray, ..Default::default() };
        sc.scan(&s, &cancel, &mut |e| {
            if let ScanEvent::Page(p) = e {
                pages.push(p)
            }
        })
        .unwrap();
        let p = &pages[0];
        assert_eq!(p.bytes.len(), p.width * p.height);
    }
}
