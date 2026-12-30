//! High contrast, no animation. The same action list backs the keyboard and view.
use super::{Tree,Live,Role};
use alloc::{format,string::String,vec::Vec};
use aios_text_render::glyph_or_fallback;

#[derive(Clone,Copy,Debug,Eq,PartialEq)]
pub enum Scale {Normal,Large,Double}
#[derive(Clone,Copy,Debug,Eq,PartialEq)]
pub struct Size{w:usize,h:usize,cell:usize}
impl Size{
    pub fn new(w:usize,h:usize,scale:Scale)->Option<Self>{
        let cell=match scale{Scale::Normal=>8,Scale::Large=>12,Scale::Double=>16};
        ((360..=2048).contains(&w) && (320..=1536).contains(&h)).then_some(Self{w,h,cell})
    }
    pub fn pixels(self)->usize{self.w*self.h}
}
const INK:u32=0xf5f8ff;
const SOFT:u32=0xc8daf4;
const BASE:u32=0x081321;
const PANEL:u32=0x102039;
const TINT:u32=0x133746;
const ACCENT:u32=0x76f2ce;
const ALERT:u32=0xffd173;

struct Screen<'a>{size:Size,buf:&'a mut [u32]}
impl Screen<'_>{
    fn fill(&mut self,x:usize,y:usize,w:usize,h:usize,c:u32){
        let Size{w:stride,h:height,..}=self.size;
        for row in y.min(height)..(y+h).min(height){
            self.buf[row*stride+x.min(stride)..row*stride+(x+w).min(stride)].fill(c);
        }
    }
    fn line(&mut self,x:usize,y:usize,s:&str,color:u32)->bool{
        let u=self.size.cell;
        if !s.is_ascii() || x+s.len()*u>self.size.w || y+u>self.size.h{return false;}
        for (pos,ch) in s.chars().enumerate(){
            let g=glyph_or_fallback(ch);
            for dy in 0..u{
                let bits=g[dy*8/u];
                let start=(y+dy)*self.size.w+x+pos*u;
                for dx in 0..u{
                    if bits & (1 << (dx*8/u))!=0{self.buf[start+dx]=color;}
                }
            }
        }
        true
    }
}

// Expose the original UTF-8 to the trusted reader. The small visual font uses
// scalar escapes for unsupported cells. Do not let bidi controls reorder UI.
fn lines(t:&Tree,cols:usize)->(Vec<String>,usize){
    let mut list=Vec::new();
    let mut row=String::new();
    let mut caret=0;
    let point=t.selection.map(|v|v.focus_byte);
    for (i,c) in t.value.char_indices().chain(core::iter::once((t.value.len(),'\0'))){
        if Some(i)==point{
            if row.len()==cols{list.push(core::mem::take(&mut row));}
            caret=list.len();row.push('|');
        }
        if i==t.value.len(){break;}
        if c=='\n'{list.push(core::mem::take(&mut row));continue;}
        if c.is_ascii_graphic() || c==' '{
            if row.len()==cols{list.push(core::mem::take(&mut row));}
            row.push(c);
        }else{
            let repr=format!("<U+{:04X}>",c as u32);
            if row.len()+repr.len()>cols{list.push(core::mem::take(&mut row));}
            row.push_str(&repr);
        }
    }
    list.push(row);
    (list,caret)
}

pub(super) fn paint(buf:&mut [u32],size:Size,t:&mut Tree,page:usize)->bool{
    if buf.len()!=size.pixels(){return false;}
    let mut s=Screen{size,buf};
    let Size{w,h,cell:g}=size;
    let cols=w/g;
    let wide=cols>=57;
    let mut ok=true;
    s.buf.fill(BASE);
    s.fill(0,0,w,2*g,PANEL);
    s.fill(g,g/2,g,g,ACCENT);
    s.fill(3*g/2,g/2,g/2,g/2,PANEL);
    ok&=s.line(3*g,g/2,"MEOW OS",INK);
    let zoom=match g{8=>"100%",12=>"150%",_=>"200%"};
    if cols>=35{ok&=s.line(14*g,g/2,"READING VIEW",SOFT);}
    ok&=s.line(w-5*g,g/2,zoom,ACCENT);
    let left=if wide{w-30*g}else{w};
    ok&=s.line(g,3*g,&t.name,INK);
    let tone=if t.live==Live::Alert{ALERT}else{ACCENT};
    if wide{
        let status=if t.modal{"REVIEW"}else{"FOCUS"};
        ok&=s.line(left-9*g,3*g,status,tone);
    }
    ok&=s.line(g,5*g,&t.status,tone);
    let bottom=h-4*g;
    let switch=if wide{bottom-g}else{bottom-5*g};
    let usable=(switch-7*g)/g;
    let count=((usable-1)*2/3).max(1);
    let (text,caret)=lines(t,left/g-4);
    t.pages=text.len().div_ceil(count);
    t.page=if page==usize::MAX{caret/count}else{page.min(t.pages-1)};
    s.fill(g,7*g,left-2*g,switch-7*g,if t.focus==0{TINT}else{PANEL});
    if t.focus==0{s.fill(g,7*g,3,switch-7*g,ACCENT);}
    for (i,v)in text.iter().skip(t.page*count).take(count).enumerate(){
        ok&=s.line(2*g,7*g+g/2+3*g*i/2,v,INK);
    }
    let a=t.focus.saturating_sub(1);
    if wide{
        s.fill(left,2*g,w-left,bottom-2*g,PANEL);
        ok&=s.line(left+g,3*g,"ACTIONS",SOFT);
        let n=(bottom-5*g)/(3*g);
        let first=(a+1).saturating_sub(n);
        for (idx,item) in t.actions.iter().skip(first).take(n).enumerate(){
            let y=5*g+idx*3*g;
            let active=idx+first+1==t.focus;
            if active{s.fill(left,y,w-left,3*g,ACCENT);}
            ok&=s.line(left+g,y+g/4,item.name,if active{BASE}else{INK});
            ok&=s.line(left+g,y+3*g/2,item.shortcut,if active{BASE}else{ACCENT});
        }
    }else if let Some(a)=t.focused(){
        s.fill(g,switch+g/2,w-2*g,4*g,ACCENT);
        ok&=s.line(2*g,switch+g,a.name,BASE);
        ok&=s.line(2*g,switch+3*g,a.shortcut,BASE);
    }else{
        let hint=match t.role{
            Role::Dialog=>"Decision required",
            Role::Composition=>"Enter inserts",
            Role::Editor=>"Shift + arrows",
            Role::Grid=>"Space toggles",
            _=>"Tab for actions",
        };
        ok&=s.line(g,switch+g,hint,INK);
        if t.modal{
            let hint=if t.actions.iter().any(|a|a.requires_chord){"Ctrl Enter confirms"}
                else if t.role==Role::Composition{"Esc cancels text"}else{"Tab to cancel save"};
            ok&=s.line(g,switch+3*g,hint,SOFT);
        }
    }
    s.fill(0,bottom,w,4*g,PANEL);
    let nav=if wide{"Tab   Next action     Shift Tab   Back"}else{"Tab / Shift Tab"};
    ok&=s.line(g,bottom+g/2,nav,INK);
    let action=if t.focused().is_some_and(|a|a.requires_chord){"Ctrl Enter only"}
        else if t.focus!=0{"Enter to choose"}
        else if t.modal{"Esc to return"}else{"Content selected"};
    if t.pages>1{
        let text=if wide{format!("Alt [ ]   Page {}/{}     {action}",t.page+1,t.pages)}
            else{format!("Alt [] {}/{}",t.page+1,t.pages)};
        ok&=s.line(g,bottom+5*g/2,&text,ACCENT);
    }else{ok&=s.line(g,bottom+5*g/2,action,ACCENT);}
    if wide{
        let position=format!("{} / {}",t.focus,t.actions.len());
        ok&=s.line(w-(position.len()+1)*g,bottom+g/2,&position,SOFT);
    }
    ok
}
