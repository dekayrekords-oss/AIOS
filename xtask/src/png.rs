//! A minimal PNG writer (8-bit RGB, stored deflate blocks) and a PPM reader.
//!
//! The desktop push needs pictures of frames: a host preview of the look, and
//! the QEMU screendump a smoke run leaves behind. QEMU writes PPM; a PNG is
//! what a person can open. No PNG encoder is in this crate's dependency tree,
//! and adding one for two functions would be a larger change than writing
//! them — so this module writes the format directly.
//!
//! The stream is **stored**, not compressed: every deflate block carries its
//! bytes verbatim. That is a valid zlib stream, it needs no compressor, and a
//! 1024x768 frame is 2.4 MB — large for a file, irrelevant for an artifact
//! nobody commits. A caller that wants a small file can pipe the result
//! through any PNG optimiser.
//!
//! Only what is needed is implemented: 8-bit truecolour, no interlacing, one
//! IDAT. [`decode_ppm`] reads the one flavour QEMU's `screendump` emits (`P6`,
//! maxval 255).

/// CRC-32 as PNG chunks use it (IEEE 802.3 polynomial, reflected).
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

/// Adler-32, the checksum a zlib stream ends with.
pub fn adler32(data: &[u8]) -> u32 {
    let mut a = 1u32;
    let mut b = 0u32;
    for &byte in data {
        a = (a + byte as u32) % 65521;
        b = (b + a) % 65521;
    }
    (b << 16) | a
}

/// Append one PNG chunk: length, type, data, checksum over type and data.
fn push_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut checked = Vec::with_capacity(4 + data.len());
    checked.extend_from_slice(kind);
    checked.extend_from_slice(data);
    out.extend_from_slice(&crc32(&checked).to_be_bytes());
}

/// Encode `rgb` (`width * height * 3` bytes, row-major, top row first) as an
/// 8-bit truecolour PNG.
pub fn encode_rgb(width: u32, height: u32, rgb: &[u8]) -> Result<Vec<u8>, String> {
    if width == 0 || height == 0 {
        return Err("a PNG cannot have a zero dimension".to_string());
    }
    let row = width as usize * 3;
    let need = row
        .checked_mul(height as usize)
        .ok_or_else(|| "image too large".to_string())?;
    if rgb.len() != need {
        return Err(format!(
            "expected {need} bytes of pixels, got {}",
            rgb.len()
        ));
    }

    // Scanlines, each prefixed with filter type 0 (none).
    let mut raw = Vec::with_capacity(need + height as usize);
    for y in 0..height as usize {
        raw.push(0);
        raw.extend_from_slice(&rgb[y * row..(y + 1) * row]);
    }

    // zlib container around stored deflate blocks: 0x78 0x01, the blocks, then
    // the Adler-32 of the uncompressed data, big-endian.
    let mut z = Vec::with_capacity(raw.len() + raw.len() / 65535 * 5 + 16);
    z.extend_from_slice(&[0x78, 0x01]);
    let mut blocks = raw.chunks(65535).peekable();
    while let Some(block) = blocks.next() {
        let final_block = blocks.peek().is_none();
        z.push(u8::from(final_block));
        let len = block.len() as u16;
        z.extend_from_slice(&len.to_le_bytes());
        z.extend_from_slice(&(!len).to_le_bytes());
        z.extend_from_slice(block);
    }
    z.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut out = Vec::with_capacity(z.len() + 64);
    out.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    push_chunk(&mut out, b"IHDR", &ihdr);
    push_chunk(&mut out, b"IDAT", &z);
    push_chunk(&mut out, b"IEND", &[]);
    Ok(out)
}

/// The next whitespace-delimited token at `*i`, skipping `#` comments.
fn next_token<'a>(bytes: &'a [u8], i: &mut usize) -> Option<&'a [u8]> {
    loop {
        let byte = *bytes.get(*i)?;
        if byte == b'#' {
            while *i < bytes.len() && bytes[*i] != b'\n' {
                *i += 1;
            }
        } else if byte.is_ascii_whitespace() {
            *i += 1;
        } else {
            break;
        }
    }
    let start = *i;
    while *i < bytes.len() && !bytes[*i].is_ascii_whitespace() && bytes[*i] != b'#' {
        *i += 1;
    }
    Some(&bytes[start..*i])
}

fn token_u32(token: Option<&[u8]>, what: &str) -> Result<u32, String> {
    let token = token.ok_or_else(|| format!("PPM header has no {what}"))?;
    core::str::from_utf8(token)
        .ok()
        .and_then(|t| t.parse::<u32>().ok())
        .ok_or_else(|| format!("PPM {what} is not a number"))
}

/// Decode a binary PPM (`P6`, maxval 255) into `(width, height, rgb)`.
///
/// This is what QEMU's `screendump` writes. Comments and any run of
/// whitespace between header fields are accepted; a maxval other than 255 is
/// refused rather than silently rescaled, because a rescale nobody asked for
/// is how a screenshot stops being evidence.
pub fn decode_ppm(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    if bytes.len() < 2 || &bytes[..2] != b"P6" {
        return Err("not a binary PPM (expected a P6 header)".to_string());
    }
    let mut i = 2usize;
    let width = token_u32(next_token(bytes, &mut i), "width")?;
    let height = token_u32(next_token(bytes, &mut i), "height")?;
    let maxval = token_u32(next_token(bytes, &mut i), "maxval")?;
    if maxval != 255 {
        return Err(format!("unsupported PPM maxval {maxval} (only 255)"));
    }
    if !bytes.get(i).is_some_and(|b| b.is_ascii_whitespace()) {
        return Err("PPM header is not followed by a single whitespace byte".to_string());
    }
    i += 1;
    let need = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(3))
        .ok_or_else(|| "PPM dimensions overflow".to_string())?;
    if bytes.len() - i < need {
        return Err(format!(
            "PPM pixel data is {} bytes, expected {need}",
            bytes.len() - i
        ));
    }
    Ok((width, height, bytes[i..i + need].to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksums_match_their_published_vectors() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
        assert_eq!(adler32(b"abc"), 0x024D_0127);
        assert_eq!(adler32(b""), 1);
    }

    #[test]
    fn encode_writes_a_well_formed_file() {
        let rgb = [255u8, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255];
        let png = encode_rgb(2, 2, &rgb).expect("encode");
        assert_eq!(&png[..8], &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
        // IHDR: length 13, type, width, height, depth 8, colour type 2.
        assert_eq!(&png[8..12], &13u32.to_be_bytes());
        assert_eq!(&png[12..16], b"IHDR");
        assert_eq!(&png[16..20], &2u32.to_be_bytes());
        assert_eq!(&png[20..24], &2u32.to_be_bytes());
        assert_eq!(&png[24..29], &[8, 2, 0, 0, 0]);
        // The IHDR checksum covers type and data.
        assert_eq!(
            u32::from_be_bytes(png[29..33].try_into().unwrap()),
            crc32(&png[12..29])
        );
        // The file ends with an empty IEND chunk.
        let tail = &png[png.len() - 12..];
        assert_eq!(&tail[..4], &0u32.to_be_bytes());
        assert_eq!(&tail[4..8], b"IEND");
        assert_eq!(
            u32::from_be_bytes(tail[8..12].try_into().unwrap()),
            crc32(b"IEND")
        );
    }

    #[test]
    fn encode_rejects_a_pixel_buffer_of_the_wrong_size() {
        assert!(encode_rgb(2, 2, &[0; 11]).is_err());
        assert!(encode_rgb(0, 2, &[]).is_err());
    }

    #[test]
    fn the_zlib_stream_is_stored_blocks_with_a_matching_adler() {
        let rgb: Vec<u8> = (0..(4 * 3 * 3)).map(|i| i as u8).collect();
        let png = encode_rgb(4, 3, &rgb).expect("encode");
        let idat = png
            .windows(4)
            .position(|w| w == b"IDAT")
            .expect("IDAT chunk");
        let data_start = idat + 4;
        assert_eq!(&png[data_start..data_start + 2], &[0x78, 0x01]);
        // One stored block: final flag, LEN, NLEN, then the raw scanlines.
        let len = u16::from_le_bytes(png[data_start + 3..data_start + 5].try_into().unwrap());
        let nlen = u16::from_le_bytes(png[data_start + 5..data_start + 7].try_into().unwrap());
        assert_eq!(len, 3 * (1 + 4 * 3) as u16);
        assert_eq!(nlen, !len);
        let raw = &png[data_start + 7..data_start + 7 + len as usize];
        assert_eq!(raw[0], 0, "filter type none");
        assert_eq!(&raw[1..4], &rgb[..3]);
        let tail = &png[data_start + 7 + len as usize..data_start + 7 + len as usize + 4];
        assert_eq!(
            u32::from_be_bytes(tail.try_into().unwrap()),
            adler32(&{
                let mut r = Vec::new();
                for y in 0..3 {
                    r.push(0u8);
                    r.extend_from_slice(&rgb[y * 12..(y + 1) * 12]);
                }
                r
            })
        );
    }

    #[test]
    fn decode_ppm_reads_what_qemu_writes() {
        let mut ppm = b"P6\n2 1\n255\n".to_vec();
        ppm.extend_from_slice(&[1, 2, 3, 4, 5, 6]);
        let (w, h, rgb) = decode_ppm(&ppm).expect("decode");
        assert_eq!((w, h), (2, 1));
        assert_eq!(rgb, vec![1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn decode_ppm_accepts_comments_and_refuses_bad_input() {
        let mut ppm = b"P6 # a comment\n2 1\n255\n".to_vec();
        ppm.extend_from_slice(&[0; 6]);
        assert!(decode_ppm(&ppm).is_ok());

        assert!(decode_ppm(b"P3 2 1 255 ").is_err(), "not binary");
        assert!(decode_ppm(b"P6 2 1 65535\n").is_err(), "maxval");
        assert!(decode_ppm(b"P6 2 1 255\nabc").is_err(), "short data");
        assert!(decode_ppm(b"P6 2 1 255").is_err(), "no whitespace");
    }
}
