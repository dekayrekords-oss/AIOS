#![no_std]
#![no_main]

/// 3x3 box blur of a deterministic 512x512 image.
///
/// The clock is `userlib::rdtsc` around the filter loop only. The image fill
/// and the checksum sit outside that window. Build the SSE2 variant with
/// `targets/x86_64-aios-sse2.json`; the default `x86_64-unknown-none` build
/// is the scalar one and does not contain SSE2 arithmetic.

const WIDTH: usize = 512;
const HEIGHT: usize = 512;
const PIXELS: usize = WIDTH * HEIGHT;
const DEFAULT_ITERS: u64 = 8;

// The loader keeps a page executable when text and a writable segment share
// it, so the planes have to start on their own page or the first stores fault.
#[repr(C, align(4096))]
struct Plane([u8; PIXELS]);

static mut SRC: Plane = Plane([0; PIXELS]);
static mut DST: Plane = Plane([0; PIXELS]);

/// IRET enters `_start` with a 16-byte-aligned stack. System V callees expect
/// `RSP % 16 == 8`. The soft-float build never spills an aligned XMM, so it
/// keeps the plain entry. This target's `movaps` does not.
#[cfg(target_feature = "sse2")]
#[unsafe(naked)]
#[no_mangle]
pub unsafe extern "C" fn prog_main() -> isize {
    core::arch::naked_asm!(
        "push rbp",
        "mov rbp, rsp",
        "and rsp, -16",
        "call {body}",
        "mov rsp, rbp",
        "pop rbp",
        "ret",
        body = sym filter_main,
    );
}

#[cfg_attr(not(target_feature = "sse2"), export_name = "prog_main")]
pub extern "C" fn filter_main(argc: isize, argv: *const *const u8) -> isize {
    #[cfg(target_feature = "sse2")]
    if userlib::cpu_features() & userlib::CPU_FEAT_SSE2 == 0 {
        userlib::out("imgfilter: SSE2 refused: cpu_features lacks SSE2\n");
        return 2;
    }

    let iters = parse_iters(argc, argv);
    let src = plane(core::ptr::addr_of_mut!(SRC));
    let dst = plane(core::ptr::addr_of_mut!(DST));
    fill(src);

    let t0 = userlib::rdtsc();
    let mut n = 0u64;
    while n < iters {
        blur(src, dst);
        n += 1;
    }
    let cycles = userlib::rdtsc().wrapping_sub(t0);
    let sum = checksum(dst);

    let impl_name = if cfg!(target_feature = "sse2") {
        "sse2"
    } else {
        "scalar"
    };
    userlib::out("imgfilter impl=");
    userlib::out(impl_name);
    userlib::out(" iters=");
    userlib::out_dec(iters);
    userlib::out(" cycles=");
    userlib::out_dec(cycles);
    userlib::out(" cycles_per_pixel=");
    out_milli(cycles_per_pixel_milli(cycles, iters));
    userlib::out(" checksum=");
    userlib::out_hex(sum);
    userlib::out("\n");
    0
}

fn plane(p: *mut Plane) -> &'static mut [u8] {
    unsafe { &mut (*p).0 }
}

fn fill(src: &mut [u8]) {
    let mut y = 0usize;
    while y < HEIGHT {
        let mut x = 0usize;
        let row = y * WIDTH;
        while x < WIDTH {
            let v = x
                .wrapping_mul(13)
                .wrapping_add(y.wrapping_mul(7))
                .wrapping_add(x.wrapping_mul(y));
            src[row + x] = (v & 0xff) as u8;
            x += 1;
        }
        y += 1;
    }
}

fn checksum(dst: &[u8]) -> u64 {
    let mut sum = 0u64;
    let mut i = 0usize;
    while i < dst.len() {
        sum = sum.wrapping_add(dst[i] as u64);
        i += 1;
    }
    sum
}

fn cycles_per_pixel_milli(cycles: u64, iters: u64) -> u64 {
    let pixels = (PIXELS as u64).saturating_mul(iters);
    if pixels == 0 {
        return 0;
    }
    cycles.saturating_mul(1000) / pixels
}

fn out_milli(milli: u64) {
    userlib::out_dec(milli / 1000);
    userlib::out(".");
    let frac = milli % 1000;
    let d0 = b'0' + (frac / 100) as u8;
    let d1 = b'0' + ((frac / 10) % 10) as u8;
    let d2 = b'0' + (frac % 10) as u8;
    let bytes = [d0, d1, d2];
    let _ = userlib::write(userlib::STDOUT_FD, &bytes);
}

fn blur(src: &[u8], dst: &mut [u8]) {
    copy_borders(src, dst);
    let mut y = 1usize;
    while y + 1 < HEIGHT {
        blur_row(src, dst, y);
        y += 1;
    }
}

fn copy_borders(src: &[u8], dst: &mut [u8]) {
    let mut x = 0usize;
    let last = (HEIGHT - 1) * WIDTH;
    while x < WIDTH {
        dst[x] = src[x];
        dst[last + x] = src[last + x];
        x += 1;
    }
    let mut y = 1usize;
    while y + 1 < HEIGHT {
        let row = y * WIDTH;
        dst[row] = src[row];
        dst[row + WIDTH - 1] = src[row + WIDTH - 1];
        y += 1;
    }
}

fn blur_row(src: &[u8], dst: &mut [u8], y: usize) {
    let mut x = 1usize;
    #[cfg(target_feature = "sse2")]
    {
        // Eight interior pixels, and the right-hand load of 8 bytes must stay
        // inside the row (x + 7 <= WIDTH - 2).
        while x + 7 <= WIDTH - 2 {
            unsafe { blur8(src, dst, y, x) };
            x += 8;
        }
    }
    while x + 1 < WIDTH {
        dst[y * WIDTH + x] = box_at(src, x, y);
        x += 1;
    }
}

fn box_at(src: &[u8], x: usize, y: usize) -> u8 {
    let mut sum = 0u16;
    let mut dy = 0usize;
    while dy < 3 {
        let row = (y + dy - 1) * WIDTH;
        let mut dx = 0usize;
        while dx < 3 {
            sum += src[row + x + dx - 1] as u16;
            dx += 1;
        }
        dy += 1;
    }
    (sum / 9) as u8
}

/// Eight interior pixels. `/ 9` is `(sum * 7282) >> 16`, exact for every
/// 3x3 sum (0..=2295).
#[cfg(target_feature = "sse2")]
unsafe fn blur8(src: &[u8], dst: &mut [u8], y: usize, x: usize) {
    use core::arch::x86_64::{
        __m128i, _mm_add_epi16, _mm_cvtsi128_si64, _mm_loadl_epi64, _mm_mulhi_epu16,
        _mm_packus_epi16, _mm_set1_epi16, _mm_setzero_si128, _mm_unpacklo_epi8,
    };

    unsafe fn load8(p: *const u8) -> __m128i {
        unsafe { _mm_loadl_epi64(p as *const __m128i) }
    }
    unsafe fn as_u16(v: __m128i) -> __m128i {
        unsafe { _mm_unpacklo_epi8(v, _mm_setzero_si128()) }
    }

    let row0 = src.as_ptr().add((y - 1) * WIDTH + x - 1);
    let row1 = src.as_ptr().add(y * WIDTH + x - 1);
    let row2 = src.as_ptr().add((y + 1) * WIDTH + x - 1);
    let mut acc = as_u16(load8(row0));
    acc = unsafe { _mm_add_epi16(acc, as_u16(load8(row0.add(1)))) };
    acc = unsafe { _mm_add_epi16(acc, as_u16(load8(row0.add(2)))) };
    acc = unsafe { _mm_add_epi16(acc, as_u16(load8(row1))) };
    acc = unsafe { _mm_add_epi16(acc, as_u16(load8(row1.add(1)))) };
    acc = unsafe { _mm_add_epi16(acc, as_u16(load8(row1.add(2)))) };
    acc = unsafe { _mm_add_epi16(acc, as_u16(load8(row2))) };
    acc = unsafe { _mm_add_epi16(acc, as_u16(load8(row2.add(1)))) };
    acc = unsafe { _mm_add_epi16(acc, as_u16(load8(row2.add(2)))) };
    let quot = unsafe { _mm_mulhi_epu16(acc, _mm_set1_epi16(7282)) };
    let packed = unsafe { _mm_packus_epi16(quot, _mm_setzero_si128()) };
    let bits = unsafe { _mm_cvtsi128_si64(packed) } as u64;
    unsafe {
        core::ptr::write_unaligned(dst.as_mut_ptr().add(y * WIDTH + x) as *mut u64, bits);
    }
}

fn parse_iters(argc: isize, argv: *const *const u8) -> u64 {
    if argc < 2 {
        return DEFAULT_ITERS;
    }
    let p = unsafe { *argv.add(1) };
    let mut v = 0u64;
    let mut i = 0usize;
    loop {
        let b = unsafe { *p.add(i) };
        if b == 0 {
            break;
        }
        if !b.is_ascii_digit() {
            return DEFAULT_ITERS;
        }
        v = v.saturating_mul(10).saturating_add((b - b'0') as u64);
        i += 1;
        if v > 10_000 {
            return 10_000;
        }
    }
    if v == 0 {
        DEFAULT_ITERS
    } else {
        v
    }
}

// The SSE2 target's LLVM emits `memcpy` for the border-row copies, and that
// symbol is not a kernel export. The soft-float build lowers the same copies
// to an inlined `rep movs`, so this definition exists only on the SSE2 target.
#[cfg(target_feature = "sse2")]
#[no_mangle]
pub unsafe extern "C" fn memcpy(
    dst: *mut core::ffi::c_void,
    src: *const core::ffi::c_void,
    n: usize,
) -> *mut core::ffi::c_void {
    unsafe {
        core::arch::asm!(
            "rep movsb",
            inout("rdi") dst => _,
            inout("rsi") src => _,
            inout("rcx") n => _,
            options(nostack, preserves_flags),
        );
    }
    dst
}
