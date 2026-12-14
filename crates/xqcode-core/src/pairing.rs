use crate::error::{CoreError, CoreResult};
use chrono::{DateTime, Duration, Utc};
use parking_lot::Mutex;
use uuid::Uuid;
use xqcode_proto::{PairedDevice, PairingTicket};

pub const DEFAULT_TICKET_TTL_SECS: u64 = 300;
pub const MIN_TICKET_TTL_SECS: u64 = 30;
pub const MAX_TICKET_TTL_SECS: u64 = 900;
pub const MAX_ACTIVE_TICKETS: usize = 64;

const MAX_URI_FIELD_LEN: usize = 512;

// ---------------------------------------------------------------------------
// OS CSPRNG & Base64url (RFC 4648 Section 5, unpadded)
// ---------------------------------------------------------------------------

/// Fills a fixed-size buffer with cryptographically secure random bytes from the OS.
pub fn random_bytes<const N: usize>() -> CoreResult<[u8; N]> {
    #[cfg(unix)]
    {
        use std::io::Read;
        let mut buf = [0u8; N];
        let mut file = std::fs::File::open("/dev/urandom").map_err(|e| {
            CoreError::Other(format!("failed to open OS CSPRNG (/dev/urandom): {e}"))
        })?;
        file.read_exact(&mut buf).map_err(|e| {
            CoreError::Other(format!("failed to read OS CSPRNG (/dev/urandom): {e}"))
        })?;
        Ok(buf)
    }
    #[cfg(not(unix))]
    {
        Err(CoreError::Other(
            "OS CSPRNG (/dev/urandom) is unavailable on this platform".to_string(),
        ))
    }
}

/// Encodes bytes using RFC 4648 Section 5 base64url alphabet without `=` padding.
pub fn base64url_encode_no_pad(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((bytes.len() * 4).div_ceil(3));
    let mut i = 0;
    while i + 3 <= bytes.len() {
        let n =
            (u32::from(bytes[i]) << 16) | (u32::from(bytes[i + 1]) << 8) | u32::from(bytes[i + 2]);
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        out.push(TABLE[(n & 0x3F) as usize] as char);
        i += 3;
    }
    let rem = bytes.len() - i;
    if rem == 1 {
        let n = u32::from(bytes[i]) << 16;
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
    } else if rem == 2 {
        let n = (u32::from(bytes[i]) << 16) | (u32::from(bytes[i + 1]) << 8);
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
    }
    out
}

/// Generates a 256-bit CSPRNG secret encoded as unpadded base64url (43 ASCII characters).
pub fn generate_secret_token() -> CoreResult<String> {
    let raw = random_bytes::<32>()?;
    Ok(base64url_encode_no_pad(&raw))
}

// ---------------------------------------------------------------------------
// Pure-Rust FIPS 180-4 SHA-256 & Constant-Time Equality
// ---------------------------------------------------------------------------

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

const SHA256_H0: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

/// Computes FIPS 180-4 SHA-256 digest of `data`.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut state = SHA256_H0;

    let (blocks, rem) = data.as_chunks::<64>();
    for block in blocks {
        sha256_compress(&mut state, block);
    }

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut tail = [0u8; 128];
    tail[..rem.len()].copy_from_slice(rem);
    tail[rem.len()] = 0x80;

    let final_len = if rem.len() < 56 { 64 } else { 128 };
    tail[final_len - 8..final_len].copy_from_slice(&bit_len.to_be_bytes());
    let first_block: &[u8; 64] = tail[..64].try_into().expect("64-byte slice");
    sha256_compress(&mut state, first_block);
    if final_len == 128 {
        let second_block: &[u8; 64] = tail[64..128].try_into().expect("64-byte slice");
        sha256_compress(&mut state, second_block);
    }

    let mut out = [0u8; 32];
    for (i, word) in state.iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn sha256_compress(state: &mut [u32; 8], block: &[u8; 64]) {
    let mut w = [0u32; 64];
    let (words, _) = block.as_chunks::<4>();
    for (dst, &chunk) in w.iter_mut().zip(words.iter()) {
        *dst = u32::from_be_bytes(chunk);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }

    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let temp1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(SHA256_K[i])
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let temp2 = s0.wrapping_add(maj);

        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(temp1);
        d = c;
        c = b;
        b = a;
        a = temp1.wrapping_add(temp2);
    }

    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
    state[5] = state[5].wrapping_add(f);
    state[6] = state[6].wrapping_add(g);
    state[7] = state[7].wrapping_add(h);
}

/// Computes lowercase hex-encoded SHA-256 digest (64 ASCII hex chars).
pub fn sha256_hex(data: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = sha256(data);
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

/// Constant-time equality comparison for equal-length byte slices.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

// ---------------------------------------------------------------------------
// Pairing URI Builder & Strict Parser (`xqcode://pair?...`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedPairingUri {
    pub host_name: String,
    pub endpoint: String,
    pub token: String,
    pub expires_at: DateTime<Utc>,
}

/// Builds a canonical `xqcode://pair?...` URI with RFC 3986 percent-encoded query parameters.
pub fn build_pairing_uri(
    host_name: &str,
    endpoint: &str,
    token: &str,
    expires_at: DateTime<Utc>,
) -> String {
    format!(
        "xqcode://pair?host={}&endpoint={}&token={}&exp={}",
        percent_encode(host_name),
        percent_encode(endpoint),
        percent_encode(token),
        expires_at.timestamp()
    )
}

/// Strictly validates and parses a `xqcode://pair?...` URI.
pub fn parse_pairing_uri(uri: &str) -> CoreResult<ParsedPairingUri> {
    if uri.is_empty() || uri.len() > 2048 {
        return Err(CoreError::InvalidInput(
            "pairing URI is empty or exceeds maximum length".to_string(),
        ));
    }
    if uri
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || is_shell_metachar_raw(c))
    {
        return Err(CoreError::InvalidInput(
            "pairing URI contains disallowed control, whitespace, or shell metacharacters"
                .to_string(),
        ));
    }

    let Some(query) = uri.strip_prefix("xqcode://pair?") else {
        return Err(CoreError::InvalidInput(
            "pairing URI must use the `xqcode://pair?...` scheme".to_string(),
        ));
    };
    if query.is_empty() {
        return Err(CoreError::InvalidInput(
            "pairing URI query string is empty".to_string(),
        ));
    }

    let mut host_name: Option<String> = None;
    let mut endpoint: Option<String> = None;
    let mut token: Option<String> = None;
    let mut exp: Option<DateTime<Utc>> = None;

    for pair in query.split('&') {
        let Some((raw_k, raw_v)) = pair.split_once('=') else {
            return Err(CoreError::InvalidInput(
                "malformed query parameter in pairing URI".to_string(),
            ));
        };
        let key = percent_decode(raw_k)?;
        let value = percent_decode(raw_v)?;
        match key.as_str() {
            "host" => {
                if host_name.is_some() {
                    return Err(CoreError::InvalidInput(
                        "duplicate `host` parameter in pairing URI".to_string(),
                    ));
                }
                host_name = Some(value);
            }
            "endpoint" => {
                if endpoint.is_some() {
                    return Err(CoreError::InvalidInput(
                        "duplicate `endpoint` parameter in pairing URI".to_string(),
                    ));
                }
                endpoint = Some(value);
            }
            "token" => {
                if token.is_some() {
                    return Err(CoreError::InvalidInput(
                        "duplicate `token` parameter in pairing URI".to_string(),
                    ));
                }
                token = Some(value);
            }
            "exp" => {
                if exp.is_some() {
                    return Err(CoreError::InvalidInput(
                        "duplicate `exp` parameter in pairing URI".to_string(),
                    ));
                }
                let ts: i64 = value.parse().map_err(|_| {
                    CoreError::InvalidInput("invalid `exp` unix timestamp in pairing URI".into())
                })?;
                if ts < 0 {
                    return Err(CoreError::InvalidInput(
                        "negative `exp` unix timestamp in pairing URI".into(),
                    ));
                }
                let dt = DateTime::from_timestamp(ts, 0).ok_or_else(|| {
                    CoreError::InvalidInput("out-of-range `exp` unix timestamp".into())
                })?;
                exp = Some(dt);
            }
            _ => {
                return Err(CoreError::InvalidInput(format!(
                    "unexpected query parameter `{key}` in pairing URI"
                )));
            }
        }
    }

    let host_name =
        host_name.ok_or_else(|| CoreError::InvalidInput("missing `host` in pairing URI".into()))?;
    let endpoint = endpoint
        .ok_or_else(|| CoreError::InvalidInput("missing `endpoint` in pairing URI".into()))?;
    let token =
        token.ok_or_else(|| CoreError::InvalidInput("missing `token` in pairing URI".into()))?;
    let expires_at =
        exp.ok_or_else(|| CoreError::InvalidInput("missing `exp` in pairing URI".into()))?;

    validate_host_name(&host_name)?;
    validate_endpoint(&endpoint)?;
    validate_token(&token)?;

    Ok(ParsedPairingUri {
        host_name,
        endpoint,
        token,
        expires_at,
    })
}

fn is_shell_metachar_raw(c: char) -> bool {
    matches!(
        c,
        ';' | '|' | '`' | '$' | '<' | '>' | '(' | ')' | '{' | '}' | '\\' | '\'' | '"' | '!'
    )
}

fn is_shell_metachar_decoded(c: char) -> bool {
    is_shell_metachar_raw(c) || matches!(c, '&' | '*' | '?' | '#')
}

fn validate_host_name(host_name: &str) -> CoreResult<()> {
    let trimmed = host_name.trim();
    if trimmed.is_empty() || host_name.len() > MAX_URI_FIELD_LEN {
        return Err(CoreError::InvalidInput(
            "pairing `host` must be non-empty and <= 512 bytes".to_string(),
        ));
    }
    if host_name
        .chars()
        .any(|c| c.is_control() || is_shell_metachar_decoded(c))
    {
        return Err(CoreError::InvalidInput(
            "pairing `host` contains forbidden characters".to_string(),
        ));
    }
    Ok(())
}

fn validate_endpoint(endpoint: &str) -> CoreResult<()> {
    if endpoint.is_empty() || endpoint.len() > MAX_URI_FIELD_LEN {
        return Err(CoreError::InvalidInput(
            "pairing `endpoint` must be non-empty and <= 512 bytes".to_string(),
        ));
    }
    if endpoint
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || is_shell_metachar_decoded(c))
    {
        return Err(CoreError::InvalidInput(
            "pairing `endpoint` contains forbidden characters".to_string(),
        ));
    }
    Ok(())
}

fn validate_token(token: &str) -> CoreResult<()> {
    if token.is_empty() || token.len() > MAX_URI_FIELD_LEN {
        return Err(CoreError::InvalidInput(
            "pairing `token` must be non-empty and <= 512 bytes".to_string(),
        ));
    }
    if !token
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(CoreError::InvalidInput(
            "pairing `token` contains forbidden characters".to_string(),
        ));
    }
    Ok(())
}

fn percent_encode(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0F) as usize] as char);
        }
    }
    out
}

fn percent_decode(input: &str) -> CoreResult<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(CoreError::InvalidInput(
                    "truncated percent-encoding in pairing URI".to_string(),
                ));
            }
            let hi = from_hex_digit(bytes[i + 1])?;
            let lo = from_hex_digit(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out)
        .map_err(|_| CoreError::InvalidInput("invalid UTF-8 in pairing URI parameter".to_string()))
}

fn from_hex_digit(b: u8) -> CoreResult<u8> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(CoreError::InvalidInput(
            "invalid hex digit in percent-encoding".to_string(),
        )),
    }
}

// ---------------------------------------------------------------------------
// Pure-Rust ISO/IEC 18004 QR Code Encoder (Byte Mode, ECC Level L, V1..=V10)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct QrVersionSpec {
    version: usize,
    max_bytes: usize,
    total_data_codewords: usize,
    ecc_per_block: usize,
    g1_blocks: usize,
    g1_data: usize,
    g2_blocks: usize,
    g2_data: usize,
    char_count_bits: usize,
    alignment_centers: &'static [usize],
}

const QR_VERSIONS_L: [QrVersionSpec; 10] = [
    QrVersionSpec {
        version: 1,
        max_bytes: 17,
        total_data_codewords: 19,
        ecc_per_block: 7,
        g1_blocks: 1,
        g1_data: 19,
        g2_blocks: 0,
        g2_data: 0,
        char_count_bits: 8,
        alignment_centers: &[],
    },
    QrVersionSpec {
        version: 2,
        max_bytes: 32,
        total_data_codewords: 34,
        ecc_per_block: 10,
        g1_blocks: 1,
        g1_data: 34,
        g2_blocks: 0,
        g2_data: 0,
        char_count_bits: 8,
        alignment_centers: &[6, 18],
    },
    QrVersionSpec {
        version: 3,
        max_bytes: 53,
        total_data_codewords: 55,
        ecc_per_block: 15,
        g1_blocks: 1,
        g1_data: 55,
        g2_blocks: 0,
        g2_data: 0,
        char_count_bits: 8,
        alignment_centers: &[6, 22],
    },
    QrVersionSpec {
        version: 4,
        max_bytes: 78,
        total_data_codewords: 80,
        ecc_per_block: 20,
        g1_blocks: 1,
        g1_data: 80,
        g2_blocks: 0,
        g2_data: 0,
        char_count_bits: 8,
        alignment_centers: &[6, 26],
    },
    QrVersionSpec {
        version: 5,
        max_bytes: 106,
        total_data_codewords: 108,
        ecc_per_block: 26,
        g1_blocks: 1,
        g1_data: 108,
        g2_blocks: 0,
        g2_data: 0,
        char_count_bits: 8,
        alignment_centers: &[6, 30],
    },
    QrVersionSpec {
        version: 6,
        max_bytes: 134,
        total_data_codewords: 136,
        ecc_per_block: 18,
        g1_blocks: 2,
        g1_data: 68,
        g2_blocks: 0,
        g2_data: 0,
        char_count_bits: 8,
        alignment_centers: &[6, 34],
    },
    QrVersionSpec {
        version: 7,
        max_bytes: 154,
        total_data_codewords: 156,
        ecc_per_block: 20,
        g1_blocks: 2,
        g1_data: 78,
        g2_blocks: 0,
        g2_data: 0,
        char_count_bits: 8,
        alignment_centers: &[6, 22, 38],
    },
    QrVersionSpec {
        version: 8,
        max_bytes: 192,
        total_data_codewords: 194,
        ecc_per_block: 24,
        g1_blocks: 2,
        g1_data: 97,
        g2_blocks: 0,
        g2_data: 0,
        char_count_bits: 8,
        alignment_centers: &[6, 24, 42],
    },
    QrVersionSpec {
        version: 9,
        max_bytes: 230,
        total_data_codewords: 232,
        ecc_per_block: 30,
        g1_blocks: 2,
        g1_data: 116,
        g2_blocks: 0,
        g2_data: 0,
        char_count_bits: 8,
        alignment_centers: &[6, 26, 46],
    },
    QrVersionSpec {
        version: 10,
        max_bytes: 271,
        total_data_codewords: 274,
        ecc_per_block: 18,
        g1_blocks: 2,
        g1_data: 68,
        g2_blocks: 2,
        g2_data: 69,
        char_count_bits: 16,
        alignment_centers: &[6, 28, 50],
    },
];

/// Encodes `data` into an ISO/IEC 18004 QR code matrix (Byte mode, ECC Level L, Versions 1–10).
///
/// `true` represents a dark module and `false` represents a light module.
pub fn encode_qr_matrix(data: &str) -> CoreResult<Vec<Vec<bool>>> {
    let payload = data.as_bytes();
    let spec = QR_VERSIONS_L
        .iter()
        .copied()
        .find(|s| payload.len() <= s.max_bytes)
        .ok_or_else(|| {
            CoreError::InvalidInput(format!(
                "QR payload length {} exceeds maximum capacity of 271 bytes (Version 10-L)",
                payload.len()
            ))
        })?;

    let data_codewords = encode_byte_mode_codewords(payload, spec);
    let interleaved = build_interleaved_codewords(&data_codewords, spec);

    let size = 21 + 4 * (spec.version - 1);
    let mut base = vec![vec![false; size]; size];
    let mut is_function = vec![vec![false; size]; size];

    place_function_patterns(&mut base, &mut is_function, spec);
    place_data_bits(&mut base, &is_function, &interleaved);

    // Evaluate all 8 ISO-18004 masks and pick the lowest penalty matrix.
    let mut best_matrix: Option<Vec<Vec<bool>>> = None;
    let mut best_penalty = u32::MAX;
    for mask in 0u8..8u8 {
        let mut candidate = base.clone();
        apply_mask(&mut candidate, &is_function, mask);
        write_format_info(&mut candidate, mask);
        let penalty = evaluate_penalty(&candidate);
        if penalty < best_penalty {
            best_penalty = penalty;
            best_matrix = Some(candidate);
        }
    }

    Ok(best_matrix.expect("mask loop always runs 8 times"))
}

/// Renders a QR matrix to compact UTF-8 half-block text (`█`, `▀`, `▄`, ` `) with a 2-module quiet zone.
///
/// Uses dark-terminal contrast (light/quiet-zone modules as `█`, dark modules as ` `) so the
/// 2-module bright quiet zone frames dark QR modules cleanly on dark terminal backgrounds.
pub fn render_qr_ascii(matrix: &[Vec<bool>]) -> String {
    if matrix.is_empty() {
        return String::new();
    }
    let height = matrix.len();
    let width = matrix[0].len();
    let quiet = 2usize;
    let padded_h = height + quiet * 2;
    let padded_w = width + quiet * 2;

    let is_light = |r: usize, c: usize| -> bool {
        if r < quiet || r >= quiet + height || c < quiet || c >= quiet + width {
            true
        } else {
            !matrix[r - quiet][c - quiet]
        }
    };

    let mut lines = Vec::with_capacity(padded_h.div_ceil(2));
    let mut r = 0;
    while r < padded_h {
        let mut line = String::with_capacity(padded_w * 3);
        for c in 0..padded_w {
            let top_light = is_light(r, c);
            let bot_light = if r + 1 < padded_h {
                is_light(r + 1, c)
            } else {
                true
            };
            let ch = match (top_light, bot_light) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            };
            line.push(ch);
        }
        lines.push(line);
        r += 2;
    }
    lines.join("\n")
}

fn encode_byte_mode_codewords(payload: &[u8], spec: QrVersionSpec) -> Vec<u8> {
    let total_data_bits = spec.total_data_codewords * 8;
    let mut bits = Vec::with_capacity(total_data_bits);

    // Mode indicator: Byte mode = 0100 (4 bits).
    push_bits(&mut bits, 0b0100, 4);
    // Character count indicator (8 bits for V1-9, 16 bits for V10).
    push_bits(&mut bits, payload.len() as u32, spec.char_count_bits);
    // Data bytes (MSB first).
    for &b in payload {
        push_bits(&mut bits, u32::from(b), 8);
    }
    // Terminator (up to 4 zero bits).
    let term_len = (total_data_bits - bits.len()).min(4);
    push_bits(&mut bits, 0, term_len);
    // Pad to byte boundary.
    while bits.len() % 8 != 0 {
        bits.push(false);
    }

    let mut codewords = Vec::with_capacity(spec.total_data_codewords);
    for chunk in bits.as_chunks::<8>().0 {
        let mut byte = 0u8;
        for &bit in chunk {
            byte = (byte << 1) | u8::from(bit);
        }
        codewords.push(byte);
    }

    // Pad alternating 0xEC, 0x11.
    let pad_bytes = [0xECu8, 0x11u8];
    let mut pad_idx = 0;
    while codewords.len() < spec.total_data_codewords {
        codewords.push(pad_bytes[pad_idx % 2]);
        pad_idx += 1;
    }
    codewords
}

fn push_bits(bits: &mut Vec<bool>, val: u32, count: usize) {
    for shift in (0..count).rev() {
        bits.push(((val >> shift) & 1) != 0);
    }
}

fn build_interleaved_codewords(data: &[u8], spec: QrVersionSpec) -> Vec<u8> {
    let generator = rs_generator_poly(spec.ecc_per_block);
    let mut data_blocks: Vec<&[u8]> = Vec::with_capacity(spec.g1_blocks + spec.g2_blocks);
    let mut ecc_blocks: Vec<Vec<u8>> = Vec::with_capacity(spec.g1_blocks + spec.g2_blocks);

    let mut offset = 0;
    for _ in 0..spec.g1_blocks {
        let block = &data[offset..offset + spec.g1_data];
        offset += spec.g1_data;
        ecc_blocks.push(rs_compute_ecc(block, &generator));
        data_blocks.push(block);
    }
    for _ in 0..spec.g2_blocks {
        let block = &data[offset..offset + spec.g2_data];
        offset += spec.g2_data;
        ecc_blocks.push(rs_compute_ecc(block, &generator));
        data_blocks.push(block);
    }

    let max_data_len = spec.g1_data.max(spec.g2_data);
    let total_blocks = spec.g1_blocks + spec.g2_blocks;
    let mut out = Vec::with_capacity(spec.total_data_codewords + total_blocks * spec.ecc_per_block);

    for i in 0..max_data_len {
        for block in &data_blocks {
            if i < block.len() {
                out.push(block[i]);
            }
        }
    }
    for i in 0..spec.ecc_per_block {
        for ecc in &ecc_blocks {
            out.push(ecc[i]);
        }
    }
    out
}

/// Multiplies two elements in GF(256) modulo primitive polynomial `x^8 + x^4 + x^3 + x^2 + 1` (`0x11D`).
fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut res = 0u8;
    while b != 0 {
        if (b & 1) != 0 {
            res ^= a;
        }
        let carry = a & 0x80;
        a <<= 1;
        if carry != 0 {
            a ^= 0x1D;
        }
        b >>= 1;
    }
    res
}

/// Builds the Reed-Solomon generator polynomial of degree `degree` over GF(256).
/// Returned coefficients exclude the leading `1` term (`len == degree`), ordered highest to lowest power.
fn rs_generator_poly(degree: usize) -> Vec<u8> {
    let mut poly = vec![0u8; degree];
    poly[degree - 1] = 1;
    let mut root = 1u8;
    for _ in 0..degree {
        for j in 0..degree {
            poly[j] = gf_mul(poly[j], root);
            if j + 1 < degree {
                poly[j] ^= poly[j + 1];
            }
        }
        root = gf_mul(root, 2);
    }
    poly
}

fn rs_compute_ecc(data: &[u8], generator: &[u8]) -> Vec<u8> {
    let mut rem = vec![0u8; generator.len()];
    for &byte in data {
        let factor = byte ^ rem[0];
        rem.rotate_left(1);
        rem[generator.len() - 1] = 0;
        for (r, &g) in rem.iter_mut().zip(generator.iter()) {
            *r ^= gf_mul(g, factor);
        }
    }
    rem
}

fn place_function_patterns(
    matrix: &mut [Vec<bool>],
    is_function: &mut [Vec<bool>],
    spec: QrVersionSpec,
) {
    let n = matrix.len();

    // 1. Finder patterns (7x7) + 1-module light separators at 3 corners.
    place_finder(matrix, is_function, 0, 0);
    place_finder(matrix, is_function, 0, n - 7);
    place_finder(matrix, is_function, n - 7, 0);

    // 2. Timing patterns (row 6 and col 6).
    for i in 8..(n - 8) {
        let dark = (i % 2) == 0;
        set_fn(matrix, is_function, 6, i, dark);
        set_fn(matrix, is_function, i, 6, dark);
    }

    // 3. Alignment patterns (5x5), skipping the 3 corners overlapping finders.
    let centers = spec.alignment_centers;
    for (ri, &r) in centers.iter().enumerate() {
        for (ci, &c) in centers.iter().enumerate() {
            let overlaps_finder = (ri == 0 && ci == 0)
                || (ri == 0 && ci == centers.len() - 1)
                || (ri == centers.len() - 1 && ci == 0);
            if !overlaps_finder {
                place_alignment(matrix, is_function, r, c);
            }
        }
    }

    // 4. Reserve Format Info areas (written per mask later).
    for i in 0..=8 {
        if i != 6 {
            set_fn(matrix, is_function, 8, i, false);
            set_fn(matrix, is_function, i, 8, false);
        }
    }
    for i in (n - 8)..n {
        set_fn(matrix, is_function, 8, i, false);
    }
    for i in (n - 7)..n {
        set_fn(matrix, is_function, i, 8, false);
    }

    // 5. Dark module at (4 * version + 9, 8) == (n - 8, 8).
    set_fn(matrix, is_function, 4 * spec.version + 9, 8, true);

    // 6. Version Information (18-bit BCH(18, 6) for Versions 7..=10).
    if spec.version >= 7 {
        let vbits = version_info_bits(spec.version);
        for i in 0..18 {
            let dark = ((vbits >> i) & 1) != 0;
            let r_tr = i / 3;
            let c_tr = n - 11 + (i % 3);
            set_fn(matrix, is_function, r_tr, c_tr, dark);
            set_fn(matrix, is_function, c_tr, r_tr, dark);
        }
    }
}

fn set_fn(matrix: &mut [Vec<bool>], is_function: &mut [Vec<bool>], r: usize, c: usize, dark: bool) {
    matrix[r][c] = dark;
    is_function[r][c] = true;
}

fn place_finder(matrix: &mut [Vec<bool>], is_function: &mut [Vec<bool>], top: usize, left: usize) {
    let n = matrix.len() as isize;
    for dr in -1isize..=7 {
        for dc in -1isize..=7 {
            let r = top as isize + dr;
            let c = left as isize + dc;
            if r < 0 || r >= n || c < 0 || c >= n {
                continue;
            }
            let dark = if (0..=6).contains(&dr) && (0..=6).contains(&dc) {
                let dist = (dr - 3).abs().max((dc - 3).abs());
                dist != 2
            } else {
                false
            };
            set_fn(matrix, is_function, r as usize, c as usize, dark);
        }
    }
}

fn place_alignment(
    matrix: &mut [Vec<bool>],
    is_function: &mut [Vec<bool>],
    center_r: usize,
    center_c: usize,
) {
    for dr in -2isize..=2 {
        for dc in -2isize..=2 {
            let r = (center_r as isize + dr) as usize;
            let c = (center_c as isize + dc) as usize;
            let dist = dr.abs().max(dc.abs());
            let dark = dist != 1;
            set_fn(matrix, is_function, r, c, dark);
        }
    }
}

fn version_info_bits(version: usize) -> u32 {
    let mut rem = (version as u32) << 12;
    for bit in (12..18).rev() {
        if (rem & (1 << bit)) != 0 {
            rem ^= 0x1F25 << (bit - 12);
        }
    }
    ((version as u32) << 12) | rem
}

fn format_info_bits_l(mask: u8) -> u16 {
    // ECC Level L = 01
    let data: u16 = (0b01 << 3) | u16::from(mask & 0x7);
    let mut rem = data << 10;
    for bit in (10..15).rev() {
        if (rem & (1 << bit)) != 0 {
            rem ^= 0x537 << (bit - 10);
        }
    }
    ((data << 10) | rem) ^ 0x5412
}

fn write_format_info(matrix: &mut [Vec<bool>], mask: u8) {
    let n = matrix.len();
    let bits = format_info_bits_l(mask);
    let bit = |idx: usize| -> bool { ((bits >> idx) & 1) != 0 };

    // Copy 1: around top-left finder (bits 14..=0).
    let copy1_coords = [
        (8, 0),
        (8, 1),
        (8, 2),
        (8, 3),
        (8, 4),
        (8, 5),
        (8, 7),
        (8, 8),
        (7, 8),
        (5, 8),
        (4, 8),
        (3, 8),
        (2, 8),
        (1, 8),
        (0, 8),
    ];
    for (offset, &(r, c)) in copy1_coords.iter().enumerate() {
        matrix[r][c] = bit(14 - offset);
    }

    // Copy 2: bottom-left (bits 14..=8) and top-right (bits 7..=0).
    for offset in 0..7 {
        matrix[n - 1 - offset][8] = bit(14 - offset);
    }
    for offset in 0..8 {
        matrix[8][n - 8 + offset] = bit(7 - offset);
    }
}

fn place_data_bits(matrix: &mut [Vec<bool>], is_function: &[Vec<bool>], codewords: &[u8]) {
    let n = matrix.len();
    let total_bits = codewords.len() * 8;
    let mut bit_idx = 0usize;
    let mut upward = true;
    let mut col = (n - 1) as isize;

    while col > 0 {
        if col == 6 {
            col -= 1;
        }
        for step in 0..n {
            let row = if upward { n - 1 - step } else { step };
            for dx in 0..2 {
                let c = (col - dx) as usize;
                if !is_function[row][c] {
                    let dark = if bit_idx < total_bits {
                        let byte = codewords[bit_idx / 8];
                        let shift = 7 - (bit_idx % 8);
                        ((byte >> shift) & 1) != 0
                    } else {
                        false
                    };
                    matrix[row][c] = dark;
                    bit_idx += 1;
                }
            }
        }
        upward = !upward;
        col -= 2;
    }
}

fn apply_mask(matrix: &mut [Vec<bool>], is_function: &[Vec<bool>], mask: u8) {
    let n = matrix.len();
    for r in 0..n {
        for c in 0..n {
            if is_function[r][c] {
                continue;
            }
            let invert = match mask {
                0 => (r + c).is_multiple_of(2),
                1 => r.is_multiple_of(2),
                2 => c.is_multiple_of(3),
                3 => (r + c).is_multiple_of(3),
                4 => ((r / 2) + (c / 3)).is_multiple_of(2),
                5 => ((r * c) % 2) + ((r * c) % 3) == 0,
                6 => (((r * c) % 2) + ((r * c) % 3)).is_multiple_of(2),
                7 => (((r + c) % 2) + ((r * c) % 3)).is_multiple_of(2),
                _ => false,
            };
            if invert {
                matrix[r][c] = !matrix[r][c];
            }
        }
    }
}

fn evaluate_penalty(matrix: &[Vec<bool>]) -> u32 {
    let n = matrix.len();
    let mut penalty = 0u32;

    // Rule 1: Runs of >= 5 same-color modules in rows and columns.
    for row in matrix {
        penalty += run_penalty(row.iter().copied());
    }
    for c in 0..n {
        penalty += run_penalty(matrix.iter().map(|row| row[c]));
    }

    // Rule 2: 2x2 blocks of same-color modules.
    for r in 0..(n - 1) {
        for c in 0..(n - 1) {
            let color = matrix[r][c];
            if matrix[r][c + 1] == color
                && matrix[r + 1][c] == color
                && matrix[r + 1][c + 1] == color
            {
                penalty += 3;
            }
        }
    }

    // Rule 3: Finder-like 1:1:3:1:1 patterns flanked by 4 light modules.
    const P1: [bool; 11] = [
        true, false, true, true, true, false, true, false, false, false, false,
    ];
    const P2: [bool; 11] = [
        false, false, false, false, true, false, true, true, true, false, true,
    ];
    if n >= 11 {
        for row in matrix {
            for slice in row.windows(11) {
                if slice == P1 || slice == P2 {
                    penalty += 40;
                }
            }
        }
        for c in 0..n {
            for window in matrix.windows(11) {
                let mut m1 = true;
                let mut m2 = true;
                for (k, row) in window.iter().enumerate() {
                    let v = row[c];
                    m1 &= v == P1[k];
                    m2 &= v == P2[k];
                }
                if m1 || m2 {
                    penalty += 40;
                }
            }
        }
    }

    // Rule 4: Balance of dark vs light modules.
    let dark_count = matrix
        .iter()
        .flat_map(|row| row.iter())
        .filter(|&&b| b)
        .count();
    let total = n * n;
    let pct = (dark_count * 100) / total;
    let deviation = pct.abs_diff(50) / 5;
    penalty += (deviation as u32) * 10;

    penalty
}

fn run_penalty(iter: impl Iterator<Item = bool>) -> u32 {
    let mut penalty = 0u32;
    let mut prev: Option<bool> = None;
    let mut run = 0u32;
    for cur in iter {
        if prev == Some(cur) {
            run += 1;
        } else {
            if run >= 5 {
                penalty += 3 + (run - 5);
            }
            prev = Some(cur);
            run = 1;
        }
    }
    if run >= 5 {
        penalty += 3 + (run - 5);
    }
    penalty
}

// ---------------------------------------------------------------------------
// In-Memory Single-Use Pairing Ticket Store
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct StoredTicket {
    token: String,
    expires_at: DateTime<Utc>,
    redeemed: bool,
}

/// Thread-safe, in-memory single-use pairing ticket store with TTL clamping and DoS cap.
pub struct PairingTicketStore {
    tickets: Mutex<Vec<StoredTicket>>,
    max_active: usize,
}

impl Default for PairingTicketStore {
    fn default() -> Self {
        Self::new()
    }
}

impl PairingTicketStore {
    pub fn new() -> Self {
        Self::with_max_active(MAX_ACTIVE_TICKETS)
    }

    pub fn with_max_active(max_active: usize) -> Self {
        Self {
            tickets: Mutex::new(Vec::new()),
            max_active: max_active.max(1),
        }
    }

    /// Creates a new single-use pairing ticket with QR matrix and UTF-8 half-block rendering.
    ///
    /// `ttl_secs` defaults to 300s and is clamped to `30..=900` seconds.
    pub fn create_ticket(
        &self,
        host_name: &str,
        endpoint: &str,
        ttl_secs: Option<u64>,
    ) -> CoreResult<PairingTicket> {
        self.create_ticket_at(host_name, endpoint, ttl_secs, Utc::now())
    }

    /// Deterministic-time variant of [`Self::create_ticket`].
    pub fn create_ticket_at(
        &self,
        host_name: &str,
        endpoint: &str,
        ttl_secs: Option<u64>,
        now: DateTime<Utc>,
    ) -> CoreResult<PairingTicket> {
        validate_host_name(host_name)?;
        validate_endpoint(endpoint)?;

        let clamped_ttl = ttl_secs
            .unwrap_or(DEFAULT_TICKET_TTL_SECS)
            .clamp(MIN_TICKET_TTL_SECS, MAX_TICKET_TTL_SECS);
        let expires_at = now + Duration::seconds(clamped_ttl as i64);

        let token = generate_secret_token()?;
        let pairing_uri = build_pairing_uri(host_name, endpoint, &token, expires_at);
        let qr_matrix = encode_qr_matrix(&pairing_uri)?;
        let qr_ascii = render_qr_ascii(&qr_matrix);

        {
            let mut tickets = self.tickets.lock();
            tickets.retain(|t| t.expires_at > now);
            let active_unredeemed = tickets.iter().filter(|t| !t.redeemed).count();
            if active_unredeemed >= self.max_active {
                return Err(CoreError::InvalidInput(format!(
                    "too many active pairing tickets (limit {})",
                    self.max_active
                )));
            }
            tickets.push(StoredTicket {
                token: token.clone(),
                expires_at,
                redeemed: false,
            });
        }

        Ok(PairingTicket {
            ticket_id: Uuid::now_v7(),
            token,
            pairing_uri,
            host_name: host_name.to_string(),
            endpoint: endpoint.to_string(),
            expires_at,
            single_use: true,
            qr_ascii,
            qr_matrix,
        })
    }

    /// Atomically redeems a single-use pairing ticket using constant-time token comparison.
    ///
    /// Returns `(PairedDevice, plaintext_bearer_token, bearer_token_sha256_hex)`.
    /// Any replay attempt with the same token is unconditionally rejected.
    pub fn redeem_ticket(
        &self,
        token: &str,
        device_name: &str,
        platform: &str,
        now: DateTime<Utc>,
    ) -> CoreResult<(PairedDevice, String, String)> {
        validate_token(token)?;
        let clean_name = device_name.trim();
        let clean_platform = platform.trim();
        if clean_name.is_empty()
            || clean_name.len() > 128
            || clean_name.chars().any(char::is_control)
        {
            return Err(CoreError::InvalidInput(
                "invalid device_name for pairing redemption".to_string(),
            ));
        }
        if clean_platform.is_empty()
            || clean_platform.len() > 64
            || clean_platform.chars().any(char::is_control)
        {
            return Err(CoreError::InvalidInput(
                "invalid platform for pairing redemption".to_string(),
            ));
        }

        // Pre-generate the bearer token before taking the lock so redemption is atomic and
        // cannot leave a ticket partially redeemed on CSPRNG error.
        let plaintext_bearer = generate_secret_token()?;
        let bearer_hash = sha256_hex(plaintext_bearer.as_bytes());

        {
            let mut tickets = self.tickets.lock();

            // Constant-time scan over all stored tickets without early short-circuiting.
            let mut matched_idx: Option<usize> = None;
            for (idx, entry) in tickets.iter().enumerate() {
                if ct_eq(entry.token.as_bytes(), token.as_bytes()) {
                    matched_idx = Some(idx);
                }
            }

            let Some(idx) = matched_idx else {
                tickets.retain(|t| t.expires_at > now);
                return Err(CoreError::InvalidInput(
                    "invalid or unknown pairing token".to_string(),
                ));
            };

            let result = if tickets[idx].redeemed {
                Err(CoreError::InvalidInput(
                    "pairing ticket has already been redeemed".to_string(),
                ))
            } else if now >= tickets[idx].expires_at {
                Err(CoreError::InvalidInput(
                    "pairing ticket has expired".to_string(),
                ))
            } else {
                // Mark redeemed IMMEDIATELY so concurrent or subsequent replays always fail.
                tickets[idx].redeemed = true;
                Ok(())
            };

            tickets.retain(|t| t.expires_at > now);
            result?;
        }

        let device = PairedDevice {
            device_id: Uuid::now_v7(),
            device_name: clean_name.to_string(),
            platform: clean_platform.to_string(),
            paired_at: now,
            last_seen_at: now,
            revoked: false,
        };

        Ok((device, plaintext_bearer, bearer_hash))
    }

    pub fn active_ticket_count(&self, now: DateTime<Utc>) -> usize {
        let mut tickets = self.tickets.lock();
        tickets.retain(|t| t.expires_at > now);
        tickets.iter().filter(|t| !t.redeemed).count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_nist_fips_180_4_vectors() {
        // NIST empty string
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        // NIST "abc"
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        // NIST 448-bit (56-byte) two-block boundary vector
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        // NIST 896-bit vector
        assert_eq!(
            sha256_hex(
                b"abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmnoijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu"
            ),
            "cf5b16a778af8380036ce59e7b0492370b249b11e8f07a51afac45037afee9d1"
        );
    }

    #[test]
    fn constant_time_eq_and_secret_token_generation() {
        assert!(ct_eq(b"secret-123", b"secret-123"));
        assert!(!ct_eq(b"secret-123", b"secret-124"));
        assert!(!ct_eq(b"short", b"longer"));

        let t1 = generate_secret_token().unwrap();
        let t2 = generate_secret_token().unwrap();
        assert_eq!(t1.len(), 43);
        assert_eq!(t2.len(), 43);
        assert_ne!(t1, t2);
        assert!(
            t1.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        );
    }

    #[test]
    fn pairing_uri_roundtrip_and_injection_rejection() {
        let exp = DateTime::from_timestamp(1_900_000_000, 0).unwrap();
        let uri = build_pairing_uri(
            "Jason Mac Studio",
            "http://100.64.0.10:7500",
            "abcDEF0123_-xyz",
            exp,
        );
        assert!(uri.starts_with("xqcode://pair?"));
        let parsed = parse_pairing_uri(&uri).unwrap();
        assert_eq!(parsed.host_name, "Jason Mac Studio");
        assert_eq!(parsed.endpoint, "http://100.64.0.10:7500");
        assert_eq!(parsed.token, "abcDEF0123_-xyz");
        assert_eq!(parsed.expires_at, exp);

        // Wrong scheme
        assert!(parse_pairing_uri("https://pair?host=a&endpoint=b&token=c&exp=1").is_err());
        // Control chars / newlines
        assert!(
            parse_pairing_uri("xqcode://pair?host=a\nb&endpoint=http://x&token=tok&exp=1").is_err()
        );
        assert!(
            parse_pairing_uri("xqcode://pair?host=a%0Ab&endpoint=http://x&token=tok&exp=1")
                .is_err()
        );
        // Shell metacharacters (raw and percent-encoded)
        assert!(
            parse_pairing_uri("xqcode://pair?host=a;rm&endpoint=http://x&token=tok&exp=1").is_err()
        );
        assert!(
            parse_pairing_uri("xqcode://pair?host=a%3Brm&endpoint=http://x&token=tok&exp=1")
                .is_err()
        );
        assert!(
            parse_pairing_uri("xqcode://pair?host=ok&endpoint=http://x$(id)&token=tok&exp=1")
                .is_err()
        );
        // Empty fields
        assert!(
            parse_pairing_uri("xqcode://pair?host=&endpoint=http://x&token=tok&exp=1").is_err()
        );
        assert!(parse_pairing_uri("xqcode://pair?host=ok&endpoint=&token=tok&exp=1").is_err());
        assert!(parse_pairing_uri("xqcode://pair?host=ok&endpoint=http://x&token=&exp=1").is_err());
    }

    #[test]
    fn ticket_store_single_use_ttl_clamp_expiration_and_dos_cap() {
        let store = PairingTicketStore::with_max_active(3);
        let t0 = DateTime::from_timestamp(1_800_000_000, 0).unwrap();

        // TTL clamped below 30s -> 30s
        let short = store
            .create_ticket_at("studio", "http://127.0.0.1:7500", Some(5), t0)
            .unwrap();
        assert_eq!(short.expires_at, t0 + Duration::seconds(30));
        assert!(short.single_use);
        assert_eq!(
            parse_pairing_uri(&short.pairing_uri).unwrap().token,
            short.token
        );

        // TTL clamped above 900s -> 900s
        let long = store
            .create_ticket_at("studio", "http://127.0.0.1:7500", Some(99_999), t0)
            .unwrap();
        assert_eq!(long.expires_at, t0 + Duration::seconds(900));

        // Default TTL -> 300s
        let default_ticket = store
            .create_ticket_at("studio", "http://127.0.0.1:7500", None, t0)
            .unwrap();
        assert_eq!(default_ticket.expires_at, t0 + Duration::seconds(300));

        // 4th active ticket rejected by DoS cap (3)
        assert!(
            store
                .create_ticket_at("studio", "http://127.0.0.1:7500", None, t0)
                .is_err()
        );

        // Redeem once -> succeeds
        let (dev, bearer, hash) = store
            .redeem_ticket(
                &default_ticket.token,
                "Jason iPhone",
                "ios",
                t0 + Duration::seconds(10),
            )
            .unwrap();
        assert_eq!(dev.device_name, "Jason iPhone");
        assert_eq!(dev.platform, "ios");
        assert!(!dev.revoked);
        assert_eq!(bearer.len(), 43);
        assert_eq!(hash, sha256_hex(bearer.as_bytes()));

        // Replay of the exact same token MUST FAIL
        let replay = store.redeem_ticket(
            &default_ticket.token,
            "Evil Device",
            "android",
            t0 + Duration::seconds(11),
        );
        assert!(replay.is_err());

        // Expired ticket MUST FAIL
        let expired = store.redeem_ticket(
            &short.token,
            "Late Phone",
            "ios",
            t0 + Duration::seconds(31),
        );
        assert!(expired.is_err());

        // Wrong token MUST FAIL
        assert!(
            store
                .redeem_ticket(
                    "wrong_token_value",
                    "Phone",
                    "ios",
                    t0 + Duration::seconds(5)
                )
                .is_err()
        );
    }

    fn assert_finder_7x7(matrix: &[Vec<bool>], top: usize, left: usize) {
        for r in 0..7 {
            for c in 0..7 {
                let dist = (r as isize - 3).abs().max((c as isize - 3).abs());
                let expected = dist != 2;
                assert_eq!(
                    matrix[top + r][left + c],
                    expected,
                    "finder mismatch at ({}, {}) offset ({}, {})",
                    top + r,
                    left + c,
                    r,
                    c
                );
            }
        }
    }

    #[test]
    fn qr_encoder_verifies_iso_18004_structure_rs_syndrome_and_ascii_output() {
        // Known ISO-18004 format/version info constants
        assert_eq!(format_info_bits_l(0), 0x77C4);
        assert_eq!(version_info_bits(7), 0x07C94);

        // Verify RS codeword syndrome == 0 across all 10 versions
        for spec in QR_VERSIONS_L {
            let payload = vec![b'A'; spec.max_bytes];
            let codewords = encode_byte_mode_codewords(&payload, spec);
            assert_eq!(codewords.len(), spec.total_data_codewords);
            let generator = rs_generator_poly(spec.ecc_per_block);

            let mut offset = 0;
            for (count, data_len) in [
                (spec.g1_blocks, spec.g1_data),
                (spec.g2_blocks, spec.g2_data),
            ] {
                for _ in 0..count {
                    let data_blk = &codewords[offset..offset + data_len];
                    offset += data_len;
                    let ecc_blk = rs_compute_ecc(data_blk, &generator);
                    // Evaluate combined codeword polynomial at roots alpha^0 .. alpha^(ecc-1).
                    // Every syndrome MUST be 0 in GF(256).
                    let mut root = 1u8;
                    for _ in 0..spec.ecc_per_block {
                        let mut eval = 0u8;
                        for &b in data_blk.iter().chain(ecc_blk.iter()) {
                            eval = gf_mul(eval, root) ^ b;
                        }
                        assert_eq!(eval, 0, "non-zero RS syndrome in version {}", spec.version);
                        root = gf_mul(root, 2);
                    }
                }
            }
        }

        // Test V1 (short), V8 (~180-byte realistic xqcode://pair URI), and V10 (271-byte max)
        let uri_200 = format!(
            "xqcode://pair?host=Jason-Mac-Studio-Workstation&endpoint=https%3A%2F%2Fstudio-box.tail12345.ts.net%3A7500%2Frpc&token={}&exp=1900000000",
            "A".repeat(43)
        );
        assert!(uri_200.len() >= 150 && uri_200.len() <= 230);

        let max_271 = "x".repeat(271);
        for (sample, expected_version) in [
            ("xqcode://pair", 1usize),
            (uri_200.as_str(), 8usize),
            (max_271.as_str(), 10usize),
        ] {
            let m = encode_qr_matrix(sample).unwrap();
            let expected_dim = 21 + 4 * (expected_version - 1);
            assert_eq!(m.len(), expected_dim);
            assert!(m.iter().all(|row| row.len() == expected_dim));

            // Verify all 3 corner 7x7 finder patterns
            assert_finder_7x7(&m, 0, 0);
            assert_finder_7x7(&m, 0, expected_dim - 7);
            assert_finder_7x7(&m, expected_dim - 7, 0);

            // Verify timing patterns on row 6 and col 6
            for i in 8..(expected_dim - 8) {
                assert_eq!(m[6][i], i % 2 == 0);
                assert_eq!(m[i][6], i % 2 == 0);
            }

            // Verify dark module at (4*v + 9, 8)
            assert!(m[4 * expected_version + 9][8]);

            // Verify ASCII half-block rendering with 2-module quiet zone
            let ascii = render_qr_ascii(&m);
            let lines: Vec<&str> = ascii.lines().collect();
            assert_eq!(lines.len(), (expected_dim + 4).div_ceil(2));
            for line in &lines {
                assert_eq!(line.chars().count(), expected_dim + 4);
            }
            assert!(ascii.contains('█'));
            assert!(ascii.contains('▀'));
            assert!(ascii.contains('▄'));
            assert!(ascii.contains(' '));
        }

        // Reject payload > 271 bytes cleanly
        assert!(encode_qr_matrix(&"x".repeat(272)).is_err());
    }
}
