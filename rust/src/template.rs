use std::fmt::Write as _;

#[derive(Clone, Debug)]
enum Segment {
    Literal(String),
    Z,
    X,
    Y,
    S,
}

#[derive(Clone, Debug)]
pub struct UrlTemplate {
    segments: Vec<Segment>,
    pub hash: u64,
}

impl UrlTemplate {
    pub fn parse(url: &str) -> Result<Self, String> {
        let mut segments = Vec::new();
        let bytes = url.as_bytes();
        let mut lit_start = 0;
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'{' && i + 2 < bytes.len() && bytes[i + 2] == b'}' {
                let tok = match bytes[i + 1] {
                    b'z' => Segment::Z,
                    b'x' => Segment::X,
                    b'y' => Segment::Y,
                    b's' => Segment::S,
                    other => {
                        return Err(format!("Unknown format token {}", other as char));
                    }
                };
                if i > lit_start {
                    segments.push(Segment::Literal(url[lit_start..i].to_string()));
                }
                segments.push(tok);
                i += 3;
                lit_start = i;
            } else {
                i += 1;
            }
        }
        if lit_start < url.len() {
            segments.push(Segment::Literal(url[lit_start..].to_string()));
        }

        // FNV-1a 64-bit hash (matches C version identically for shared tile cache)
        let mut hash: u64 = 14695981039346656037;
        for &b in bytes {
            hash ^= b as u64;
            hash = hash.wrapping_mul(1099511628211);
        }

        Ok(Self { segments, hash })
    }

    pub fn expand(&self, zoom: i32, tx: u32, ty: u32, rng: &mut u64) -> String {
        let mut out = String::with_capacity(96);
        for seg in &self.segments {
            match seg {
                Segment::Literal(s) => out.push_str(s),
                Segment::Z => {
                    let _ = write!(out, "{zoom}");
                }
                Segment::X => {
                    let _ = write!(out, "{tx}");
                }
                Segment::Y => {
                    let _ = write!(out, "{ty}");
                }
                Segment::S => {
                    let v = xorshift64(rng);
                    out.push((b'a' + (v % 3) as u8) as char);
                }
            }
        }
        out
    }
}

#[inline]
pub fn xorshift64(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    x
}
