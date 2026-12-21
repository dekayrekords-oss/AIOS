// Host-only substitute for the firmware API. The kernel's actual boot,
// framebuffer validation, desktop layout and compositor modules run unchanged.
extern crate alloc;
extern crate self as uefi;
#[path = "../src/desktop_preview.rs"]
mod desktop;
#[path = "../../kernel/src/graphics/framebuffer.rs"]
mod framebuffer;
#[path = "../../kernel/src/graphics/fallback.rs"]
mod fallback;
#[path = "../../kernel/src/graphics/boot.rs"]
mod acquire;

use std::cell::RefCell;
use std::sync::atomic::{AtomicUsize, Ordering};
use desktop::wm;
use proto::console::gop::*;

pub mod proto {
    pub mod console {
        pub mod gop {
            #[derive(Copy, Clone)]
            pub enum PixelFormat {
                Rgb, Bgr, Bitmask, BltOnly,
                // Fixture storage only: pixel_format returns the firmware's unit variant.
                BitmaskWithMasks(PixelBitmask),
            }
            #[derive(Copy, Clone)]
            pub struct PixelBitmask {
                pub red: u32, pub green: u32, pub blue: u32, pub reserved: u32,
            }
            #[derive(Copy, Clone)]
            pub struct ModeInfo(pub usize, pub usize, pub usize, pub PixelFormat);
            impl ModeInfo {
                pub fn resolution(&self) -> (usize, usize) { (self.0, self.1) }
                pub fn stride(&self) -> usize { self.2 }
                pub fn pixel_format(&self) -> PixelFormat {
                    match self.3 {
                        PixelFormat::BitmaskWithMasks(_) => PixelFormat::Bitmask,
                        format => format,
                    }
                }
                pub fn pixel_bitmask(&self) -> Option<PixelBitmask> {
                    match self.3 {
                        PixelFormat::BitmaskWithMasks(mask) => Some(mask),
                        _ => None,
                    }
                }
            }
            #[derive(Clone)]
            pub struct Mode(pub ModeInfo, pub usize, pub usize);
            impl Mode {
                pub fn info(&self) -> &ModeInfo { &self.0 }
                pub fn as_mut_ptr(&mut self) -> *mut u8 { self.1 as *mut u8 }
                pub fn size(&self) -> usize { self.2 }
            }
            pub struct GraphicsOutput {
                pub current: Mode, pub choices: Vec<Mode>, pub refuse: bool,
                /// Scripted `current_mode_info` answers after `set_mode`, popped from the end.
                pub after_set: std::cell::RefCell<Vec<ModeInfo>>,
            }
            impl GraphicsOutput {
                pub fn modes(&self) -> impl Iterator<Item=Mode> + '_ { self.choices.iter().cloned() }
                pub fn current_mode_info(&self) -> ModeInfo {
                    super::super::super::READS.with(|n| n.set(n.get()+1));
                    let after_set = super::super::super::SETS.with(|n| n.get() != 0);
                    if after_set {
                        if let Some(info) = self.after_set.borrow_mut().pop() { return info; }
                    }
                    self.current.0
                }
                pub fn set_mode(&mut self, m:&Mode) -> Result<(),()> {
                    super::super::super::SETS.with(|n| n.set(n.get()+1));
                    self.current=m.clone();
                    if self.refuse { Err(()) } else { Ok(()) }
                }
                pub fn frame_buffer(&mut self) -> Mode {
                    super::super::super::FRAME_READS.with(|n| n.set(n.get()+1));
                    assert!(!matches!(self.current.0.3, PixelFormat::BltOnly));
                    self.current.clone()
                }
            }
        }
    }
}
struct Slot {
    gop: Option<GraphicsOutput>,
    open_refused: bool,
}
thread_local! {
    static SLOTS: RefCell<Vec<Slot>> = RefCell::new(Vec::new());
    static SETS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    static FRAME_READS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    static READS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    static OPENS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    /// 0 = both protocol steps succeed, 1 = no handle, 2 = open refused.
    static PROTOCOL_FAULT: std::cell::Cell<u8> = const {std::cell::Cell::new(0)};
}
pub mod boot {
    pub struct SearchType;
    impl SearchType {
        pub const fn from_proto<T>() -> Self {
            Self
        }
    }
    pub fn get_handle_for_protocol<T>() -> Result<usize, ()> {
        if super::PROTOCOL_FAULT.with(|f| f.get()) == 1 {
            Err(())
        } else {
            Ok(0)
        }
    }
    pub fn locate_handle_buffer(_: SearchType) -> Result<Vec<usize>, ()> {
        super::SLOTS.with(|slots| {
            let n = slots.borrow().len();
            if n == 0 {
                Err(())
            } else {
                Ok((0..n).collect())
            }
        })
    }
    pub fn open_protocol_exclusive<T>(handle: usize) -> Result<super::GraphicsOutput, ()> {
        super::OPENS.with(|n| n.set(n.get() + 1));
        if super::PROTOCOL_FAULT.with(|f| f.get()) == 2 {
            return Err(());
        }
        super::SLOTS.with(|slots| {
            let mut slots = slots.borrow_mut();
            let slot = slots.get_mut(handle).ok_or(())?;
            if slot.open_refused {
                return Err(());
            }
            slot.gop.take().ok_or(())
        })
    }
}
fn mode(w:usize, h:usize, addr:usize) -> Mode {
    Mode(ModeInfo(w,h,w,PixelFormat::Bgr), addr, w*h*4)
}
fn prepare(devices: Vec<(GraphicsOutput, bool)>) {
    PROTOCOL_FAULT.with(|f| f.set(0));
    install(devices);
}
fn install(devices: Vec<(GraphicsOutput, bool)>) {
    SLOTS.with(|slots| {
        *slots.borrow_mut() = devices
            .into_iter()
            .map(|(gop, open_refused)| Slot {
                gop: Some(gop),
                open_refused,
            })
            .collect();
    });
    SETS.with(|s| s.set(0));
    READS.with(|r| r.set(0));
    FRAME_READS.with(|r| r.set(0));
    OPENS.with(|n| n.set(0));
}
fn run_acquired(device:GraphicsOutput, sets:usize) ->
    Result<acquire::AcquiredGop, fallback::AcquireFailure> {
    install(vec![(device, false)]);
    let result=acquire::acquire_gop();
    SETS.with(|s|assert_eq!(s.get(),sets));
    result
}
fn run_device(device:GraphicsOutput, sets:usize) ->
    Result<framebuffer::FramebufferDescriptor, fallback::AcquireFailure> {
    run_acquired(device,sets).map(|g|g.desc)
}
fn run(current:Mode, choices:Vec<Mode>, refuse:bool, sets:usize) ->
    Result<framebuffer::FramebufferDescriptor, fallback::AcquireFailure> {
    run_device(GraphicsOutput{
        current,choices,refuse,after_set:std::cell::RefCell::new(vec![]),
    },sets)
}
#[test]
fn valid_current_mode_avoids_set() {
    let mut current=mode(1024,768,4096);
    current.0.2=1040;
    current.2=1040*768*4;
    let acquired=run_acquired(GraphicsOutput{
        current,choices:vec![mode(1280,800,8192)],refuse:false,
        after_set:std::cell::RefCell::new(vec![]),
    },0).unwrap();
    assert_eq!(acquired.reason,"current mode fits");
    let desc=acquired.desc;
    assert_eq!((desc.phys_addr,desc.stride,desc.size_bytes),(4096,1040,1040*768*4));
    assert_eq!(desc.format.name(),"BGR32");
    assert_eq!(framebuffer::PixelFormat::Rgb.name(),"RGB32");
    assert_eq!(desc.page_count(),780);
}
#[test]
fn largest_fitting_mode_uses_first_tie_and_new_buffer() {
    let mut invalid=mode(1280,800,4096);
    invalid.0.3=PixelFormat::BltOnly;
    let mut first=mode(1280,800,0x5000);
    first.0.3=PixelFormat::Rgb;
    let desc=run(invalid.clone(),vec![invalid,mode(1024,768,0x2000),
        mode(1920,1080,0x3000),first,mode(1280,800,0x6000)],false,1).unwrap();
    assert_eq!((desc.phys_addr,desc.width,desc.height,desc.format),
        (0x5000,1280,800,framebuffer::PixelFormat::Rgb));
}
#[test]
fn failed_set_rechecks_what_firmware_left_current() {
    let desc=run(mode(1,1,4096),vec![mode(1280,800,0x9000)],true,1).unwrap();
    assert_eq!(desc.phys_addr,0x9000);
}
#[test]
fn failed_set_with_unusable_current_is_refused() {
    let mut initial=mode(1280,800,4096);
    initial.0.3=PixelFormat::BltOnly;
    let mut left=mode(1280,800,0x9000);
    left.0.3=PixelFormat::BltOnly;
    let result=run_device(GraphicsOutput{
        current:initial,choices:vec![mode(1280,800,0x9000)],refuse:true,
        after_set:std::cell::RefCell::new(vec![left.0]),
    },1);
    let failure = result.expect_err("a refused set must not publish the leftover mode");
    assert_eq!(failure.error, framebuffer::FramebufferError::UnsupportedFormat);
    assert_eq!(failure.miss, fallback::AcquireMiss::SetModeFailed);
    let reason = fallback::fallback_reason(fallback::state_for_miss(failure.miss))
        .expect("a failed set names a serial owner");
    assert_eq!(reason, fallback::REASON_SET_MODE_FAILED);
    assert!(!reason.contains(fallback::REASON_ABOVE_CAP));
}
#[test]
fn post_set_bad_read_rechecks_current_once() {
    let chosen=mode(1280,800,0x9000);
    let mut bad=chosen.clone();
    bad.0.2-=1;
    let good=chosen.0;
    let desc=run_device(GraphicsOutput{
        current:mode(1,1,4096),choices:vec![chosen],refuse:false,
        // The stack answers the post-set read with bad stride, then the fallback with a keeper.
        after_set:std::cell::RefCell::new(vec![good,bad.0]),
    },1).unwrap();
    assert_eq!((desc.phys_addr,desc.width,desc.height,desc.stride),(0x9000,1280,800,1280));
    READS.with(|r|assert_eq!(r.get(),3,"initial read + post-set read + exactly one recheck"));
}
#[test]
fn invalid_stride_and_tiny_layout_are_rejected() {
    let mut short=mode(1280,800,4096);
    short.0.2=1279;
    let mut overflow=short.clone();
    overflow.0.2=usize::MAX;
    assert!(run(short.clone(),vec![short,overflow,mode(32,32,4096)],false,0).is_err());
}
#[test]
fn invalid_post_set_buffer_is_never_published() {
    for addr in [0,usize::MAX-200,4096] {
        let mut bad=mode(1280,800,addr);
        if addr==4096 { bad.2-=1; }
        assert!(run(mode(1,1,4096),vec![bad],false,1).is_err());
    }
}
struct Pixels(AtomicUsize);
impl wm::PixelAllocator for Pixels {
    fn alloc(&self,n:usize)->Option<wm::PixelBuf>{
        let b=wm::HEAP_PIXELS.alloc(n)?;
        self.0.fetch_add(b.words(),Ordering::Relaxed);
        Some(b)
    }
    unsafe fn free(&self, b:wm::PixelBuf){
        self.0.fetch_sub(b.words(),Ordering::Relaxed);
        // SAFETY: all buffers came from HEAP_PIXELS and transfer ownership back once.
        unsafe { wm::HEAP_PIXELS.free(b); }
    }
}
#[test]
fn a_missing_gop_device_is_reported_not_invented() {
    let m = mode(1024, 768, 0x1000);
    PROTOCOL_FAULT.with(|f| f.set(1));
    let got = run(m, vec![], false, 0);
    PROTOCOL_FAULT.with(|f| f.set(0));
    let failure = got.expect_err("a missing device is not a descriptor");
    assert_eq!(failure.error, framebuffer::FramebufferError::DeviceNotFound);
    assert_eq!(failure.miss, fallback::AcquireMiss::Quiet);
    assert!(
        fallback::fallback_reason(fallback::state_for_miss(failure.miss)).is_none(),
        "a machine with no GOP device is a headless machine, not an error to invent"
    );
    assert_eq!(
        SETS.with(|s| s.get()),
        0,
        "no mode was set on a machine without a device"
    );
}

#[test]
fn a_refused_protocol_open_is_reported_not_invented() {
    let m = mode(1024, 768, 0x1000);
    PROTOCOL_FAULT.with(|f| f.set(2));
    let got = run(m, vec![], false, 0);
    PROTOCOL_FAULT.with(|f| f.set(0));
    let failure = got.expect_err("a refused open is not a descriptor");
    assert_eq!(failure.error, framebuffer::FramebufferError::ProtocolOpenFailed);
    assert_eq!(failure.miss, fallback::AcquireMiss::OpenRefused);
    assert_eq!(
        fallback::fallback_reason(fallback::state_for_miss(failure.miss)),
        Some(fallback::REASON_OPEN_REFUSED),
        "a firmware refusal to open GOP names a serial owner, and no descriptor is published"
    );
    assert_eq!(
        SETS.with(|s| s.get()),
        0,
        "no mode was set after a refused open"
    );
}

fn gop(current: Mode, choices: Vec<Mode>) -> GraphicsOutput {
    GraphicsOutput {
        current,
        choices,
        refuse: false,
        after_set: std::cell::RefCell::new(vec![]),
    }
}

/// The first handle's exclusive open is refused. The second handle's current
/// mode passes the same keeper checks and is the one stored.
#[test]
fn first_refused_handle_keeps_the_second_validated_mode() {
    let refused = gop(mode(1024, 768, 0x1000), vec![]);
    let mut second = mode(1024, 768, 0x2000);
    second.0.2 = 1040;
    second.2 = 1040 * 768 * 4;
    prepare(vec![(refused, true), (gop(second, vec![]), false)]);
    let acquired = acquire::acquire_gop().expect("the second handle is a keeper");
    assert_eq!(acquired.reason, "current mode fits");
    assert_eq!(
        (acquired.desc.phys_addr, acquired.desc.stride),
        (0x2000, 1040)
    );
    assert_eq!(OPENS.with(|n| n.get()), 2);
    assert_eq!(SETS.with(|s| s.get()), 0, "a fitting current mode is not set");
    SLOTS.with(|slots| {
        assert!(slots.borrow()[0].gop.is_some(), "the refused handle was not opened");
        assert!(slots.borrow()[1].gop.is_none(), "the keeper handle was opened");
    });
}

#[test]
fn refused_middle_handle_still_tries_the_third() {
    prepare(vec![
        (gop(mode(1024, 768, 0x1000), vec![]), true),
        (gop(mode(1024, 768, 0x2000), vec![]), true),
        (gop(mode(1024, 768, 0x3000), vec![]), false),
    ]);
    let acquired = acquire::acquire_gop().expect("third handle has a usable mode");
    assert_eq!(acquired.desc.phys_addr, 0x3000);
    assert_eq!(OPENS.with(|n| n.get()), 3);
    assert_eq!(SETS.with(|s| s.get()), 0);
}

/// Every exclusive open fails. The desktop gate gets the open-refusal sentence.
#[test]
fn every_refused_handle_names_the_open() {
    prepare(vec![
        (gop(mode(1024, 768, 0x1000), vec![]), true),
        (gop(mode(1280, 800, 0x2000), vec![]), true),
    ]);
    let failure = acquire::acquire_gop().err().expect("no handle opened");
    assert_eq!(failure.error, framebuffer::FramebufferError::ProtocolOpenFailed);
    assert_eq!(failure.miss, fallback::AcquireMiss::OpenRefused);
    let state = fallback::state_for_miss(failure.miss);
    assert!(!fallback::descriptor_visible(state));
    assert_eq!(
        fallback::fallback_reason(state),
        Some(fallback::REASON_OPEN_REFUSED)
    );
    assert_eq!(OPENS.with(|n| n.get()), 2);
    assert_eq!(SETS.with(|s| s.get()), 0);
}

/// The first handle opens and fails the mode checks. The second is a keeper.
#[test]
fn first_unusable_handle_keeps_the_second() {
    let too_big = gop(mode(1920, 1080, 0x1000), vec![]);
    let second = gop(mode(1024, 768, 0x3000), vec![]);
    prepare(vec![(too_big, false), (second, false)]);
    let acquired = acquire::acquire_gop().expect("the second handle fits");
    assert_eq!(acquired.reason, "current mode fits");
    assert_eq!(acquired.desc.phys_addr, 0x3000);
    assert_eq!(OPENS.with(|n| n.get()), 2);
    assert_eq!(SETS.with(|s| s.get()), 0);
}

/// Both handles open and neither has a desktop mode. The last handle is above the cap.
#[test]
fn every_unusable_handle_names_the_exhausted_list() {
    prepare(vec![
        (gop(mode(1920, 1080, 0x1000), vec![]), false),
        (gop(mode(1600, 1200, 0x2000), vec![]), false),
    ]);
    let failure = acquire::acquire_gop().err().expect("no desktop mode was stored");
    assert_eq!(failure.error, framebuffer::FramebufferError::AboveDesktopCap);
    assert_eq!(failure.miss, fallback::AcquireMiss::AboveCap);
    assert_eq!(
        fallback::fallback_reason(fallback::state_for_miss(failure.miss)),
        Some(fallback::REASON_ABOVE_CAP)
    );
    assert_eq!(OPENS.with(|n| n.get()), 2);
    assert_eq!(SETS.with(|s| s.get()), 0);
}

/// A keeper on the first handle is stored. The next handle is not opened.
#[test]
fn a_valid_first_handle_does_not_open_the_next() {
    prepare(vec![
        (gop(mode(1024, 768, 0x1000), vec![]), false),
        (gop(mode(1280, 800, 0x2000), vec![]), false),
    ]);
    let acquired = acquire::acquire_gop().expect("the first handle is a keeper");
    assert_eq!(acquired.reason, "current mode fits");
    assert_eq!(acquired.desc.phys_addr, 0x1000);
    assert_eq!(OPENS.with(|n| n.get()), 1);
    SLOTS.with(|slots| {
        assert!(slots.borrow()[0].gop.is_none());
        assert!(
            slots.borrow()[1].gop.is_some(),
            "a working first handle does not open the next"
        );
    });
}

/// A listed mode fits, `set_mode` fails, and the mode firmware left current
/// does not fit. The serial sentence must not say the mode list was empty.
#[test]
fn refused_set_of_a_fitting_mode_does_not_claim_the_list_was_empty() {
    let current = mode(1920, 1080, 4096);
    let offered = mode(1024, 768, 0x9000);
    let failure = run_device(
        GraphicsOutput {
            current: current.clone(),
            choices: vec![offered],
            refuse: true,
            after_set: std::cell::RefCell::new(vec![current.0]),
        },
        1,
    )
    .expect_err("the leftover mode is not a desktop mode");
    assert_eq!(
        failure.error,
        framebuffer::FramebufferError::AboveDesktopCap
    );
    assert_eq!(failure.miss, fallback::AcquireMiss::SetModeFailed);
    let state = fallback::state_for_miss(failure.miss);
    assert!(!fallback::descriptor_visible(state));
    assert_ne!(state, fallback::STATE_ABSENT);
    assert_ne!(state, fallback::STATE_ABOVE_CAP);
    let reason = fallback::fallback_reason(state).expect("a failed set names a serial owner");
    assert_eq!(reason, fallback::REASON_SET_MODE_FAILED);
    assert!(!reason.contains(fallback::REASON_ABOVE_CAP));
}

/// The current mode is not RGB/BGR and no offered mode fits. That used to
/// stay on the quiet no-GOP path.
#[test]
fn unsupported_current_with_no_fitting_offer_names_that_format() {
    let mut current = mode(1024, 768, 4096);
    current.0.3 = PixelFormat::BltOnly;
    let mut blt = mode(1280, 800, 0x3000);
    blt.0.3 = PixelFormat::BltOnly;
    let too_big = mode(1920, 1080, 0x2000);
    let failure = run_acquired(
        GraphicsOutput {
            current,
            choices: vec![too_big, blt],
            refuse: false,
            after_set: std::cell::RefCell::new(vec![]),
        },
        0,
    )
    .err().expect("no desktop mode was stored");
    assert_eq!(
        failure.error,
        framebuffer::FramebufferError::UnsupportedFormat
    );
    assert_eq!(failure.miss, fallback::AcquireMiss::UnsupportedFormat);
    let state = fallback::state_for_miss(failure.miss);
    assert_ne!(state, fallback::STATE_ABSENT);
    assert!(!fallback::descriptor_visible(state));
    assert_eq!(
        fallback::fallback_reason(state),
        Some(fallback::REASON_UNSUPPORTED_FORMAT)
    );
}

/// No listed RGB/BGR mode fits, and the current mode is RGB/BGR but too big.
#[test]
fn no_fitting_offered_mode_names_the_exhausted_list() {
    let current = mode(1920, 1080, 4096);
    let other = mode(1600, 1200, 0x2000);
    let tiny = mode(32, 32, 0x3000);
    let failure = run_acquired(
        GraphicsOutput {
            current,
            choices: vec![other, tiny],
            refuse: false,
            after_set: std::cell::RefCell::new(vec![]),
        },
        0,
    )
    .err().expect("no desktop mode was stored");
    assert_eq!(
        failure.error,
        framebuffer::FramebufferError::AboveDesktopCap
    );
    assert_eq!(failure.miss, fallback::AcquireMiss::AboveCap);
    let state = fallback::state_for_miss(failure.miss);
    assert!(!fallback::descriptor_visible(state));
    assert_eq!(
        fallback::fallback_reason(state),
        Some(fallback::REASON_ABOVE_CAP)
    );
}

/// A failed framebuffer mapping stays invisible and explains the console fallback.
#[test]
fn framebuffer_map_failure_remains_hidden_and_is_named() {
    let state = fallback::state_after_map_failure();
    assert_eq!(state, fallback::STATE_MAP_FAILED);
    assert_ne!(state, fallback::STATE_ABSENT);
    assert!(!fallback::descriptor_visible(state));
    assert_eq!(fallback::fallback_reason(state), Some(fallback::REASON_MAP_FAILED));
}

fn with_stride(mut current: Mode, stride: usize) -> Mode {
    current.0.2 = stride;
    current
}

/// The mode is refused, nothing is stored, and the serial sentence names one check.
fn assert_named_refusal(
    current: Mode,
    error: framebuffer::FramebufferError,
    miss: fallback::AcquireMiss,
    reason: &'static str,
) {
    let failure = run(current, vec![], false, 0).expect_err("the mode is not stored");
    assert_eq!(failure.error, error);
    assert_eq!(failure.miss, miss);
    let state = fallback::state_for_miss(failure.miss);
    assert!(!fallback::descriptor_visible(state));
    assert_ne!(state, fallback::STATE_READY);
    assert_ne!(state, fallback::STATE_ABSENT);
    assert_eq!(fallback::fallback_reason(state), Some(reason));
    let sentences = [
        fallback::REASON_ZERO_SIZE,
        fallback::REASON_ABOVE_CAP,
        fallback::REASON_STRIDE_TOO_SMALL,
        fallback::REASON_SIZE_OVERFLOW,
        fallback::REASON_LAYOUT_NONE,
        fallback::REASON_BUFFER_TOO_SMALL,
        fallback::REASON_NULL_BASE,
        fallback::REASON_ADDRESS_OVERFLOW,
    ];
    assert_eq!(sentences.iter().filter(|item| **item == reason).count(), 1);
    for sentence in sentences {
        if sentence == reason {
            continue;
        }
        assert!(!reason.contains(sentence), "{reason} contains {sentence}");
    }
}

/// Width 0 and height 0 each fail the zero check before the cap, stride, or layout.
#[test]
fn zero_size_names_that_check() {
    for (width, height) in [(0, 600), (800, 0)] {
        assert_named_refusal(
            mode(width, height, 0x1000),
            framebuffer::FramebufferError::ZeroDimension,
            fallback::AcquireMiss::ZeroSize,
            fallback::REASON_ZERO_SIZE,
        );
    }
}

/// Over the 1280x800 ceiling, including a mode that would also fail layout.
/// The ceiling itself is still stored, and a larger offer is not selected.
#[test]
fn above_desktop_cap_names_that_check() {
    for (width, height) in [(1281, 800), (1280, 801), (1281, 32)] {
        assert_named_refusal(
            mode(width, height, 0x1000),
            framebuffer::FramebufferError::AboveDesktopCap,
            fallback::AcquireMiss::AboveCap,
            fallback::REASON_ABOVE_CAP,
        );
    }
    let acquired = run_acquired(
        GraphicsOutput {
            current: mode(1280, 800, 0x2000),
            choices: vec![mode(1920, 1080, 0x3000)],
            refuse: false,
            after_set: std::cell::RefCell::new(vec![]),
        },
        0,
    )
    .expect("1280x800 is still the desktop ceiling");
    assert_eq!(acquired.reason, "current mode fits");
    assert_eq!((acquired.desc.width, acquired.desc.height), (1280, 800));
}

/// Stride is checked before layout, so a tiny mode with a short stride is not "no layout".
/// A listed keeper is still set.
#[test]
fn stride_smaller_than_width_names_that_check() {
    assert_named_refusal(
        with_stride(mode(32, 32, 0x1000), 31),
        framebuffer::FramebufferError::StrideSmallerThanWidth,
        fallback::AcquireMiss::StrideTooSmall,
        fallback::REASON_STRIDE_TOO_SMALL,
    );
    let desc = run(
        with_stride(mode(800, 600, 0x1000), 100),
        vec![mode(1024, 768, 0x2000)],
        false,
        1,
    )
    .expect("a short stride does not hide a listed keeper");
    assert_eq!((desc.width, desc.height, desc.phys_addr), (1024, 768, 0x2000));
}

/// `stride * 4 * height` overflows before layout is consulted.
#[test]
fn mode_byte_size_overflow_names_that_check() {
    assert_named_refusal(
        with_stride(mode(32, 32, 0x1000), usize::MAX),
        framebuffer::FramebufferError::ArithmeticOverflow,
        fallback::AcquireMiss::SizeOverflow,
        fallback::REASON_SIZE_OVERFLOW,
    );
}

/// Inside the ceiling, with a stride that covers the width, but no desktop layout.
#[test]
fn layout_none_names_that_check() {
    assert_named_refusal(
        mode(32, 32, 0x1000),
        framebuffer::FramebufferError::LayoutNone,
        fallback::AcquireMiss::LayoutNone,
        fallback::REASON_LAYOUT_NONE,
    );
}

/// The byte size is checked after geometry. A short current buffer does not hide a listed keeper.
#[test]
fn framebuffer_byte_size_names_that_check() {
    let mut short = mode(1024, 768, 0x1000);
    short.2 = 0;
    assert_named_refusal(
        short.clone(),
        framebuffer::FramebufferError::BufferSizeTooSmall {
            required: 1024 * 768 * 4,
            actual: 0,
        },
        fallback::AcquireMiss::BufferTooSmall,
        fallback::REASON_BUFFER_TOO_SMALL,
    );
    let desc = run(short, vec![mode(1280, 800, 0x2000)], false, 1)
        .expect("a short current buffer does not hide a listed keeper");
    assert_eq!(
        (desc.width, desc.height, desc.phys_addr),
        (1280, 800, 0x2000)
    );
}

/// A null base is named before the byte-size check, even when the size would cover the mode.
#[test]
fn framebuffer_null_base_names_that_check() {
    assert_named_refusal(
        mode(1024, 768, 0),
        framebuffer::FramebufferError::NullAddress,
        fallback::AcquireMiss::NullBase,
        fallback::REASON_NULL_BASE,
    );
}

/// `base + size` overflows `u64` after geometry has passed.
#[test]
fn framebuffer_address_overflow_names_that_check() {
    assert_named_refusal(
        mode(1024, 768, usize::MAX - 200),
        framebuffer::FramebufferError::AddressOverflow,
        fallback::AcquireMiss::AddressOverflow,
        fallback::REASON_ADDRESS_OVERFLOW,
    );
}

/// `set_mode` reported success and the buffer read back is not storable.
#[test]
fn a_reported_set_that_leaves_a_bad_buffer_is_not_an_empty_list() {
    let bad = mode(1280, 800, 0);
    let failure = run_device(
        GraphicsOutput {
            current: mode(1, 1, 4096),
            choices: vec![bad],
            refuse: false,
            after_set: std::cell::RefCell::new(vec![]),
        },
        1,
    )
    .expect_err("a null framebuffer is not stored");
    assert_eq!(failure.error, framebuffer::FramebufferError::NullAddress);
    assert_eq!(failure.miss, fallback::AcquireMiss::LeftUnusable);
    let reason = fallback::fallback_reason(fallback::state_for_miss(failure.miss))
        .expect("a bad read-back names a serial owner");
    assert_eq!(reason, fallback::REASON_LEFT_UNUSABLE);
    assert!(!reason.contains(fallback::REASON_ABOVE_CAP));
    assert!(!reason.contains("set mode failed"));
}

#[test]
fn owned_compositor_releases_back_and_client_buffers_once() {
    static P:Pixels=Pixels(AtomicUsize::new(0));
    let screen=wm::ScreenInfo::new(1024,768,aios_text_render::PixelFormat::GOP_BGR);
    for _ in 0..2 {
        assert!(!wm::compositor_installed());
        assert!(matches!(wm::init_with_ownership(screen,&P),Ok(wm::Startup::New)));
        assert!(wm::compositor_installed());
        wm::with_back_buffer(|_, _| {
            // A second borrow is refused. The compositor still owns the screen.
            assert!(!wm::is_ready());
            assert!(wm::compositor_installed());
            assert!(matches!(wm::dispose_owned(), Err(wm::WmError::Busy)));
            assert!(wm::compositor_installed());
        }).unwrap();
        let initial=P.0.load(Ordering::Relaxed);
        assert!(initial>0);
        wm::create_window("first",wm::Rect::new(8,8,200,140)).unwrap();
        wm::create_window("second",wm::Rect::new(28,28,200,140)).unwrap();
        let full=P.0.load(Ordering::Relaxed);
        assert!(full>initial);
        assert!(matches!(wm::init_with_ownership(screen,&P),Ok(wm::Startup::Existing)));
        assert_eq!(full,P.0.load(Ordering::Relaxed));
        wm::dispose_owned().unwrap();
        assert!(!wm::compositor_installed());
        assert!(!wm::is_ready());
        assert!(matches!(wm::dispose_owned(),Err(wm::WmError::NotInitialised)));
        assert_eq!(0,P.0.load(Ordering::Relaxed));
    }
}

const RGB_MASK: PixelBitmask = PixelBitmask {
    red: 0x000000ff, green: 0x0000ff00, blue: 0x00ff0000, reserved: 0xff000000,
};
const BGR_MASK: PixelBitmask = PixelBitmask {
    red: 0x00ff0000, green: 0x0000ff00, blue: 0x000000ff, reserved: 0xff000000,
};

fn masked_mode(width: usize, height: usize, addr: usize, mask: PixelBitmask) -> Mode {
    let mut value = mode(width, height, addr);
    value.0.3 = PixelFormat::BitmaskWithMasks(mask);
    value
}

#[test]
fn equivalent_bitmask_current_modes_keep_native_layout_without_set() {
    for (mask, format) in [(RGB_MASK, framebuffer::PixelFormat::Rgb),
                           (BGR_MASK, framebuffer::PixelFormat::Bgr)] {
        prepare(vec![]);
        let mut current = masked_mode(1024, 768, 0x1000, mask);
        current.0.2 = 1040;
        current.2 = 1040 * 768 * 4;
        let acquired = run_acquired(GraphicsOutput {
            current, choices: vec![mode(1280, 800, 0x9000)], refuse: false,
            after_set: RefCell::new(vec![]),
        }, 0).unwrap();
        assert_eq!(acquired.reason, "current mode fits");
        assert_eq!(acquired.desc, framebuffer::FramebufferDescriptor::new(
            1024, 768, 1040, format, 0x1000, 1040 * 768 * 4));
        FRAME_READS.with(|n| assert_eq!(n.get(), 1));
    }
}

#[test]
fn equivalent_bitmask_offers_keep_area_and_first_tie_preference() {
    for masked_first in [false, true] {
        prepare(vec![]);
        let mut initial = mode(1024, 768, 0x1000);
        initial.0.3 = PixelFormat::BltOnly;
        let native = mode(1280, 800, 0x2000);
        let masked = masked_mode(1280, 800, 0x3000, RGB_MASK);
        let (first, second, addr, format) = if masked_first {
            (masked, native, 0x3000, framebuffer::PixelFormat::Rgb)
        } else {
            (native, masked, 0x2000, framebuffer::PixelFormat::Bgr)
        };
        let desc = run(initial, vec![
            masked_mode(1920, 1080, 0x4000, BGR_MASK),
            masked_mode(1024, 768, 0x5000, BGR_MASK), first, second,
        ], false, 1).unwrap();
        assert_eq!((desc.width, desc.height, desc.phys_addr, desc.format),
                   (1280, 800, addr, format));
        FRAME_READS.with(|n| assert_eq!(n.get(), 1));
    }
}

#[test]
fn non_equivalent_bitmasks_keep_named_refusal_before_buffer_access() {
    let masks = [
        PixelBitmask { reserved: 0, ..RGB_MASK }, // no 32-bit element guarantee
        PixelBitmask { reserved: 0x80000000, ..RGB_MASK }, // not the full reserved byte
        PixelBitmask { reserved: 0xff000001, ..RGB_MASK }, // overlapping reserve
        PixelBitmask { red: 0x0000ff00, ..RGB_MASK }, // overlapping channels
        PixelBitmask { red: 0xff000000, blue: 0x000000ff, reserved: 0x00ff0000,
                       ..RGB_MASK }, // different byte order
        PixelBitmask { red: 0xf800, green: 0x07e0, blue: 0x001f, reserved: 0 },
        PixelBitmask { red: 0x3ff00000, green: 0x000ffc00,
                       blue: 0x000003ff, reserved: 0xc0000000 },
    ];
    for mask in masks {
        prepare(vec![]);
        let failure = run(masked_mode(1024, 768, 0x1000, mask), vec![], false, 0)
            .expect_err("non-equivalent masks must not publish a descriptor");
        assert_eq!(failure.error, framebuffer::FramebufferError::UnsupportedFormat);
        assert_eq!(failure.miss, fallback::AcquireMiss::UnsupportedFormat);
        let state = fallback::state_for_miss(failure.miss);
        assert!(!fallback::descriptor_visible(state));
        assert_eq!(state, fallback::STATE_UNSUPPORTED_FORMAT);
        assert_eq!(fallback::fallback_reason(state), Some(fallback::REASON_UNSUPPORTED_FORMAT));
        FRAME_READS.with(|n| assert_eq!(n.get(), 0));
    }
}

#[test]
fn non_equivalent_bitmask_offers_do_not_displace_fitting_modes() {
    prepare(vec![]);
    let bad = PixelBitmask { reserved: 0, ..RGB_MASK };
    let desc = run(masked_mode(1024, 768, 0x1000, bad), vec![
        masked_mode(1280, 800, 0x2000, bad), mode(1024, 768, 0x3000),
    ], false, 1).unwrap();
    assert_eq!((desc.phys_addr, desc.format), (0x3000, framebuffer::PixelFormat::Bgr));
    FRAME_READS.with(|n| assert_eq!(n.get(), 1));
}

#[test]
fn equivalent_bitmasks_still_obey_geometry_and_buffer_refusals() {
    use framebuffer::FramebufferError as Error;
    use fallback::AcquireMiss as Miss;
    for mask in [RGB_MASK, BGR_MASK] {
        let mut short = masked_mode(1024, 768, 0x1000, mask);
        short.2 = 0;
        let cases = [
            (masked_mode(0, 768, 0x1000, mask), Error::ZeroDimension,
             Miss::ZeroSize, fallback::REASON_ZERO_SIZE, 0),
            (masked_mode(1281, 800, 0x1000, mask), Error::AboveDesktopCap,
             Miss::AboveCap, fallback::REASON_ABOVE_CAP, 0),
            (with_stride(masked_mode(1024, 768, 0x1000, mask), 1023),
             Error::StrideSmallerThanWidth, Miss::StrideTooSmall, fallback::REASON_STRIDE_TOO_SMALL, 0),
            (with_stride(masked_mode(1024, 768, 0x1000, mask), usize::MAX),
             Error::ArithmeticOverflow, Miss::SizeOverflow, fallback::REASON_SIZE_OVERFLOW, 0),
            (masked_mode(32, 32, 0x1000, mask), Error::LayoutNone,
             Miss::LayoutNone, fallback::REASON_LAYOUT_NONE, 0),
            (short, Error::BufferSizeTooSmall { required: 1024 * 768 * 4, actual: 0 },
             Miss::BufferTooSmall, fallback::REASON_BUFFER_TOO_SMALL, 1),
            (masked_mode(1024, 768, 0, mask), Error::NullAddress,
             Miss::NullBase, fallback::REASON_NULL_BASE, 1),
            (masked_mode(1024, 768, usize::MAX - 200, mask), Error::AddressOverflow,
             Miss::AddressOverflow, fallback::REASON_ADDRESS_OVERFLOW, 1),
        ];
        for (current, error, miss, reason, buffer_reads) in cases {
            prepare(vec![]);
            assert_named_refusal(current, error, miss, reason);
            FRAME_READS.with(|n| assert_eq!(n.get(), buffer_reads));
        }
    }
}

#[test]
fn bitmask_post_set_validation_uses_live_masks_including_recheck() {
    for refuse in [false, true] {
        prepare(vec![]);
        let chosen = masked_mode(1280, 800, 0x9000, RGB_MASK);
        let bad = masked_mode(1280, 800, 0x9000,
                              PixelBitmask { reserved: 0, ..RGB_MASK }).0;
        let failure = run_device(GraphicsOutput {
            current: mode(1, 1, 0x1000), choices: vec![chosen], refuse,
            after_set: RefCell::new(vec![bad, bad]),
        }, 1).expect_err("the listed format cannot authorize a bad live format");
        assert_eq!(failure.error, framebuffer::FramebufferError::UnsupportedFormat);
        assert_eq!(failure.miss, if refuse { fallback::AcquireMiss::SetModeFailed }
                               else { fallback::AcquireMiss::LeftUnusable });
        let state = fallback::state_for_miss(failure.miss);
        assert!(!fallback::descriptor_visible(state));
        assert_eq!(fallback::fallback_reason(state), Some(if refuse {
            fallback::REASON_SET_MODE_FAILED
        } else { fallback::REASON_LEFT_UNUSABLE }));
        FRAME_READS.with(|n| assert_eq!(n.get(), 0));
        READS.with(|n| assert_eq!(n.get(), if refuse { 2 } else { 3 }));
    }
}
