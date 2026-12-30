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

pub const NIGHT:Rgb=Rgb::rgb(16,23,35);
pub const SIDE:Rgb=Rgb::rgb(21,31,47);
pub const PANEL:Rgb=Rgb::rgb(27,39,56);
pub const SELECT:Rgb=Rgb::rgb(23,70,78);
pub const INK:Rgb=Rgb::rgb(234,242,250);
pub const SOFT:Rgb=Rgb::rgb(171,191,210);
pub const MINT:Rgb=Rgb::rgb(110,232,196);
pub const AMBER:Rgb=Rgb::rgb(255,199,114);
pub const RED:Rgb=Rgb::rgb(255,153,151);

pub fn brand(s:&mut Surface<'_>,x:usize,y:usize) {
    band(s,x,y,7,16,MINT);
    band(s,x+10,y,7,7,MINT);
    band(s,x+10,y+10,7,6,MINT);
    draw_text(s,x+26,y+4,"MEOW OS",INK,1);
}
