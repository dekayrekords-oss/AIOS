//! Swatch. Space opens the trusted picker. The selected bytes set the color.
#![no_std]
use meow_wire::*;
pub fn swatch(input:&[u8])->Option<Packet>{
    let e=Message::read(input).ok()?;
    let (kind,rgb)=match e.kind(){
        OPEN=>(FILL,0x142f43),
        KEY if e.a()==32 && e.b()==0=>(CHOOSE,0),
        KEY if e.a()==27 && e.b()==0=>(EXIT,0),
        SELECTED=>{
            let h=e.body().iter().fold(17u32,|a,&b|a.wrapping_mul(33)^u32::from(b));
            (FILL,(h&0x007f7f7f)|0x00404040)
        }
        CANCEL|KEY|LOST|POINT=>(WAIT,0),
        _=>return None,
    };
    Some(e.answer(kind,rgb))
}
