//! Exercise the production shell reader, compiled in-process by Cargo.
use crate::arch;
use crate::desktop_host::shell_reader::{install, update, Edit, Model};

const LINE_MAX: usize = 128;
include!(concat!(env!("OUT_DIR"), "/shell_read_line.rs"));

#[test]
fn continuous_keyboard_and_serial_input_step_desktop_on_a_bounded_budget() {
    for keyboard in [false, true] {
        let data: Vec<u8> = (0..96).map(|i| b'a' + (i % 26) as u8).collect();
        let _script = install(Model {
            keyboard,
            bytes: data.iter().copied().map(Some).chain([Some(b'\n')]).collect(),
            ..Model::default()
        });
        let mut line = [0; LINE_MAX];
        let n = read_line(&mut line);
        assert_eq!(&line[..n], data.as_slice());
        update(|m| {
            assert_eq!(m.services, [32, 64, 96]);
            assert_eq!(m.accepted, 97);
            assert_eq!(m.rejected, 0);
            assert_eq!(&m.echo[..96], data.as_slice());
            assert_eq!(&m.echo[96..], b"\n\r\n");
        });
    }
    // Once the line is full, rejected bytes still spend the budget.
    for keyboard in [false, true] {
        let _script = install(Model {
            keyboard,
            bytes: std::iter::repeat(Some(b'x')).take(160).chain([Some(b'\n')]).collect(),
            ..Model::default()
        });
        let mut line = [0; LINE_MAX];
        assert_eq!(read_line(&mut line), LINE_MAX);
        assert_eq!(line, [b'x'; LINE_MAX]);
        update(|m| {
            assert_eq!(m.services, [32, 64, 96, 128, 160]);
            assert_eq!(m.rejected, 32);
        });
    }
    real_session_keeps_terminal_pixels_across_budget_services();
}

#[test]
fn idle_and_line_editing_keep_the_original_byte_order() {
    for keyboard in [false, true] {
        let script = [None, Some(b'a'), Some(b'b'), Some(8), Some(b'c'),
                      Some(0), Some(3), Some(b'd'), Some(127), Some(b'e'), Some(b'\n')];
        let _script = install(Model { keyboard, bytes: script.into(), ..Model::default() });
        let mut line = [0; LINE_MAX];
        let n = read_line(&mut line);
        assert_eq!(&line[..n], b"ace");
        update(|m| {
            assert_eq!(m.services, [0]);
            assert_eq!(m.accepted, 10);
            assert_eq!(m.edits, ["insert", "insert", "backspace", "insert", "insert", "backspace", "insert", "newline"]);
            assert_eq!(m.echo.as_slice(), b"ab\x08\x08 \x08c\0\x03d\x7f\x08 \x08e\n\r\n");
        });
    }
}

fn real_session_edit(event: Edit) {
    match event {
        Edit::Service => super::session::service(),
        Edit::Newline => super::session::newline(),
        Edit::Backspace => super::session::backspace(),
        Edit::Insert(byte) => super::session::insert(byte),
    }
}

fn real_session_keeps_terminal_pixels_across_budget_services() {
    let _lock = super::host_lock();
    let _cleanup = super::SessionCleanup;
    let data: Vec<u8> = (0..96).map(|i| b'a' + (i % 26) as u8).collect();

    // Baseline: the same real terminal receives the ordered line without the
    // extra intermediate service calls. Compare its final composed pixels.
    super::boot_test_session();
    super::session::prompt();
    for &byte in &data { super::session::insert(byte); }
    super::session::newline();
    super::session::service();
    let expected = super::wm::with_back_buffer(|pixels, _| pixels.to_vec()).unwrap();

    super::boot_test_session();
    super::session::prompt();
    let term = super::session::terminal_window();
    let windows = super::wm::window_count();
    let refusals = super::wm::reentrancy_refusals();
    let _script = install(Model {
        bytes: data.iter().copied().map(Some).chain([Some(b'\n')]).collect(),
        on_edit: Some(real_session_edit),
        ..Model::default()
    });
    let mut line = [0; LINE_MAX];
    let n = read_line(&mut line);
    assert_eq!(&line[..n], data.as_slice());
    update(|m| {
        assert_eq!(m.services, [32, 64, 96]);
        assert_eq!(m.accepted, 97);
        assert_eq!(m.rejected, 0);
        assert_eq!(&m.echo[..96], data.as_slice());
        assert_eq!(&m.echo[96..], b"\n\r\n");
        assert!(m.bytes.is_empty());
    });
    assert!(super::session::is_running());
    assert_eq!(super::session::terminal_window(), term);
    assert_eq!(super::wm::focused(), Some(term));
    assert_eq!(super::wm::window_count(), windows);
    assert_eq!(super::wm::reentrancy_refusals(), refusals);
    let actual = super::wm::with_back_buffer(|pixels, _| pixels.to_vec()).unwrap();
    assert!(actual == expected, "budget servicing preserves the real terminal image");
}
