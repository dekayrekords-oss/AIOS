//! Canonical ROS 2 sensor_msgs/msg/JointState slide observation.
//! CDR1 alignment is relative to the payload after the four-byte header.

pub const BYTES: usize = 80;

const POS_MIN: u64 = 20_000;
const POS_MAX: u64 = 480_000;
const VEL_MIN: i64 = -160;
const VEL_MAX: i64 = 160;

// Exact nearest-even encoding of (num / den) as a finite binary64 bit pattern.
fn ratio_bits(num: u64, den: u64, negative: bool) -> u64 {
    if num == 0 {
        return 0;
    }
    // Both grids lie strictly between zero and one. Shift the leading bit
    // into place before the single rounded division (at most 62 bits).
    let mut k = den.ilog2() - num.ilog2();
    if num << k < den {
        k += 1;
    }
    let scaled = (num as u128) << (52 + k);
    let d = den as u128;
    let q = (scaled / d) as u64;
    let r = (scaled % d) as u64;
    let q = q + u64::from(2 * r > den || (2 * r == den && q & 1 != 0));
    ((negative as u64) << 63) | (((1022 - k as u64) << 52) + q)
}

// Reconstruct the nearest grid point with a bounded integer multiply.
// Re-encoding below rejects even a 1-ULP deviation and negative zero.
fn units(bits: u64, den: u64) -> Option<u64> {
    if bits == 0 {
        return Some(0);
    }
    let exp = (bits >> 52) & 2047;
    if !(1013..=1021).contains(&exp) {
        return None;
    }
    let shift = 1075 - exp;
    let m = (1u64 << 52) | (bits & ((1u64 << 52) - 1));
    Some(((m as u128 * den as u128 + (1u128 << (shift - 1))) >> shift) as u64)
}

fn pos_bits(um: u64) -> u64 {
    ratio_bits(um, 1_000_000, false)
}
fn vel_bits(mm_s: i64) -> u64 {
    ratio_bits(mm_s.unsigned_abs(), 1_000, mm_s < 0)
}

pub fn encode(stamp_ns: u64, pos_um: u64, vel_mm_s: i64) -> Option<[u8; BYTES]> {
    let sec = stamp_ns / 1_000_000_000;
    let ns = stamp_ns % 1_000_000_000;
    if stamp_ns == 0
        || sec > i32::MAX as u64
        || pos_um < POS_MIN
        || pos_um > POS_MAX
        || vel_mm_s < VEL_MIN
        || vel_mm_s > VEL_MAX
    {
        return None;
    }
    let mut wire = [0u8; BYTES];
    wire[1] = 1;
    wire[4..8].copy_from_slice(&(sec as i32).to_le_bytes());
    wire[8..12].copy_from_slice(&(ns as u32).to_le_bytes());
    wire[12] = 10;
    wire[16..26].copy_from_slice(b"base_link\0");
    wire[28] = 1;
    wire[32] = 6;
    wire[36..42].copy_from_slice(b"slide\0");
    wire[44] = 1;
    wire[52..60].copy_from_slice(&pos_bits(pos_um).to_le_bytes());
    wire[60] = 1;
    wire[68..76].copy_from_slice(&vel_bits(vel_mm_s).to_le_bytes());
    Some(wire)
}

pub fn decode(wire: &[u8]) -> Option<(u64, u64, i64)> {
    if wire.len() != BYTES
        || wire[0] != 0
        || wire[1] != 1
        || wire[2] != 0
        || wire[3] != 0
        || wire[12..16] != [10, 0, 0, 0]
        || wire[16..26] != *b"base_link\0"
        || wire[28..32] != [1, 0, 0, 0]
        || wire[32..36] != [6, 0, 0, 0]
        || wire[36..42] != *b"slide\0"
        || wire[44..48] != [1, 0, 0, 0]
        || wire[26..28] != [0, 0]
        || wire[42..44] != [0, 0]
        || wire[48..52] != [0, 0, 0, 0]
        || wire[60..68] != [1, 0, 0, 0, 0, 0, 0, 0]
        || wire[76..80] != [0, 0, 0, 0]
    {
        return None;
    }
    let sec = i32::from_le_bytes(wire[4..8].try_into().ok()?);
    let ns = u32::from_le_bytes(wire[8..12].try_into().ok()?);
    if sec < 0 || (sec == 0 && ns == 0) || ns >= 1_000_000_000 {
        return None;
    }
    let pb = u64::from_le_bytes(wire[52..60].try_into().ok()?);
    let vb = u64::from_le_bytes(wire[68..76].try_into().ok()?);
    let p = units(pb, 1_000_000)?;
    let v = units(vb, 1_000)? as i64 * if vb >> 63 == 1 { -1 } else { 1 };
    if !(POS_MIN..=POS_MAX).contains(&p)
        || !(VEL_MIN..=VEL_MAX).contains(&v)
        || pb != pos_bits(p)
        || vb != vel_bits(v)
    {
        return None;
    }
    Some((sec as u64 * 1_000_000_000 + ns as u64, p, v))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_grid_jazzy_binary64() {
        for p in POS_MIN..=POS_MAX {
            let w = encode(2_000_000_003, p, -160).unwrap();
            assert_eq!(&w[52..60], &(p as f64 / 1e6).to_le_bytes());
            assert_eq!(decode(&w), Some((2_000_000_003, p, -160)));
        }
        for v in VEL_MIN..=VEL_MAX {
            let w = encode(1, 20_000, v).unwrap();
            assert_eq!(&w[68..76], &(v as f64 / 1e3).to_le_bytes());
            assert_eq!(decode(&w), Some((1, 20_000, v)));
        }
    }
    #[test]
    fn corrupt_and_out_of_bounds() {
        assert!(encode(0, POS_MIN, 0).is_none());
        assert!(encode(2_000_000_000, POS_MIN - 1, 0).is_none());
        assert!(encode(2_000_000_000, POS_MIN, VEL_MAX + 1).is_none());
        let w = encode(2_000_000_003, 100_000, 1).unwrap();
        for n in 0..BYTES {
            assert!(decode(&w[..n]).is_none());
        }
        for i in (0..4).chain(12..BYTES) {
            let mut b = w;
            b[i] ^= 1;
            // Altered grid values may be another valid message. Require
            // exactly its canonical encoding. Framing has its own CRC.
            if let Some((s, p, v)) = decode(&b) {
                assert!((52..60).contains(&i) || (68..76).contains(&i));
                assert_eq!(encode(s, p, v).unwrap(), b);
            }
        }
        for bits in [
            0x8000000000000000,
            0x7ff8000000000000,
            0x7ff0000000000000,
            1u64,
            vel_bits(1) + 1,
        ] {
            let mut b = w;
            b[68..76].copy_from_slice(&bits.to_le_bytes());
            assert!(decode(&b).is_none());
        }
        let mut b = w;
        b[8..12].copy_from_slice(&1_000_000_000u32.to_le_bytes());
        assert!(decode(&b).is_none());
    }
}
