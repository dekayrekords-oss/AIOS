//! The app end of the v1 host wire. No server, chooser, compositor or file
//! authority crosses this interface. The caller supplies its negotiated format.
use super::clients::{Endpoint, Error, Receipt};
use super::look::{draw_text, Rgb};
use super::wm::Rect;
use aios_text_render::{PixelFormat, Surface};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    None,
    Close,
    Lost,
    Key(u16, u8),
    Pointer(u16, u16, u8),
}

pub struct Window {
    receipt: Receipt,
    format: PixelFormat,
    lost: u64,
}

impl Window {
    pub fn open(app: &mut Endpoint<'_>, rect: Rect, title: &str, format: PixelFormat) -> Result<Self,Error> {
        if title.is_empty() || title.len() > 64 { return Err(Error::Invalid); }
        // Addresses here are offsets within a synthetic, exclusively borrowed grant.
        const BASE:u64 = 0x10000;
        let mut arena = [0u8;160];
        arena[..2].copy_from_slice(&1u16.to_le_bytes());
        arena[2..4].copy_from_slice(&48u16.to_le_bytes());
        arena[8..12].copy_from_slice(&rect.x.to_le_bytes());
        arena[12..16].copy_from_slice(&rect.y.to_le_bytes());
        arena[16..20].copy_from_slice(&rect.w.to_le_bytes());
        arena[20..24].copy_from_slice(&rect.h.to_le_bytes());
        arena[24..32].copy_from_slice(&(BASE+48).to_le_bytes());
        arena[32..36].copy_from_slice(&(title.len() as u32).to_le_bytes());
        arena[40..48].copy_from_slice(&(BASE+112).to_le_bytes());
        arena[48..48+title.len()].copy_from_slice(title.as_bytes());
        let receipt=app.create(&mut arena,BASE,BASE,48)?;
        Ok(Self { receipt, format, lost:0 })
    }

    pub fn receipt(&self) -> Receipt { self.receipt }

    pub fn resize(&mut self, app:&mut Endpoint<'_>, rect:Rect) -> Result<(),Error> {
        self.receipt=app.resize(self.receipt.window,rect)?;
        Ok(())
    }

    pub fn close(self, app:&mut Endpoint<'_>) -> Result<(),Error> {
        app.destroy(self.receipt.window)
    }

    pub fn event(&mut self, app: &mut Endpoint<'_>) -> Result<Event, Error> {
        let id=self.receipt.input;
        let page=app.snapshot(id)?;
        if page[..4] != [1,0,32,0] { return Err(Error::Invalid); }
        let flags=u16::from_le_bytes([page[4],page[5]]);
        let count=u16::from_le_bytes([page[6],page[7]]) as usize;
        let first=u64::from_le_bytes(page[16..24].try_into().unwrap());
        let dropped=u64::from_le_bytes(page[24..32].try_into().unwrap());
        if flags & 2 != 0 { return Ok(Event::Close); }
        if count == 0 { return Ok(Event::None); }
        if dropped != self.lost || flags & 5 != 1 {
            app.acknowledge(id,first,count)?;
            let gap=dropped!=self.lost;
            self.lost=dropped;
            return Ok(if gap { Event::Lost } else { Event::None });
        }
        app.acknowledge(id,first,1)?;
        let x=u16::from_le_bytes([page[36],page[37]]);
        let y=u16::from_le_bytes([page[38],page[39]]);
        Ok(match page[32] {
            1 if page[33]==1 => Event::Key(x,page[34]),
            2 => Event::Pointer(x,y,page[33]),
            _ => Event::None,
        })
    }

    pub fn paint(&self, app:&mut Endpoint<'_>, draw:impl FnOnce(&mut Surface<'_>)) -> Result<(),Error> {
        let r=self.receipt;
        let pitch=u64::from(r.pitch);
        let mut lease=app.map(r.pixels,pitch,pitch*u64::from(r.area.h))?;
        let size=(r.area.w as usize,r.area.h as usize);
        {
            let mut surface=Surface::new(lease.words(),size.0,size.1,(pitch/4) as usize,self.format)
                .map_err(|_| Error::Invalid)?;
            draw(&mut surface);
        }
        lease.release();
        app.damage(r.window,[0,0,r.area.w.into(),r.area.h.into()])?;
        Ok(())
    }
}

pub fn band(s:&mut Surface<'_>,x:usize,y:usize,w:usize,h:usize,color:Rgb) {
    s.fill_rect(x,y,w,h,color.to_pixel(s.format()));
}

/// The bundled font is ASCII. Show a visible truncation marker, and let
/// pickers display reversible ASCII escapes for names outside the font.
pub fn text(s:&mut Surface<'_>,x:usize,y:usize,width:usize,t:&str,color:Rgb) {
    let cap=width.min(s.width().saturating_sub(x))/8;
    if cap==0 || y.saturating_add(8)>s.height() { return; }
    if t.chars().count()<=cap {
        draw_text(s,x,y,t,color,1);
    } else {
        let boundary=t.char_indices().nth(cap-1).unwrap().0;
        draw_text(s,x,y,&t[..boundary],color,1);
        draw_text(s,x+(cap-1)*8,y,">",color,1);
    }
}

// MEOW OS Dawn Alabaster / Paper / Terracotta / Slate Ink palette.
// Shared semantic slots keep all workspace apps (Files, Notes, Canvas,
// Monitor, Settings) cohesive on warm sunlit paper with WCAG AA+ contrast.
pub const NIGHT: Rgb = Rgb::rgb(251, 249, 245);         // #FBF9F5 Dawn Alabaster paper
pub const SIDE: Rgb = Rgb::rgb(241, 236, 227);          // #F1ECE3 Warm stone chrome/sidebar
pub const PANEL: Rgb = Rgb::rgb(231, 224, 212);         // #E7E0D4 Warm parchment panel/track
pub const SELECT: Rgb = Rgb::rgb(243, 224, 213);        // #F3E0D5 Soft terracotta selection
pub const INK: Rgb = Rgb::rgb(28, 31, 38);              // #1C1F26 Deep slate ink
pub const SOFT: Rgb = Rgb::rgb(81, 77, 70);             // #514D46 Secondary slate-umber text
pub const MINT: Rgb = Rgb::rgb(36, 93, 68);             // #245D44 Alpine sage (OK / ready / saved)
pub const AMBER: Rgb = Rgb::rgb(133, 77, 4);            // #854D04 Warm ochre (warning / dirty)
pub const RED: Rgb = Rgb::rgb(173, 46, 38);             // #AD2E26 Crimson (error / danger)

// Extended MEOW OS surface, border, accent, and state tokens.
pub const ELEVATED: Rgb = Rgb::rgb(255, 254, 251);      // #FFFEFB Elevated crisp paper
pub const RAIL: Rgb = Rgb::rgb(248, 244, 237);          // #F8F4ED Sunlit dock & status rail
pub const BORDER: Rgb = Rgb::rgb(214, 206, 194);        // #D6CEC2 Hairline warm stone border
pub const BORDER_STRONG: Rgb = Rgb::rgb(183, 174, 160); // #B7AEA0 Strong frame & keycap border
pub const RIM: Rgb = Rgb::rgb(255, 255, 255);           // #FFFFFF 1px sunlit rim highlight
pub const MUTED: Rgb = Rgb::rgb(104, 98, 89);           // #686259 Quiet tertiary label
pub const ACCENT: Rgb = Rgb::rgb(184, 74, 39);          // #B84A27 MEOW terracotta accent
pub const ACCENT_TEXT: Rgb = Rgb::rgb(154, 58, 27);     // #9A3A1B High-contrast terracotta text
pub const ACCENT_RING: Rgb = Rgb::rgb(214, 146, 121);   // #D69279 Focus/selection terracotta ring
pub const WARN_SOFT: Rgb = Rgb::rgb(247, 236, 214);     // #F7ECD6 Soft amber warning fill
pub const DANGER_SOFT: Rgb = Rgb::rgb(246, 226, 223);   // #F6E2DF Soft crimson error fill
pub const DANGER_DARK: Rgb = Rgb::rgb(228, 102, 92);    // #E4665C Luminous coral on black fallback
pub const OK_SOFT: Rgb = Rgb::rgb(225, 239, 232);       // #E1EFE8 Soft sage positive fill
pub const DISABLED_BG: Rgb = Rgb::rgb(236, 231, 223);   // #ECE7DF Recessed disabled surface
pub const DISABLED_INK: Rgb = Rgb::rgb(106, 100, 92);   // #6A645C Muted legible disabled ink

/// Blend the second color into the first by a percentage, clamped to 100.
pub const fn mix(a: Rgb, b: Rgb, percent: u8) -> Rgb {
    let den = 100u16;
    let num = if percent > 100 { den } else { percent as u16 };
    let inv = den - num;
    Rgb::rgb(
        ((a.r as u16 * inv + b.r as u16 * num) / den) as u8,
        ((a.g as u16 * inv + b.g as u16 * num) / den) as u8,
        ((a.b as u16 * inv + b.b as u16 * num) / den) as u8,
    )
}

/// 1px rectangular outline.
pub fn frame(s: &mut Surface<'_>, x: usize, y: usize, w: usize, h: usize, border: Rgb) {
    if w == 0 || h == 0 { return; }
    band(s, x, y, w, 1, border);
    if h > 1 { band(s, x, y + h - 1, w, 1, border); }
    if h > 2 {
        band(s, x, y + 1, 1, h - 2, border);
        if w > 1 { band(s, x + w - 1, y + 1, 1, h - 2, border); }
    }
}

/// Softly chamfered 1px-corner paper card (leaves the 4 single corner pixels open).
pub fn card(s: &mut Surface<'_>, x: usize, y: usize, w: usize, h: usize, fill: Rgb, border: Rgb) {
    if w < 3 || h < 3 {
        band(s, x, y, w, h, fill);
        return;
    }
    band(s, x + 1, y + 1, w - 2, h - 2, fill);
    band(s, x + 1, y, w - 2, 1, border);
    band(s, x + 1, y + h - 1, w - 2, 1, border);
    band(s, x, y + 1, 1, h - 2, border);
    band(s, x + w - 1, y + 1, 1, h - 2, border);
}

/// Small 17x16 geometric MEOW cat emblem: slate silhouette, terracotta inner ears
/// and diamond nose, dawn-alabaster eyes.
pub fn cat_logo(s: &mut Surface<'_>, x: usize, y: usize) {
    const CAT_BODY: Rgb = Rgb::rgb(37, 44, 56);
    const CAT_EAR: Rgb = Rgb::rgb(212, 102, 62);
    const BODY: [u32; 16] = [
        0b00100000000000100,
        0b00110000000001100,
        0b01111000000011110,
        0b01111100000111110,
        0b01111111111111110,
        0b01111111111111110,
        0b11111111111111111,
        0b11111111111111111,
        0b11111111111111111,
        0b11111111111111111,
        0b01111111111111110,
        0b01111111111111110,
        0b00111111111111100,
        0b00011111111111000,
        0b00000111111100000,
        0b00000001110000000,
    ];
    let body_px = CAT_BODY.to_pixel(s.format());
    for (dy, &bits) in BODY.iter().enumerate() {
        for dx in 0..17 {
            if bits & (1 << dx) != 0 {
                s.fill_rect(x + dx, y + dy, 1, 1, body_px);
            }
        }
    }
    band(s, x + 3, y + 2, 1, 1, CAT_EAR);
    band(s, x + 13, y + 2, 1, 1, CAT_EAR);
    band(s, x + 3, y + 3, 2, 2, CAT_EAR);
    band(s, x + 12, y + 3, 2, 2, CAT_EAR);
    band(s, x + 4, y + 7, 2, 2, ELEVATED);
    band(s, x + 11, y + 7, 2, 2, ELEVATED);
    band(s, x + 8, y + 10, 1, 3, ACCENT);
    band(s, x + 7, y + 11, 3, 1, ACCENT);
}

pub fn brand(s: &mut Surface<'_>, x: usize, y: usize) {
    cat_logo(s, x, y);
    draw_text(s, x + 23, y + 4, "MEOW", INK, 1);
    draw_text(s, x + 59, y + 4, "OS", ACCENT_TEXT, 1);
}
