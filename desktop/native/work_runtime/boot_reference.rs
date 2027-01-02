//! Compare these real session transfers with QMP screen captures on the runner.
//! The guest has no knowledge of these frames or of this input sequence.
use aios_ps2kbd::{Decoder, InputConsumer, InputEvent, InputQueue};
use desktop_apps::wm::HEAP_PIXELS;
use std::{fs::OpenOptions, io::Write, path::PathBuf};
use work_runtime::{Session, State};
use work_shell::{App, H, W};

fn capture(name: &str, frame: &[u32]) {
    assert_eq!((W, H), (1280, 800));
    assert_eq!(frame.len(), W * H);
    let Some(dir) = std::env::var_os("MEOW_REFERENCE_DIR") else { return };
    let path = PathBuf::from(dir).join(format!("{name}.rgb"));
    let mut f = OpenOptions::new().write(true).create_new(true).open(path).unwrap();
    let mut row = Vec::with_capacity(3 * W);
    for pixels in frame.chunks_exact(W) {
        row.clear();
        for px in pixels {
            let [b, g, r, _] = px.to_le_bytes();
            row.extend_from_slice(&[r, g, b]);
        }
        f.write_all(&row).unwrap();
    }
}

#[test]
fn direct_boot_and_key_transfers() {
    let mut q = InputQueue::new();
    let mut decoder = Decoder::new();
    let mut s = Session::start(q.audit(), &HEAP_PIXELS).unwrap();
    assert_eq!(s.project_version(), None);
    let mut prev = Vec::new();
    let mut clock = 0;
    let mut transfer = |name: &str, keys: &[u8], focus: App, expected: State| {
        let mut batch = Vec::new();
        for &code in keys {
            let e = decoder.push(code).expect("valid Set 1 make or break");
            q.push(InputEvent::Key(e));
            batch.push(q.pop_for(InputConsumer::Desktop).unwrap());
        }
        clock += 50;
        let mut fresh = Vec::new();
        let state = s.turn(clock, &batch, q.audit(), |frame| {
            fresh.extend_from_slice(frame);
            frame.len()
        }).unwrap();
        assert_eq!(state, expected, "{name}");
        assert_eq!(s.focus(), Some(focus), "{name}");
        assert_eq!(fresh.len(), W * H);
        if !prev.is_empty() {
            assert!(fresh.iter().zip(&prev).filter(|(a,b)| a != b).count() > 10, "{name}");
        }
        capture(name, &fresh);
        prev = fresh;
    };
    transfer("boot", &[], App::Files, State::Ready);
    transfer("editor", &[0x38, 0x03, 0x83, 0xb8], App::Notes, State::Ready);
    // Four ordinary keys, no modifier held. Verify a visible edit in Notes.
    transfer("notes", &[0x32, 0xb2, 0x12, 0x92, 0x18, 0x98, 0x11, 0x91],
        App::Notes, State::Ready);
    transfer("back", &[0x38, 0x02, 0x82, 0xb8], App::Files, State::Ready);
    transfer("prompt", &[0x1d, 0x10, 0x90, 0x9d], App::Files, State::Question);
    transfer("cancel", &[0x01, 0x81], App::Files, State::Ready);
    assert!(s.stopped().is_none());
}
