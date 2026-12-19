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
            pub enum PixelFormat { Rgb, Bgr, BltOnly }
            #[derive(Copy, Clone)]
            pub struct ModeInfo(pub usize, pub usize, pub usize, pub PixelFormat);
            impl ModeInfo {
                pub fn resolution(&self) -> (usize, usize) { (self.0, self.1) }
                pub fn stride(&self) -> usize { self.2 }
                pub fn pixel_format(&self) -> PixelFormat { self.3 }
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
                    assert!(!matches!(self.current.0.3, PixelFormat::BltOnly));
                    self.current.clone()
                }
            }
        }
    }
}
thread_local! {
    static DEVICE: RefCell<Option<GraphicsOutput>> = const { RefCell::new(None) };
    static SETS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    static READS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    /// 0 = both protocol steps succeed, 1 = no handle, 2 = open refused.
    static PROTOCOL_FAULT: std::cell::Cell<u8> = const {std::cell::Cell::new(0)};
}
pub mod boot {
    pub fn get_handle_for_protocol<T>() -> Result<(), ()> {
        if super::PROTOCOL_FAULT.with(|f| f.get()) == 1 {
            Err(())
        } else {
            Ok(())
        }
    }
    pub fn open_protocol_exclusive<T>(_: ()) -> Result<super::GraphicsOutput, ()> {
        if super::PROTOCOL_FAULT.with(|f| f.get()) == 2 {
            return Err(());
        }
        super::DEVICE.with(|g| g.take().ok_or(()))
    }
}
fn mode(w:usize, h:usize, addr:usize) -> Mode {
    Mode(ModeInfo(w,h,w,PixelFormat::Bgr), addr, w*h*4)
}
fn run_acquired(device:GraphicsOutput, sets:usize) ->
    Result<acquire::AcquiredGop, fallback::AcquireFailure> {
    DEVICE.with(|g|g.replace(Some(device)));
    SETS.with(|s|s.set(0));
    READS.with(|r|r.set(0));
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
    assert!(!reason.contains(fallback::REASON_NOTHING_FITS));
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
    assert_eq!(failure.miss, fallback::AcquireMiss::Quiet);
    assert!(
        fallback::fallback_reason(fallback::state_for_miss(failure.miss)).is_none(),
        "a firmware refusal to open GOP is reported, and no descriptor is published"
    );
    assert_eq!(
        SETS.with(|s| s.get()),
        0,
        "no mode was set after a refused open"
    );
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
        framebuffer::FramebufferError::DoesNotFitDesktop
    );
    assert_eq!(failure.miss, fallback::AcquireMiss::SetModeFailed);
    let state = fallback::state_for_miss(failure.miss);
    assert!(!fallback::descriptor_visible(state));
    assert_ne!(state, fallback::STATE_ABSENT);
    assert_ne!(state, fallback::STATE_NOTHING_FITS);
    let reason = fallback::fallback_reason(state).expect("a failed set names a serial owner");
    assert_eq!(reason, fallback::REASON_SET_MODE_FAILED);
    assert!(!reason.contains(fallback::REASON_NOTHING_FITS));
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
        framebuffer::FramebufferError::DoesNotFitDesktop
    );
    assert_eq!(failure.miss, fallback::AcquireMiss::NothingFits);
    let state = fallback::state_for_miss(failure.miss);
    assert!(!fallback::descriptor_visible(state));
    assert_eq!(
        fallback::fallback_reason(state),
        Some(fallback::REASON_NOTHING_FITS)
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
    assert!(!reason.contains(fallback::REASON_NOTHING_FITS));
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
