//! Decoder-to-shell boundary for a single trusted offline console.
//! No port access. The producer supplies Set 1 and three-byte mouse data.
//! Input damage poisons the session until the operator explicitly resets
//! the stream with buttons and modifiers released. No replay on recovery.
#![no_std]
#![forbid(unsafe_code)]
use aios_ps2kbd::{
    Action,Decoder,Key,InputQueue,InputAudit,InputConsumer,InputEvent,MouseButton,
    MouseDecoder,translate,
};
use desktop_apps::notes_client::{CTRL,SHIFT,LEFT,RIGHT,UP,DOWN,HOME,END};
use work_shell::{Input,W,H,ALT};
#[derive(Debug,Clone,Copy)]
pub struct Trace {pub sequence:u64,pub input:Option<Input>}
pub struct Driver {
    keyboard:Decoder, mouse:MouseDecoder, queue:InputQueue, taken:u64, denied:bool,
    dx:i32,dy:i32,observed:bool,pressed:bool, frozen:Option<u64>,
}
impl Driver {
    pub fn new()->Self{
        Self{keyboard:Decoder::new(),mouse:MouseDecoder::new(),queue:InputQueue::new(),
            taken:0,denied:false,dx:0,dy:0,observed:false,pressed:false,frozen:None}
    }
    pub fn audit(&self)->InputAudit{self.queue.audit()}
    pub fn position(&self)->(i32,i32){(self.dx,self.dy)}
    fn enqueue(&mut self,event:InputEvent) {
        let lost=self.queue.dropped();
        self.queue.push(event);
        if lost!=self.queue.dropped() || self.queue.audit().exhausted {self.interrupt();}
    }
    pub fn keyboard(&mut self,byte:u8){
        if self.denied{return;}
        let before=(self.keyboard.malformed(),self.keyboard.spurious_releases(),self.keyboard.prefix_restarts());
        let ev=self.keyboard.push(byte);
        if before!=(self.keyboard.malformed(),self.keyboard.spurious_releases(),self.keyboard.prefix_restarts()){
            self.interrupt();return;
        }
        if let Some(key)=ev{self.enqueue(InputEvent::Key(key));}
    }
    pub fn mouse(&mut self,byte:u8){
        if self.denied{return;}
        let Some(p)=self.mouse.push(byte) else {
            if self.mouse.resync_dropped()!=0 || self.mouse.overflow_dropped()!=0 {self.interrupt();}
            return;
        };
        if p.buttons&!1!=0 {self.interrupt();return;}
        let held=p.buttons&1!=0;
        if p.dx!=0 || p.dy!=0 {self.enqueue(InputEvent::PointerMove{dx:p.dx,dy:p.dy});}
        if self.observed!=held && !self.denied {
            self.observed=held;
            self.enqueue(InputEvent::Button{button:MouseButton::Left,pressed:held});
        }
    }
    pub fn interrupt(&mut self){
        if !self.denied {
            self.denied=true;
            self.frozen=Some(self.queue.audit().issued);
            self.queue.clear();
        }
    }
    pub fn blocked(&self)->bool{self.denied}
    pub fn next(&mut self)->Option<Trace>{
        if self.denied {return self.frozen.take().map(|sequence|Trace{sequence,input:Some(Input::Disconnect)});}
        let item=self.queue.pop_for(InputConsumer::Desktop)?;
        if self.taken.checked_add(1)!=Some(item.sequence){self.interrupt();return self.next();}
        self.taken=item.sequence;
        let input=match item.event {
            InputEvent::Key(k) if k.action==Action::Press=>{
                let mut m=k.mods;
                let mods=u8::from(m.shift)*SHIFT | u8::from(m.ctrl)*CTRL | u8::from(m.alt)*ALT;
                m.ctrl=false;m.alt=false;
                let code=match k.key {
                    Key::Enter | Key::KpEnter=>Some(13),Key::Esc=>Some(27),
                    Key::Tab=>Some(9),Key::Backspace=>Some(8),Key::Delete=>Some(127),
                    Key::Home=>Some(HOME),Key::End=>Some(END),Key::Left=>Some(LEFT),
                    Key::Right=>Some(RIGHT),Key::Up=>Some(UP),Key::Down=>Some(DOWN),
                    other=>translate(other,m).map(|c|u16::from(if mods&(ALT|CTRL)==0{c}else{c.to_ascii_lowercase()})),
                };
                code.map(|c|Input::Press(c,mods))
            }
            InputEvent::PointerMove{dx,dy}=>{
                self.dx=self.dx.saturating_add(dx).clamp(0,W as i32-1);
                self.dy=self.dy.saturating_add(dy).clamp(0,H as i32-1);
                Some(Input::Pointer(self.dx,self.dy,self.pressed))
            }
            InputEvent::Button{button:MouseButton::Left,pressed}=>{
                self.pressed=pressed;
                Some(Input::Pointer(self.dx,self.dy,pressed))
            }
            _=>None,
        };
        Some(Trace{sequence:item.sequence,input})
    }
}
