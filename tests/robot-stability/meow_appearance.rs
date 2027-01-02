use aios_text_render::PixelFormat;
use aios_vfs::selected::Right;
use desktop_apps::{
    app_surface::{
        ACCENT, AMBER, BORDER, BORDER_STRONG, DANGER_SOFT, DISABLED_BG, ELEVATED, INK, MINT,
        NIGHT, OK_SOFT, RAIL, RED, SELECT, SIDE, SOFT, WARN_SOFT,
    },
    clients::{Server, MAX_BYTES},
    look::Rgb,
    notes_client::CTRL,
    wm::{ScreenInfo, HEAP_PIXELS},
};
use std::collections::BTreeSet;
use std::io::Write;
use std::path::Path;
use vault::Vault;
use work_shell::*;

const SYNTHETIC_NOTES: &[(&str, &[u8])] = &[
    (
        "morning-field-notes.txt",
        b"Morning Field Notes\nClear dawn light over the ridge.\nSort studio sketches and review notebook margins.",
    ),
    (
        "reading-list.txt",
        b"Studio Reading List\n1. Timeless Way of Building\n2. Grid Systems in Graphic Design\n3. Interaction of Color",
    ),
    (
        "cabin-checklist.txt",
        b"Weekend Cabin Checklist\n[x] Wool blankets\n[x] Coffee beans\n[ ] Sketchbook and pencils",
    ),
    (
        "pear-tart-recipe.txt",
        b"Autumn Pear Tart\nFirm pears, almond flour, brown butter, fresh ginger.\nBake until warm amber.",
    ),
    (
        "palette-study.txt",
        b"Dawn Alabaster  #FBF9F5\nWarm Stone      #F1ECE3\nTerracotta      #B84A27\nAlpine Sage     #245D44",
    ),
];

fn fresh() -> (Vault, Desk) {
    let mut v = Vault::seed(7, SYNTHETIC_NOTES).unwrap();
    let list = v.approve(Right::List, "").unwrap();
    let d = Desk::new(&v, list, &HEAP_PIXELS, MAX_BYTES).unwrap();
    (v, d)
}

fn px(c: Rgb) -> u32 {
    c.to_pixel(PixelFormat::GOP_BGR)
}

fn key(d: &mut Desk, v: &mut Vault, k: u16, m: u8) -> Effect {
    d.input(v, 10, Input::Press(k, m)).unwrap()
}

fn launch(d: &mut Desk, v: &mut Vault, a: App) -> Effect {
    key(d, v, 49 + a as u16, ALT)
}

fn close(d: &mut Desk, v: &mut Vault) -> Effect {
    key(d, v, b'w'.into(), CTRL)
}

fn hide(d: &mut Desk, v: &mut Vault) -> Effect {
    key(d, v, b'm'.into(), ALT)
}

fn frame(d: &mut Desk, v: &mut Vault) -> Vec<u32> {
    let mut out = Vec::new();
    d.present(v, 10, |f| {
        out.extend_from_slice(f);
        f.len()
    })
    .unwrap();
    assert_eq!(out.len(), W * H);
    d.verify_focus().unwrap();
    out
}

fn region(buf: &[u32], x: usize, y: usize, w: usize, h: usize) -> Vec<u32> {
    let mut out = Vec::with_capacity(w * h);
    for row in y..y + h {
        let start = row * W + x;
        out.extend_from_slice(&buf[start..start + w]);
    }
    out
}

fn has_color(buf: &[u32], x: usize, y: usize, w: usize, h: usize, c: Rgb) -> bool {
    let want = px(c);
    (y..y + h).any(|row| buf[row * W + x..row * W + x + w].contains(&want))
}

fn tile_patch(buf: &[u32], a: App) -> Vec<u32> {
    region(buf, 144 + a as usize * 178, 9, 172, 48)
}

fn wire(seq: u64, t: u64, flags: u32) -> [u8; 48] {
    let mut b = [0; 48];
    b[..4].copy_from_slice(b"MON1");
    b[4..12].copy_from_slice(&seq.to_le_bytes());
    b[12..20].copy_from_slice(&t.to_le_bytes());
    for (n, k) in [8u32, 352, 4341, 16384, 51624, 131072, flags]
        .into_iter()
        .enumerate()
    {
        b[n * 4 + 20..n * 4 + 24].copy_from_slice(&k.to_le_bytes());
    }
    b
}

#[test]
fn files_workspace_verifies_meow_palette_logo_icons_and_exports_bgrx() {
    // Raw client_windows::Server::new keeps its default solid black backdrop.
    let mut raw = Server::new(ScreenInfo::new(W, H, PixelFormat::GOP_BGR), &HEAP_PIXELS).unwrap();
    let mut raw_frame = Vec::new();
    raw.present(|report, words, _| {
        raw_frame.extend_from_slice(words);
        report.pixels
    });
    assert_eq!(raw_frame.len(), W * H);
    assert_eq!(raw_frame[350 * W + 560], PixelFormat::GOP_BGR.pack(0, 0, 0));

    let (mut v, mut d) = fresh();
    let idle = frame(&mut d, &mut v);

    // Desk::with_backing installs Look::DEFAULT theme & wallpaper (non-black).
    assert_ne!(idle[350 * W + 950], PixelFormat::GOP_BGR.pack(0, 0, 0));
    // Light dawn alabaster top rail, dock tray, and bottom bar.
    assert_eq!(idle[4 * W + 8], px(RAIL));
    assert_eq!(idle[(H - 4) * W + 8], px(RAIL));
    assert_eq!(idle[10 * W + 141], px(SIDE));

    // Geometric cat emblem at (24, 25): pointed ears with open crown gap,
    // dawn alabaster eyes, and terracotta diamond nose.
    assert_eq!(idle[25 * W + (24 + 2)], px(Rgb::rgb(37, 44, 56)));
    assert_eq!(idle[25 * W + (24 + 14)], px(Rgb::rgb(37, 44, 56)));
    assert_eq!(idle[25 * W + (24 + 8)], px(RAIL));
    assert_eq!(idle[(25 + 7) * W + (24 + 4)], px(ELEVATED));
    assert_eq!(idle[(25 + 11) * W + (24 + 8)], px(ACCENT));

    // Five small recognizable original pixel icons, each multi-colored and distinct.
    let icons: Vec<Vec<u32>> = APPS
        .iter()
        .map(|&a| region(&idle, 144 + a as usize * 178 + 9, 18, 24, 24))
        .collect();
    for icon in &icons {
        let distinct: BTreeSet<u32> = icon.iter().copied().collect();
        assert!(distinct.len() >= 4, "expected detailed pixel icon");
    }
    for i in 0..icons.len() {
        for j in (i + 1)..icons.len() {
            assert_ne!(icons[i], icons[j], "icons {i} and {j} must differ");
        }
    }

    // Open Files and enter the seeded friendly notes folder.
    assert_eq!(launch(&mut d, &mut v, App::Files), Effect::Open(App::Files));
    assert_eq!(key(&mut d, &mut v, 13, 0), Effect::Received(App::Files));
    assert!(d.files().and_then(|f| f.location()).is_some());
    assert_eq!(d.files().unwrap().entries().len(), SYNTHETIC_NOTES.len());

    let files_open = frame(&mut d, &mut v);
    assert_ne!(tile_patch(&files_open, App::Files), tile_patch(&idle, App::Files));
    // Active Files tile shows elevated paper card + terracotta border & bottom indicator.
    assert_eq!(files_open[9 * W + (144 + 86)], px(ACCENT));
    assert_eq!(files_open[53 * W + (144 + 86)], px(ACCENT));

    // Files client area uses dawn paper, warm stone sidebar, terracotta selection, sage badge.
    let r = App::Files.client();
    let (rx, ry, rw, rh) = (r.x as usize, r.y as usize, r.w as usize, r.h as usize);
    assert!(has_color(&files_open, rx, ry, rw, rh, NIGHT));
    assert!(has_color(&files_open, rx, ry, 150, rh, SIDE));
    assert!(has_color(&files_open, rx + 160, ry + 70, rw - 170, 40, SELECT));
    assert!(has_color(&files_open, rx + 160, ry + 70, rw - 170, 40, ACCENT));
    assert!(has_color(&files_open, rx + rw - 132, ry + 10, 124, 28, OK_SOFT));
    assert!(has_color(&files_open, rx + rw - 132, ry + 10, 124, 28, MINT));

    // Export the File-open workspace frame as raw BGRX little-endian at W x H.
    let path = Path::new(env!("CARGO_TARGET_DIR")).join("meow-files.bgrx");
    let data: Vec<u8> = files_open.iter().flat_map(|w| w.to_le_bytes()).collect();
    let mut f = std::fs::File::options()
        .write(true)
        .create_new(true)
        .open(path)
        .unwrap();
    f.write_all(&data).unwrap();
    f.sync_all().unwrap();
}

#[test]
fn rail_states_dirty_disabled_distinct_alerts_and_ai_badge() {
    let (mut v, mut d) = fresh();
    let idle = frame(&mut d, &mut v);

    // Focused clean Notes tile.
    assert_eq!(launch(&mut d, &mut v, App::Notes), Effect::Open(App::Notes));
    let notes_clean = frame(&mut d, &mut v);
    let nx = 144 + App::Notes as usize * 178;
    assert_eq!(notes_clean[9 * W + nx + 86], px(ACCENT));
    assert_eq!(notes_clean[53 * W + nx + 86], px(ACCENT));
    assert!(!has_color(&notes_clean, nx, 9, 172, 48, WARN_SOFT));

    // Dirty Notes tile gains warm amber Unsaved pill while remaining focused.
    assert_eq!(key(&mut d, &mut v, b'M'.into(), 0), Effect::Received(App::Notes));
    assert!(d.tile(App::Notes).dirty);
    let notes_dirty = frame(&mut d, &mut v);
    assert_ne!(tile_patch(&notes_dirty, App::Notes), tile_patch(&notes_clean, App::Notes));
    assert_eq!(notes_dirty[53 * W + nx + 86], px(ACCENT));
    assert!(has_color(&notes_dirty, nx + 100, 31, 68, 16, WARN_SOFT));
    assert!(has_color(&notes_dirty, nx + 100, 31, 68, 16, AMBER));
    // Notes surface paints dawn alabaster paper with terracotta caret.
    let nr = App::Notes.client();
    assert!(has_color(
        &notes_dirty,
        nr.x as usize,
        nr.y as usize,
        nr.w as usize,
        nr.h as usize,
        NIGHT
    ));
    assert!(has_color(
        &notes_dirty,
        nr.x as usize + 50,
        nr.y as usize + 80,
        120,
        60,
        ACCENT
    ));

    // Launch Canvas: Canvas becomes Focused, Notes becomes Running + Unsaved.
    assert_eq!(launch(&mut d, &mut v, App::Canvas), Effect::Open(App::Canvas));
    assert_eq!(key(&mut d, &mut v, 32, 0), Effect::Received(App::Canvas));
    let canvas_active = frame(&mut d, &mut v);
    let cx = 144 + App::Canvas as usize * 178;
    assert_eq!(canvas_active[9 * W + cx + 86], px(ACCENT));
    assert_eq!(canvas_active[53 * W + cx + 86], px(ACCENT));
    assert_eq!(canvas_active[9 * W + nx + 86], px(BORDER_STRONG));
    assert_eq!(canvas_active[53 * W + nx + 86], px(SOFT));
    assert!(has_color(&canvas_active, nx + 100, 31, 68, 16, WARN_SOFT));
    // Canvas drawing surface paints crisp slate ink on elevated paper + terracotta cursor.
    let cr = App::Canvas.client();
    assert!(has_color(
        &canvas_active,
        cr.x as usize + 12,
        cr.y as usize + 62,
        512,
        256,
        ELEVATED
    ));
    assert!(has_color(
        &canvas_active,
        cr.x as usize + 12,
        cr.y as usize + 62,
        512,
        256,
        INK
    ));
    assert!(has_color(
        &canvas_active,
        cr.x as usize + 12,
        cr.y as usize + 62,
        512,
        256,
        ACCENT
    ));

    // Hide Canvas: Canvas tile transitions to Hidden with amber indicator.
    assert_eq!(hide(&mut d, &mut v), Effect::Hidden(App::Canvas));
    assert_eq!(d.tile(App::Canvas).state, LaunchState::Hidden);
    let canvas_hidden = frame(&mut d, &mut v);
    assert_ne!(tile_patch(&canvas_hidden, App::Canvas), tile_patch(&idle, App::Canvas));
    assert_ne!(
        tile_patch(&canvas_hidden, App::Canvas),
        tile_patch(&canvas_active, App::Canvas)
    );
    assert_eq!(canvas_hidden[9 * W + cx + 86], px(BORDER));
    assert!(has_color(&canvas_hidden, cx + 78, 50, 16, 6, AMBER));

    // Dirty Notes close modal disables non-active tiles and displays warning bar.
    assert_eq!(d.focus(), Some(App::Notes));
    assert_eq!(close(&mut d, &mut v), Effect::Received(App::Notes));
    assert!(d.modal());
    let modal_frame = frame(&mut d, &mut v);
    assert_ne!(tile_patch(&modal_frame, App::Files), tile_patch(&idle, App::Files));
    assert!(has_color(&modal_frame, 144, 9, 172, 48, DISABLED_BG));
    assert!(has_color(&modal_frame, 14, H - 40, 782, 34, WARN_SOFT));
    assert!(has_color(&modal_frame, 14, H - 40, 782, 34, AMBER));
    assert!(!has_color(&modal_frame, 14, H - 40, 782, 34, DANGER_SOFT));

    // Escape exits modal and restores Files tile to enabled Closed state.
    assert_eq!(key(&mut d, &mut v, 27, 0), Effect::Received(App::Notes));
    assert!(!d.modal());
    let after_esc = frame(&mut d, &mut v);
    assert_eq!(tile_patch(&after_esc, App::Files), tile_patch(&idle, App::Files));

    // Distinct warning (picker) vs error (refused action) styling in bottom bar.
    assert!(matches!(key(&mut d, &mut v, b's'.into(), CTRL), Effect::Destination(_)));
    let picker_warn = frame(&mut d, &mut v);
    assert!(has_color(&picker_warn, 14, H - 40, 782, 34, WARN_SOFT));
    assert!(!has_color(&picker_warn, 14, H - 40, 782, 34, DANGER_SOFT));

    assert_eq!(d.input(&mut v, 10, Input::Press(49, ALT)), Err(Fault::Busy));
    let picker_err = frame(&mut d, &mut v);
    assert!(has_color(&picker_err, 14, H - 40, 782, 34, DANGER_SOFT));
    assert!(has_color(&picker_err, 14, H - 40, 782, 34, RED));
    assert!(!has_color(&picker_err, 14, H - 40, 782, 34, WARN_SOFT));
    assert_ne!(
        region(&picker_warn, 14, H - 40, 782, 34),
        region(&picker_err, 14, H - 40, 782, 34)
    );
    assert_eq!(key(&mut d, &mut v, 27, 0), Effect::Keep);
    assert!(!d.modal());

    // Local AI badge transitions visibly from AI off to AI on (sage pill).
    assert_eq!(launch(&mut d, &mut v, App::Settings), Effect::Open(App::Settings));
    let ai_off = frame(&mut d, &mut v);
    assert!(!has_color(&ai_off, 1040, 17, 72, 32, OK_SOFT));
    assert!(d.refresh(10, &wire(1, 10, 6)));
    assert_eq!(key(&mut d, &mut v, 13, 0), Effect::Policy(Verdict::Asked));
    frame(&mut d, &mut v);
    assert_eq!(key(&mut d, &mut v, 13, CTRL), Effect::Policy(Verdict::Enabled));
    assert!(d.local());
    let ai_on = frame(&mut d, &mut v);
    assert_ne!(
        region(&ai_off, 1040, 17, 72, 32),
        region(&ai_on, 1040, 17, 72, 32)
    );
    assert!(has_color(&ai_on, 1040, 17, 72, 32, OK_SOFT));
    assert!(has_color(&ai_on, 1040, 17, 72, 32, MINT));
}
