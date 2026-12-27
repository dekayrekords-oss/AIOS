//! Simulated pixel source. The foreground is a photographed view, independent
//! of its predicted class. No label is provided with the sensor exposure.
use super::vision_wire::{rgb, Rgb, H, W};
// The atlas contains RGB565 planes, no class IDs. Route the same virtual
// carriage past different objects and different viewpoints. Its measured
// position affects exposure, not the choice of a controller action.
pub const SIDE: usize = 40;
pub static PHOTOS: &[u8; 16 * 12 * BYTES] = include_bytes!("vision_views.bin");
pub fn route(seq: u64, lab: bool) -> Option<usize> {
    let t = seq - 1;
    let lap = t / 96;
    let frame = t % 96;
    if !(18..78).contains(&frame) {
        return None;
    }
    const ORDER: [usize; 16] = [9, 1, 3, 0, 12, 6, 8, 11, 10, 2, 13, 7, 5, 15, 4, 14];
    let object = if lab {
        match lap {
            0 | 2 => 9,
            1 | 3 | 4 | 5 => return None,
            _ => ORDER[((lap - 6) % 16) as usize],
        }
    } else {
        ORDER[(lap % 16) as usize]
    };
    // Change viewpoint every five exposures. Both passes of the first
    // specimen have the same view order but different slide trajectories.
    Some(object * 12 + ((frame - 18) / 5) as usize)
}
pub fn silent(seq: u64, lab: bool) -> bool {
    lab && (321..336).contains(&seq)
}
pub fn snapshot(dst: &mut Rgb, seq: u64, um: u64, lab: bool) {
    if lab && (401..413).contains(&seq) {
        dst.fill(0);
        return;
    }
    let phase = ((seq - 1) % 96) as i32;
    let mut center = match phase {
        0..=29 => 17,
        30..=39 => 17 + (phase - 29) * 3,
        40..=55 => 48,
        56..=65 => 49 + (phase - 55) * 3,
        _ => 79,
    };
    // Camera parallax is bounded so that objects remain fully visible.
    let mm = (um / 1000).min(500) as i32;
    let size = 26 + ((mm / 48 + phase / 8) % 4) as usize;
    center += (mm / 150 - 1).clamp(-1, 1);
    let top = 32 - size as i32 / 2 + ((seq / 6) % 5) as i32 - 2;
    let left = center - size as i32 / 2;
    let photo = route(seq, lab).and_then(|k| PHOTOS[k * BYTES..(k + 1) * BYTES].try_into().ok());
    let gain = 224 + ((seq / 5 * 7) % 52) as u32;
    expose(
        dst,
        photo,
        left,
        top,
        size,
        gain,
        (seq % 200) as usize + mm as usize,
    );
    // CI lab stimulus, excluded from the ordinary build. Only image
    // memory changes here. Workers still receive the usual pixel stream.
    if lab {
        match seq {
            696..=698 => {
                for y in 20..26 {
                    dst[y * W + 64] = 0;
                }
            }
            744..=746 => {
                for y in 30..35 {
                    dst[y * W + 31] = rgb(1, 9, 7);
                }
            }
            1464..=1466 | 1512..=1514 => {
                let x = if seq < 1500 { 64 } else { 31 };
                let pixel = &mut dst[28 * W + x];
                *pixel ^= 1 << 5;
            }
            _ => {}
        }
    }
}
pub const BYTES: usize = SIDE * SIDE * 2;
pub const TARGET: u16 = rgb(18, 48, 27);
pub fn expose(
    dst: &mut Rgb,
    view: Option<&[u8; BYTES]>,
    left: i32,
    top: i32,
    size: usize,
    gain: u32,
    phase: usize,
) {
    // Calibrated dark conveyor, registration targets and moving seam markings.
    for (i, p) in dst.iter_mut().enumerate() {
        let x = i % W;
        let y = i / W;
        let k = ((x + phase) / 4 + y / 4) % 2;
        *p = if (x < 2 || x >= W - 2) && (y < 2 || y >= H - 2) {
            TARGET
        } else if x == 36 || x == 59 {
            rgb(2, 12, 7)
        } else if (x + phase) % 20 < 2 && (y < 8 || y >= H - 8) {
            rgb(3, 11, 7)
        } else if y == 7 || y == H - 8 || x == 2 || x == W - 3 {
            rgb(2, 9, 6)
        } else {
            rgb(1, 4 + k as u16, 4)
        };
    }
    let Some(view) = view else { return };
    if size < 4
        || size > H
        || gain > 400
        || left < -(W as i32)
        || top < -(H as i32)
        || left >= W as i32
        || top >= H as i32
    {
        dst.fill(0);
        return;
    }
    for dy in 0..size {
        let y = top + dy as i32;
        if !(0..H as i32).contains(&y) {
            continue;
        }
        let sy = (2 * dy + 1) * SIDE / (2 * size);
        for dx in 0..size {
            let x = left + dx as i32;
            if !(0..W as i32).contains(&x) {
                continue;
            }
            let sx = (2 * dx + 1) * SIDE / (2 * size);
            let j = 2 * (sy * SIDE + sx);
            let p = u16::from_le_bytes([view[j], view[j + 1]]);
            let (r, g, b) = (p >> 11, (p >> 5) & 63, p & 31);
            if r.max(g >> 1).max(b) < 6 {
                continue;
            }
            let boost = |v: u16, lim: u32| (((u32::from(v) * gain + 128) >> 8).min(lim)) as u16;
            dst[y as usize * W + x as usize] = rgb(boost(r, 31), boost(g, 63), boost(b, 31))
        }
    }
}
