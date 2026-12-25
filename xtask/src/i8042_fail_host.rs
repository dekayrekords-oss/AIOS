//! Host runs of production `i8042.rs` text that never executes port `asm!`.
//!
//! `build.rs` copies the functions into `i8042_fail.rs`. `in_u8` and `service`
//! here are host stand-ins: the production bodies are `in al, dx` and
//! `pushfq`/`cli`, which this crate does not compile. The stand-in `service`
//! runs only if `poll_shell_byte` or `drain_input_events` misses the not-ready
//! return. No `#[cfg]` was added to the kernel.

use core::sync::atomic::AtomicU32;

static BEGIN_POLLS: AtomicU32 = AtomicU32::new(0);

mod telemetry {
    use core::sync::atomic::Ordering;

    pub fn begin_poll() {
        super::BEGIN_POLLS.fetch_add(1, Ordering::Relaxed);
    }
}

mod included {
    use core::cell::UnsafeCell;
    use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, AtomicUsize, Ordering};
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::sync::{Mutex, MutexGuard};

    use aios_ps2kbd::{
        Action, Classifier, Decoder, InputEvent, InputQueue, Key, KeyEvent, Modifiers, MouseDecoder,
        STATUS_AUX, STATUS_OBF, shell_byte,
    };

    thread_local! {
        static PORT_SCRIPT: RefCell<VecDeque<u8>> = const { RefCell::new(VecDeque::new()) };
        static PORT_LOG: RefCell<Vec<(u16, u8)>> = const { RefCell::new(Vec::new()) };
    }
    static SERVICE_CALLS: AtomicU32 = AtomicU32::new(0);

    fn lock() -> MutexGuard<'static, ()> {
        static GATE: Mutex<()> = Mutex::new(());
        GATE.lock().unwrap_or_else(|err| err.into_inner())
    }

    /// Scripted data/status port. Discard calls this with the production port
    /// numbers; it is not the kernel `in al, dx`.
    fn in_u8(port: u16) -> u8 {
        let value = PORT_SCRIPT.with(|script| {
            let mut script = script.borrow_mut();
            assert!(!script.is_empty(), "discard read past the script");
            script.pop_front().unwrap()
        });
        PORT_LOG.with(|log| log.borrow_mut().push((port, value)));
        value
    }

    /// Reached only when a not-ready return is missing. A key then comes back
    /// from the real poll/drain tail, so the `None` / `0` assert fails.
    fn service(d: &mut Driver, _budget: u32) {
        SERVICE_CALLS.fetch_add(1, Ordering::Relaxed);
        d.queue.push(key_press());
    }

    fn key_press() -> InputEvent {
        InputEvent::Key(KeyEvent {
            key: Key::A,
            action: Action::Press,
            mods: Modifiers::default(),
            extended: false,
            make: 0,
        })
    }

    include!(concat!(env!("OUT_DIR"), "/i8042_fail.rs"));

    fn reset() {
        AUX_READ.store(0, Ordering::Relaxed);
        AUX_WRITE.store(0, Ordering::Relaxed);
        AUX_DROPPED.store(0, Ordering::Relaxed);
        MOUSE_IRQS.store(0, Ordering::Relaxed);
        KBD_BYTES.store(0, Ordering::Relaxed);
        for slot in 0..AUX_QUEUE_CAPACITY {
            AUX_BUF[slot].store(0, Ordering::Relaxed);
            AUX_RESYNC[slot].store(false, Ordering::Relaxed);
        }
        {
            let d = driver();
            d.ready = false;
            d.mouse_ready = false;
            d.buttons = 0;
            d.aux_held = 0;
            d.mode_in = 0;
            d.mode_out = 0;
            d.mouse_ack = 0;
            d.reason = "not probed";
            d.mouse_reason = "not probed";
            d.queue.clear();
            d.dec = Decoder::new();
            d.mouse = MouseDecoder::new();
            d.class.cancel();
        }
        SERVICE_CALLS.store(0, Ordering::Relaxed);
        super::BEGIN_POLLS.store(0, Ordering::Relaxed);
        PORT_SCRIPT.with(|script| script.borrow_mut().clear());
        PORT_LOG.with(|log| log.borrow_mut().clear());
    }

    fn assert_idle() {
        let probed = probe();
        assert!(!probed.ready);
        assert!(!probed.mouse_ready);
        assert_eq!(probed.mode_in, 0);
        assert_eq!(probed.mode_out, 0);
        assert_eq!(probed.mouse_ack, 0);
        assert_eq!(probed.reason, "not probed");
        assert_eq!(probed.mouse_reason, "not probed");
        let stats = mouse_stats();
        assert_eq!(stats.irqs, 0);
        assert_eq!(stats.byte_dropped, 0);
        assert_eq!(stats.resync_dropped, 0);
        assert_eq!(stats.overflow_dropped, 0);
        let d = driver();
        assert_eq!(d.buttons, 0);
        assert_eq!(d.aux_held, 0);
        assert!(d.queue.is_empty());
        assert!(!d.dec.pending_prefix());
    }

    fn scripted_arm(mouse_ready: bool, head: &[u8]) -> Vec<(u16, u8)> {
        reset();
        assert_idle();
        {
            let d = driver();
            d.ready = true;
            d.mouse_ready = mouse_ready;
            d.buttons = 9;
            d.aux_held = 4;
            d.queue.push(key_press());
            assert!(
                d.dec.push(0xE0).is_none(),
                "0xE0 arms a prefix and emits no key",
            );
            assert!(
                d.dec.pending_prefix(),
                "0xE0 arms a prefix arm_shell must drop",
            );
        }
        let mut script = head.to_vec();
        script.resize(32, 0);
        PORT_SCRIPT.with(|slot| *slot.borrow_mut() = VecDeque::from(script));
        PORT_LOG.with(|log| log.borrow_mut().clear());
        arm_shell();
        assert_eq!(driver().buttons, 0, "arm_shell clears buttons");
        assert_eq!(driver().aux_held, 0, "arm_shell clears aux_held");
        assert!(
            !driver().dec.pending_prefix(),
            "arm_shell installs a fresh decoder",
        );
        assert!(driver().queue.pop().is_none());
        let probed = probe();
        assert!(probed.ready);
        assert_eq!(probed.mouse_ready, mouse_ready);
        assert_eq!(probed.mode_in, 0);
        assert_eq!(probed.mode_out, 0);
        assert_eq!(probed.mouse_ack, 0);
        assert_eq!(probed.reason, "not probed");
        assert_eq!(probed.mouse_reason, "not probed");
        PORT_LOG.with(|log| log.borrow().clone())
    }

    #[test]
    fn full_aux_ring_drop_keeps_the_write_index_and_counts_the_loss() {
        let _gate = lock();
        reset();
        assert_idle();
        let usable = AUX_QUEUE_CAPACITY - 1;
        for byte in 0..usable {
            aux_push(byte as u8);
        }
        assert_eq!(AUX_WRITE.load(Ordering::Relaxed), usable);
        assert_eq!(AUX_DROPPED.load(Ordering::Relaxed), 0);
        let write = AUX_WRITE.load(Ordering::Relaxed);
        aux_push(0xEE);
        assert_eq!(AUX_DROPPED.load(Ordering::Relaxed), 1);
        assert_eq!(mouse_stats().byte_dropped, 1);
        assert_eq!(AUX_WRITE.load(Ordering::Relaxed), write);
        assert!(AUX_RESYNC[write].load(Ordering::Relaxed));
        assert_eq!(AUX_BUF[write].load(Ordering::Relaxed), 0);
        assert_eq!(aux_pop(), Some((0, false)));
        aux_push(0x11);
        let mut popped = Vec::new();
        while let Some(item) = aux_pop() {
            popped.push(item);
        }
        assert_eq!(popped.len(), usable);
        for (index, item) in popped.iter().enumerate() {
            if index + 1 == popped.len() {
                assert_eq!(*item, (0x11, true));
            } else {
                assert_eq!(*item, ((index + 1) as u8, false));
            }
        }
    }

    #[test]
    fn arm_shell_discard_output_stops_on_absent_status_without_a_data_read() {
        let _gate = lock();
        let log = scripted_arm(false, &[0xFF]);
        assert_eq!(log, vec![(STATUS, 0xFF)]);
    }

    #[test]
    fn arm_shell_discard_output_stops_on_empty_output_without_a_data_read() {
        let _gate = lock();
        let log = scripted_arm(false, &[0x00]);
        assert_eq!(log, vec![(STATUS, 0x00)]);
    }

    #[test]
    fn arm_shell_discard_output_reads_the_keyboard_byte_while_output_is_full() {
        let _gate = lock();
        let log = scripted_arm(false, &[STATUS_OBF, 0xA5, 0x00]);
        assert_eq!(log, vec![(STATUS, STATUS_OBF), (DATA, 0xA5), (STATUS, 0x00)]);
    }

    #[test]
    fn arm_shell_discard_keyboard_output_stops_on_absent_status_without_a_data_read() {
        let _gate = lock();
        let log = scripted_arm(true, &[0xFF]);
        assert_eq!(log, vec![(STATUS, 0xFF)]);
    }

    #[test]
    fn arm_shell_discard_keyboard_output_stops_on_empty_output_without_a_data_read() {
        let _gate = lock();
        let log = scripted_arm(true, &[0x00]);
        assert_eq!(log, vec![(STATUS, 0x00)]);
    }

    #[test]
    fn arm_shell_discard_keyboard_output_leaves_the_aux_byte_unread() {
        let _gate = lock();
        let aux = STATUS_OBF | STATUS_AUX;
        let log = scripted_arm(true, &[aux, 0xAB]);
        assert_eq!(log, vec![(STATUS, aux)]);
    }

    #[test]
    fn arm_shell_discard_keyboard_output_reads_a_keyboard_byte() {
        let _gate = lock();
        let log = scripted_arm(true, &[STATUS_OBF, 0xA5, 0x00]);
        assert_eq!(log, vec![(STATUS, STATUS_OBF), (DATA, 0xA5), (STATUS, 0x00)]);
    }

    #[test]
    fn poll_shell_byte_returns_none_while_the_driver_is_not_ready() {
        let _gate = lock();
        reset();
        assert_idle();
        assert_eq!(poll_shell_byte(), None);
        assert_eq!(SERVICE_CALLS.load(Ordering::Relaxed), 0);
        assert_eq!(super::BEGIN_POLLS.load(Ordering::Relaxed), 1);
        assert!(driver().queue.pop().is_none());
    }

    #[test]
    fn drain_input_events_returns_zero_while_the_driver_is_not_ready() {
        let _gate = lock();
        reset();
        assert_idle();
        let mut seen = 0u32;
        let handed = drain_input_events(|_| seen += 1);
        assert_eq!(handed, 0);
        assert_eq!(seen, 0);
        assert_eq!(SERVICE_CALLS.load(Ordering::Relaxed), 0);
        assert_eq!(super::BEGIN_POLLS.load(Ordering::Relaxed), 1);
    }
}
