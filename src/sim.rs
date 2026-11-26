//! A pretend RR-60 that answers ESC/I-2 like the real one, so the driver and the app
//! can be tried with no scanner plugged in. It feeds a few sample "receipts".

use crate::driver::Transport;
use crate::esci2::{self, Builder};
use image::{ImageBuffer, Luma, Rgb};
use std::collections::VecDeque;

#[derive(Clone, Copy, PartialEq)]
enum SimMode {
    Idle,
    Inquiry,
    Control,
}

pub struct SimTransport {
    out: VecDeque<u8>,
    mode: SimMode,
    pending_cmd: Option<([u8; 4], usize)>,
    sheets_loaded: usize,
    // PARA state
    dpi: u32,
    color: String,
    jpeg: bool,
    duplex: bool,
    acq: (i64, i64, i64, i64),
    auto_len: bool,
    // transfer state: queued (header tokens, data) replies for IMG
    img_queue: VecDeque<(Vec<u8>, Vec<u8>)>,
    page_no: usize,
}

impl SimTransport {
    pub fn new(sheets: usize) -> Self {
        Self {
            out: VecDeque::new(),
            mode: SimMode::Idle,
            pending_cmd: None,
            sheets_loaded: sheets,
            dpi: 300,
            color: "C024".into(),
            jpeg: true,
            duplex: false,
            acq: (0, 0, 2550, 3300),
            auto_len: false,
            img_queue: VecDeque::new(),
            page_no: 0,
        }
    }

    fn reply(&mut self, code: &[u8; 4], header_tokens: &[u8], data: &[u8]) {
        let mut h = esci2::request_header(code, data.len());
        h.extend_from_slice(header_tokens);
        h.extend_from_slice(b"#---");
        h.resize(esci2::REPLY_HEADER_LEN, 0);
        self.out.extend(h);
        self.out.extend(data.iter().copied());
    }

    fn handle(&mut self, cmd: [u8; 4], payload: &[u8]) {
        match &cmd {
            b"INFO" => {
                let mut b = Builder::new();
                b.code("#ADF").code("TYPE").code("PAGE").code("DPLX").code("ALGN").code("CNTR");
                b.code("AREA").int(850).int(7200).code("AMIN").int(200).int(200);
                b.code("#PRD").data(b"RR-60 (test)");
                b.code("#S/N").data(b"TEST-SCANNER");
                b.code("#VER").data(b"1.00");
                b.code("#JOB").code("STD").code("END");
                b.code("#RSM").int(600);
                b.code("#BSZ").int(262_144);
                let d = b.into_bytes();
                self.reply(b"INFO", &[], &d);
            }
            b"CAPA" => {
                let mut b = Builder::new();
                b.code("#ADF").code("DPLX").code("PEDT").code("CRP ");
                b.code("#COL").code("C024").code("M008").code("M001");
                b.code("#FMT").code("RAW ").code("JPG ");
                b.code("#JPG").code("RANG").dec(1).dec(100);
                b.code("#THR").code("RANG").dec(0).dec(255);
                b.code("#GMM").code("UG10").code("UG18");
                b.code("#RSM").code("RANG").int(50).int(600);
                b.code("#RSS").code("RANG").int(50).int(600);
                b.code("#BSZ").code("RANG").int(65_536).int(1_048_576);
                let d = b.into_bytes();
                self.reply(b"CAPA", &[], &d);
            }
            b"FIN " => {
                self.mode = SimMode::Idle;
                self.reply(b"FIN ", &[], &[]);
            }
            b"JOB " => self.reply(b"JOB ", &[], &[]),
            b"CAN " => {
                self.img_queue.clear();
                self.reply(b"CAN ", &[], &[]);
            }
            b"PARA" => {
                let t = esci2::parse_tokens(payload);
                if let Some(v) = t.nums("#RSM").first() {
                    self.dpi = *v as u32;
                }
                if let Some(c) = t.code("#COL") {
                    self.color = c.to_string();
                }
                self.jpeg = t.code("#FMT") == Some("JPG ");
                self.duplex = t.lists("#ADF", "DPLX");
                self.auto_len = t.lists("#ADF", "PEDT");
                let a = t.nums("#ACQ");
                if a.len() == 4 {
                    self.acq = (a[0], a[1], a[2], a[3]);
                }
                self.reply(b"PARA", b"#parOK  ", &[]);
            }
            b"TRDT" => {
                if self.mode != SimMode::Control {
                    self.reply(b"TRDT", b"#errADF PE  ", &[]);
                } else if self.sheets_loaded == 0 {
                    self.reply(b"TRDT", b"#errADF PE  ", &[]);
                } else {
                    self.queue_pages();
                    self.reply(b"TRDT", &[], &[]);
                }
            }
            b"IMG " => {
                if let Some((h, d)) = self.img_queue.pop_front() {
                    self.reply(b"IMG ", &h, &d);
                } else {
                    let mut b = Builder::new();
                    b.code("#lft").int(0);
                    let t = b.into_bytes();
                    self.reply(b"IMG ", &t, &[]);
                }
            }
            _ => self.reply(&cmd, b"#errUNKNCMD ", &[]),
        }
    }

    fn queue_pages(&mut self) {
        let sheets = self.sheets_loaded;
        let sides = if self.duplex { 2 } else { 1 };
        let total = sheets * sides;
        let mut done = 0;
        for _ in 0..sheets {
            for side in 0..sides {
                done += 1;
                self.page_no += 1;
                let w = (self.acq.2.max(16)) as usize;
                let dpi = self.dpi as f64;
                let h = if self.auto_len {
                    // A 6.5 inch receipt plus the dark backing the sensor sees after the paper
                    // ends (what the real RR-60 sends past the end of a short receipt).
                    ((6.5 + 1.5) * dpi) as usize
                } else {
                    self.acq.3.max(16) as usize
                };
                let gray = self.color != "C024";
                let mono = self.color == "M001";
                let img = if self.auto_len {
                    // 3.2 inch receipt in the middle of a full-width black scan.
                    let rw = ((3.2 * dpi) as usize).min(w);
                    let rh = (6.5 * dpi) as usize;
                    let receipt = render_sample(rw, rh, self.page_no, side == 1, gray);
                    let mut full = ImageBuffer::from_pixel(w as u32, h as u32, Rgb([14, 14, 16]));
                    image::imageops::overlay(&mut full, &receipt, ((w - rw) / 2) as i64, 0);
                    full
                } else {
                    render_sample(w, h, self.page_no, side == 1, gray)
                };
                let (bytes, dummy) = if self.jpeg {
                    let mut buf = std::io::Cursor::new(Vec::new());
                    let enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 80);
                    if gray {
                        let g: ImageBuffer<Luma<u8>, Vec<u8>> = image::DynamicImage::ImageRgb8(img).to_luma8();
                        g.write_with_encoder(enc).unwrap();
                    } else {
                        img.write_with_encoder(enc).unwrap();
                    }
                    (buf.into_inner(), 0)
                } else {
                    let dummy = 2usize;
                    let mut out = vec![];
                    let g = image::DynamicImage::ImageRgb8(img.clone()).to_luma8();
                    for y in 0..h {
                        if mono {
                            let bpr = w.div_ceil(8);
                            let mut row = vec![0u8; bpr];
                            for x in 0..w {
                                if g.get_pixel(x as u32, y as u32).0[0] < 128 {
                                    row[x / 8] |= 0x80 >> (x % 8);
                                }
                            }
                            out.extend(row);
                        } else if gray {
                            for x in 0..w {
                                out.push(g.get_pixel(x as u32, y as u32).0[0]);
                            }
                        } else {
                            for x in 0..w {
                                out.extend(img.get_pixel(x as u32, y as u32).0);
                            }
                        }
                        out.extend(std::iter::repeat(0xEE).take(dummy));
                    }
                    (out, dummy)
                };
                let typ = if side == 1 { "IMGB" } else { "IMGA" };
                for (i, c) in bytes.chunks(262_144).enumerate() {
                    let mut b = Builder::new();
                    b.code("#typ").code(typ);
                    if i == 0 {
                        b.code("#pst").int(w as i64).int(dummy as i64).int(h as i64);
                    }
                    self.img_queue.push_back((b.into_bytes(), c.to_vec()));
                }
                // Page end goes in its own reply (the 64-byte header has 52 bytes for tokens).
                let mut b = Builder::new();
                b.code("#typ").code(typ);
                b.code("#pen").int(w as i64).int(h as i64);
                b.code("#lft").int((total - done) as i64);
                self.img_queue.push_back((b.into_bytes(), vec![]));
            }
        }
        // The pretend feeder is refilled for the next scan.
    }
}

impl Transport for SimTransport {
    fn write(&mut self, data: &[u8]) -> Result<(), String> {
        if let Some((cmd, len)) = self.pending_cmd.take() {
            let payload = &data[..len.min(data.len())];
            self.handle(cmd, payload);
            return Ok(());
        }
        if data.len() == 2 && data[0] == 0x1C {
            let ok = match data[1] {
                0x58 => {
                    self.mode = SimMode::Control;
                    true
                }
                0x59 => {
                    self.mode = SimMode::Inquiry;
                    true
                }
                _ => false,
            };
            self.out.push_back(if ok { esci2::ACK } else { 0x15 });
            return Ok(());
        }
        if data.len() >= 12 && data[4] == b'x' {
            let cmd = [data[0], data[1], data[2], data[3]];
            let len = usize::from_str_radix(std::str::from_utf8(&data[5..12]).unwrap_or("0"), 16).unwrap_or(0);
            if len > 0 && data.len() == 12 {
                self.pending_cmd = Some((cmd, len));
            } else {
                self.handle(cmd, &data[12..]);
            }
            return Ok(());
        }
        Err("test scanner: unrecognised bytes".into())
    }

    fn read(&mut self, len: usize) -> Result<Vec<u8>, String> {
        if self.out.len() < len {
            return Err("test scanner: nothing to read".into());
        }
        Ok(self.out.drain(..len).collect())
    }

    fn describe(&self) -> String {
        "built-in test scanner".into()
    }
}

/// Draw a plausible sample receipt / document page.
fn render_sample(w: usize, h: usize, page: usize, back: bool, gray: bool) -> ImageBuffer<Rgb<u8>, Vec<u8>> {
    let paper = Rgb([250, 249, 244]);
    let mut img = ImageBuffer::from_pixel(w as u32, h as u32, paper);
    let unit = (w as f32 / 85.0).max(1.0); // ~ 1/10 inch on full width
    let accent = if gray { Rgb([90, 90, 90]) } else { [Rgb([40, 90, 170]), Rgb([170, 60, 50]), Rgb([40, 130, 80])][page % 3] };
    let ink = Rgb([45, 45, 50]);
    let mut rect = |x0: f32, y0: f32, x1: f32, y1: f32, c: Rgb<u8>| {
        let (x0, y0) = ((x0 * unit) as u32, (y0 * unit) as u32);
        let (x1, y1) = (((x1 * unit) as u32).min(w as u32), ((y1 * unit) as u32).min(h as u32));
        for y in y0..y1 {
            for x in x0..x1 {
                img.put_pixel(x, y, c);
            }
        }
    };
    let rows = (h as f32 / unit) as usize;
    if back {
        rect(10.0, 10.0, 60.0, 13.0, ink);
        for i in 0..((rows.saturating_sub(30)) / 6).min(10) {
            rect(10.0, 22.0 + i as f32 * 6.0, 50.0 + ((i * 13) % 25) as f32, 24.0 + i as f32 * 6.0, Rgb([150, 150, 150]));
        }
        return img;
    }
    // Header band and logo square.
    rect(8.0, 6.0, 77.0, 16.0, accent);
    rect(10.0, 8.0, 18.0, 14.0, Rgb([255, 255, 255]));
    // Text lines with prices on the right.
    let mut y = 22.0;
    let mut i = 0;
    while (y + 3.0) < rows as f32 - 14.0 && i < 60 {
        let len = 25.0 + ((i * 17 + page * 7) % 30) as f32;
        rect(10.0, y, 10.0 + len, y + 2.0, ink);
        rect(64.0, y, 75.0, y + 2.0, ink);
        y += 5.0;
        i += 1;
    }
    // Total line and a barcode.
    let yb = (rows as f32 - 12.0).max(y);
    rect(10.0, yb - 3.0, 75.0, yb - 2.5, ink);
    let mut x = 20.0;
    let mut k = page * 3 + 1;
    while x < 65.0 {
        let bw = 0.4 + (k % 3) as f32 * 0.35;
        rect(x, yb, x + bw, yb + 7.0, Rgb([20, 20, 20]));
        x += bw + 0.5 + ((k * 7) % 4) as f32 * 0.2;
        k += 1;
    }
    img
}
