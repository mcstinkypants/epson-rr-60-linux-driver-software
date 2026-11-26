//! ESC/I-2 wire format: request headers, token encoding and token parsing.
//! See MECHANICS.md for where each rule comes from.

use std::fmt;

pub const ACK: u8 = 0x06;
pub const REQUEST_HEADER_LEN: usize = 12;
pub const REPLY_HEADER_LEN: usize = 64;

/// One value inside a token list.
#[derive(Clone, PartialEq)]
pub enum Value {
    /// `d%03u`, `i%07d` or `x%07X`.
    Num(i64),
    /// Any four-character code such as `C024`.
    Code(String),
    /// `h%03X` followed by bytes.
    Data(Vec<u8>),
}

impl fmt::Debug for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Num(n) => write!(f, "{n}"),
            Value::Code(c) => write!(f, "{:?}", c),
            Value::Data(d) => write!(f, "<{} bytes>", d.len()),
        }
    }
}

/// A `#key` and the values that follow it.
#[derive(Clone, Debug, PartialEq)]
pub struct Token {
    pub key: String,
    pub values: Vec<Value>,
}

/// Parsed list of tokens with handy lookups.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Tokens(pub Vec<Token>);

impl Tokens {
    pub fn get(&self, key: &str) -> Option<&Token> {
        self.0.iter().find(|t| t.key == key)
    }
    pub fn has(&self, key: &str) -> bool {
        self.get(key).is_some()
    }
    /// First value of a key as a code.
    pub fn code(&self, key: &str) -> Option<&str> {
        self.get(key).and_then(|t| match t.values.first() {
            Some(Value::Code(c)) => Some(c.as_str()),
            _ => None,
        })
    }
    /// Numbers of a key, in order.
    pub fn nums(&self, key: &str) -> Vec<i64> {
        self.get(key)
            .map(|t| {
                t.values
                    .iter()
                    .filter_map(|v| if let Value::Num(n) = v { Some(*n) } else { None })
                    .collect()
            })
            .unwrap_or_default()
    }
    /// Inside a key such as `#ADF`, the numbers that follow a sub-code such as `AREA`.
    pub fn sub_nums(&self, key: &str, sub: &str) -> Vec<i64> {
        let Some(t) = self.get(key) else { return vec![] };
        let mut out = vec![];
        let mut found = false;
        for v in &t.values {
            match v {
                Value::Code(c) if found => {
                    let _ = c;
                    break;
                }
                Value::Code(c) if c == sub => found = true,
                Value::Num(n) if found => out.push(*n),
                _ => {}
            }
        }
        out
    }
    /// Inside a key, the code that follows a sub-code (e.g. `#ADF` `ALGN` → `CNTR`).
    pub fn sub_code(&self, key: &str, sub: &str) -> Option<String> {
        let t = self.get(key)?;
        let mut it = t.values.iter();
        while let Some(v) = it.next() {
            if let Value::Code(c) = v {
                if c == sub {
                    if let Some(Value::Code(n)) = it.next() {
                        return Some(n.clone());
                    }
                }
            }
        }
        None
    }
    /// Whether a key lists a code anywhere among its values.
    pub fn lists(&self, key: &str, code: &str) -> bool {
        self.get(key)
            .map(|t| t.values.iter().any(|v| matches!(v, Value::Code(c) if c == code)))
            .unwrap_or(false)
    }
    pub fn data(&self, key: &str) -> Option<&[u8]> {
        self.get(key).and_then(|t| {
            t.values.iter().find_map(|v| if let Value::Data(d) = v { Some(d.as_slice()) } else { None })
        })
    }
}

/// Build the 12-byte request header: 4-char command + `x%07X` payload length.
pub fn request_header(cmd: &[u8; 4], payload_len: usize) -> Vec<u8> {
    let mut h = Vec::with_capacity(REQUEST_HEADER_LEN);
    h.extend_from_slice(cmd);
    h.extend_from_slice(format!("x{:07X}", payload_len).as_bytes());
    h
}

/// Builder for a PARA / JOB payload.
#[derive(Default)]
pub struct Builder {
    buf: Vec<u8>,
}

impl Builder {
    pub fn new() -> Self {
        Self::default()
    }
    /// Key or four-char code; shorter strings are padded with spaces.
    pub fn code(&mut self, c: &str) -> &mut Self {
        let mut b = [b' '; 4];
        for (i, ch) in c.bytes().take(4).enumerate() {
            b[i] = ch;
        }
        self.buf.extend_from_slice(&b);
        self
    }
    pub fn dec(&mut self, v: u32) -> &mut Self {
        self.buf.extend_from_slice(format!("d{:03}", v.min(999)).as_bytes());
        self
    }
    pub fn int(&mut self, v: i64) -> &mut Self {
        let v = v.clamp(-999_999, 9_999_999);
        self.buf.extend_from_slice(format!("i{:07}", v).as_bytes());
        self
    }
    #[allow(dead_code)]
    pub fn hex(&mut self, v: u32) -> &mut Self {
        self.buf.extend_from_slice(format!("x{:07X}", v & 0x0FFF_FFFF).as_bytes());
        self
    }
    pub fn data(&mut self, d: &[u8]) -> &mut Self {
        let len = d.len().min(0xFFF);
        self.buf.extend_from_slice(format!("h{:03X}", len).as_bytes());
        self.buf.extend_from_slice(&d[..len]);
        while self.buf.len() % 4 != 0 {
            self.buf.push(0);
        }
        self
    }
    pub fn bytes(&self) -> &[u8] {
        &self.buf
    }
    pub fn into_bytes(self) -> Vec<u8> {
        self.buf
    }
}

fn parse_num(s: &[u8], radix: u32) -> Option<i64> {
    let s = std::str::from_utf8(s).ok()?.trim();
    i64::from_str_radix(s, radix).ok()
}

/// Parse a token stream (reply header after the first 12 bytes, or a data block).
/// Reads 4 bytes at a time, as `ESCI2DataEnumerator nextObject` does.
pub fn parse_tokens(buf: &[u8]) -> Tokens {
    let mut out: Vec<Token> = vec![];
    let mut i = 0;
    while i + 4 <= buf.len() {
        let w = &buf[i..i + 4];
        if w.iter().all(|&b| b == 0) {
            break;
        }
        if w[0] == b'#' {
            let key = String::from_utf8_lossy(w).to_string();
            i += 4;
            if key == "#---" {
                break;
            }
            out.push(Token { key, values: vec![] });
            continue;
        }
        let value = match w[0] {
            b'd' => {
                i += 4;
                parse_num(&w[1..4], 10).map(Value::Num)
            }
            b'i' if i + 8 <= buf.len() => {
                let v = parse_num(&buf[i + 1..i + 8], 10).map(Value::Num);
                i += 8;
                v
            }
            b'x' if i + 8 <= buf.len() => {
                let v = parse_num(&buf[i + 1..i + 8], 16).map(Value::Num);
                i += 8;
                v
            }
            b'h' => match parse_num(&w[1..4], 16) {
                Some(len) => {
                    let len = len as usize;
                    let start = i + 4;
                    let end = (start + len).min(buf.len());
                    let d = buf[start..end].to_vec();
                    i = start + ((len + 3) & !3);
                    Some(Value::Data(d))
                }
                None => {
                    i += 4;
                    Some(Value::Code(String::from_utf8_lossy(w).to_string()))
                }
            },
            _ => {
                i += 4;
                Some(Value::Code(String::from_utf8_lossy(w).to_string()))
            }
        };
        if let (Some(v), Some(last)) = (value, out.last_mut()) {
            last.values.push(v);
        }
    }
    Tokens(out)
}

/// The 64-byte reply header: reply code, data length and header tokens.
#[derive(Clone, Debug)]
pub struct ReplyHeader {
    pub code: String,
    pub data_len: usize,
    pub tokens: Tokens,
}

pub fn parse_reply_header(buf: &[u8]) -> Result<ReplyHeader, String> {
    if buf.len() < REQUEST_HEADER_LEN {
        return Err(format!("reply too short ({} bytes)", buf.len()));
    }
    if buf[4] != b'x' {
        return Err(format!(
            "unexpected reply header {:?}",
            String::from_utf8_lossy(&buf[..REQUEST_HEADER_LEN])
        ));
    }
    let code = String::from_utf8_lossy(&buf[0..4]).to_string();
    let data_len = parse_num(&buf[5..12], 16).ok_or("bad reply length")? as usize;
    let tokens = parse_tokens(&buf[REQUEST_HEADER_LEN..]);
    Ok(ReplyHeader { code, data_len, tokens })
}

/// Bytes per row as `_ESCIGetBytesPerRow` computes it.
pub fn bytes_per_row(width: usize, bits_per_pixel: usize) -> usize {
    match bits_per_pixel {
        1 => (width + 7) / 8,
        8 | 16 | 24 | 32 | 48 => width * bits_per_pixel / 8,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_format() {
        assert_eq!(request_header(b"PARA", 0x2c), b"PARAx000002C".to_vec());
        assert_eq!(request_header(b"INFO", 0), b"INFOx0000000".to_vec());
    }

    #[test]
    fn roundtrip() {
        let mut b = Builder::new();
        b.code("#ADF").code("DPLX").code("PEDT").code("#RSM").int(300).code("#COL").code("C024");
        b.code("#JPG").dec(85).code("#ACQ").int(0).int(0).int(2550).int(3300);
        b.code("#PRD").data(b"RR-60");
        let t = parse_tokens(b.bytes());
        assert!(t.lists("#ADF", "DPLX"));
        assert_eq!(t.nums("#RSM"), vec![300]);
        assert_eq!(t.code("#COL"), Some("C024"));
        assert_eq!(t.nums("#JPG"), vec![85]);
        assert_eq!(t.nums("#ACQ"), vec![0, 0, 2550, 3300]);
        assert_eq!(t.data("#PRD"), Some(&b"RR-60"[..]));
    }

    #[test]
    fn reply_header() {
        let mut h = b"IMG x0001000#typIMGA#psti0000850i0000002i0001100#---".to_vec();
        h.resize(64, 0);
        let r = parse_reply_header(&h).unwrap();
        assert_eq!(r.code, "IMG ");
        assert_eq!(r.data_len, 0x1000);
        assert_eq!(r.tokens.code("#typ"), Some("IMGA"));
        assert_eq!(r.tokens.nums("#pst"), vec![850, 2, 1100]);
    }

    #[test]
    fn sub_values() {
        let t = parse_tokens(b"#ADFTYPEPAGEALGNCNTRAREAi0000850i0007200#VERh004abcd");
        assert_eq!(t.sub_nums("#ADF", "AREA"), vec![850, 7200]);
        assert_eq!(t.sub_code("#ADF", "ALGN").as_deref(), Some("CNTR"));
    }
}
