//! Trusted offline work profile. The launcher lists exactly the five
//! clients this profile can start. The boot session owns its own routes.
//! No device I/O, command execution or model write path.
#![no_std]
extern crate alloc;
#[path="work_controls.rs"]
mod policy;
#[path="work_gauges.rs"]
pub mod gauges;
pub use policy::{Health,Permit,Sample,Verdict};
#[path="work_access.rs"]
pub mod access;
#[path="sketch_document.rs"]
mod drawing;
use drawing::{Document,Choice as DrawingChoice};
use policy::Controls;
use alloc::{format,vec::Vec};
use aios_text_render::{PixelFormat,Surface};
use aios_vfs::selected::{Channel,Grant,Right};
use desktop_apps::{
    app_surface::{
        Window,Event,band,brand,card,frame,mix,text,
        INK,SOFT,MUTED,MINT,AMBER,RED,SELECT,SIDE,NIGHT,
        ELEVATED,RAIL,BORDER,BORDER_STRONG,RIM,
        ACCENT,ACCENT_TEXT,ACCENT_RING,
        WARN_SOFT,DANGER_SOFT,DANGER_DARK,OK_SOFT,
        DISABLED_BG,DISABLED_INK,
    },
    clients::{Server,Receipt,Principal,Error,MAX_BYTES},
    files_client::{Files,Place,Intent as Pick},
    look::{Look,Rgb},
    notes_client::{Home,Editor,Notes,Issue,Intent as Note,Destination,CTRL,LEFT,RIGHT,UP,DOWN},
    wm::{Rect,PixelAllocator,ScreenInfo,client_rect},
};
#[cfg(not(feature = "startup"))]
pub const W:usize=1120;
#[cfg(not(feature = "startup"))]
pub const H:usize=700;
#[cfg(feature = "startup")]
pub const W:usize=1280;
#[cfg(feature = "startup")]
pub const H:usize=800;
pub const ALT:u8=4;
const FORMAT:PixelFormat=PixelFormat::GOP_BGR;
const LAUNCH:usize=144;
const TILE:usize=178;
const INSET:usize=6;

pub trait Cabinet:Home {
    fn directory(&mut self,list:Grant)->Result<Place<'_>,Issue>;
    fn drawing_target(&mut self,_grant:Grant)->Result<alloc::string::String,Issue>{Err(Issue::Owner)}
}
#[derive(Debug,Clone,Copy,Eq,PartialEq)]
#[repr(usize)]
pub enum App {Files,Notes,Canvas,Monitor,Settings}
pub const APPS:[App;5]=[App::Files,App::Notes,App::Canvas,App::Monitor,App::Settings];
impl App {
    pub fn title(self)->&'static str {["Files","Notes","Canvas","Monitor","Settings"][self as usize]}
    pub fn frame(self)->Rect {
        match self {
            Self::Files=>Rect::new(24,86,704,458),
            Self::Notes=>Rect::new(204,158,744,478),
            Self::Canvas=>Rect::new(548,92,538,412),
            Self::Monitor=>Rect::new(410,166,670,460),
            Self::Settings=>Rect::new(192,136,652,418),
        }
    }
    pub fn client(self)->Rect {client_rect(self.frame())}
}
#[derive(Clone,Copy,Debug,Eq,PartialEq)]
pub enum Input {
    Press(u16,u8), Pointer(i32,i32,bool), Disconnect,
}
#[derive(Debug,PartialEq,Eq)]
pub enum Effect {
    Shell, Open(App), Closed(App), Hidden(App), Focus(App), Received(App),
    Access(Pick), Destination(Destination), Keep, Policy(Verdict), Unhandled,
}
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub enum Fault {Surface(Error),Service(Issue),Missing,Busy,Conflict,Clock,Transfer}
impl From<Error> for Fault {fn from(e:Error)->Self{Self::Surface(e)}}
impl From<Issue> for Fault {fn from(e:Issue)->Self{Self::Service(e)}}
type Answer<T>=Result<T,Fault>;

#[derive(Clone,Copy,Debug,Eq,PartialEq)]
pub enum LaunchState {Closed,Active,Open,Hidden}
#[derive(Clone,Copy,Debug,Eq,PartialEq)]
pub struct Item {pub app:App,pub state:LaunchState,pub dirty:bool}
#[derive(Default,Clone,Copy,Debug,Eq,PartialEq)]
pub struct Count {pub submitted:u64,pub shell:u64,pub delivered:[u64;5],pub refused:u64}
#[derive(Debug,Clone,Copy,Eq,PartialEq)]
enum Target {Tab(App),Hide,Close,Button(usize),Client(App,u64),Empty}
enum Body {Directory(Files),Text(Notes),Tool(Window)}
impl Body {fn receipt(&self)->Receipt { match self{
    Self::Directory(f)=>f.receipt(),Self::Text(n)=>n.receipt(),Self::Tool(w)=>w.receipt()}}}
struct Slot {body:Body, owner:Principal}
struct Sketch {x:usize,y:usize,pixels:[u64;32],previous:Option<(usize,usize)>,doc:Document}
impl Sketch {
    fn fresh()->Self {Self{x:16,y:12,pixels:[0;32],previous:None,doc:Document::empty()}}
    fn segment(&mut self,x:usize,y:usize){
        let (a,b)=self.previous.unwrap_or((x,y));
        let n=x.abs_diff(a).max(y.abs_diff(b)).max(1);
        for i in 0..=n {
            let col=(a*(n-i)+x*i)/n;
            let row=(b*(n-i)+y*i)/n;
            self.pixels[row]|=1<<col;
        }
        self.x=x;self.y=y;self.previous=Some((x,y));
    }
    fn update(&mut self,e:Event){
        match e {
            Event::Pointer(x,y,1) if (12..524).contains(&x) && (62..318).contains(&y)=>
                self.segment((x as usize-12)/8,(y as usize-62)/8),
            Event::Key(key,0)=>{
                self.previous=None;
                match key{
                    LEFT=>self.x=self.x.saturating_sub(1), RIGHT=>self.x=(self.x+1).min(63),
                    UP=>self.y=self.y.saturating_sub(1), DOWN=>self.y=(self.y+1).min(31),
                    32=>self.pixels[self.y]^=1<<self.x,
                    _=>{}
                }
            }
            _=>self.previous=None,
        }
    }
    fn draw(&self,s:&mut Surface<'_>,portable:bool){
        s.clear(NIGHT.to_pixel(s.format()));
        if !portable{
            band(s,0,0,s.width(),48,RAIL);
            band(s,0,48,s.width(),1,BORDER);
            text(s,14,20,64,"CANVAS",ACCENT_TEXT);
            text(s,78,20,428,"/   Scratch pad (temporary marks)",SOFT);
        }
        frame(s,11,61,514,258,BORDER_STRONG);
        band(s,12,62,512,256,ELEVATED);
        for (i,&row) in self.pixels.iter().enumerate(){
            let mut active=row;
            while active!=0{
                let j=active.trailing_zeros()as usize;
                band(s,12+j*8,62+i*8,8,8,INK);
                active&=active-1;
            }
        }
        band(s,14+self.x*8,64+self.y*8,4,4,ACCENT);
        if portable {self.doc.draw(s,&self.pixels);}
        else {
            band(s,0,334,s.width(),s.height().saturating_sub(334),RAIL);
            band(s,0,334,s.width(),1,BORDER);
            text(s,14,348,502,"Drag or use arrows and Space. Closing clears this sketch.",SOFT);
        }
    }
}

pub struct Desk {
    server:Server, room:Channel, list:Grant, entries:[Option<Slot>;5], order:Vec<App>,
    watched:Option<aios_vfs::selected::Folder>,
    drawings:bool,
    mounted:bool,
    board:Option<gauges::Board>,
    panel:Controls, canvas:Sketch, last:Count, down:bool, held:Target,
    picker:Option<Destination>, note_ready:bool, message:Option<Fault>, back:Vec<u32>,
    image:Vec<u32>, painted:bool, charge:usize,
}
fn page()->Answer<Vec<u32>>{
    let mut v=Vec::new();
    v.try_reserve_exact(W*H).map_err(|_|Error::Exhausted)?;
    v.resize(W*H,0); Ok(v)
}
impl Desk {
    pub fn new(home:&impl Cabinet,list:Grant,alloc:&'static dyn PixelAllocator,quota:usize)->Answer<Self>{
        Self::with_backing(home,list,alloc,quota,false)
    }
    pub fn with_backing(home:&impl Cabinet,list:Grant,alloc:&'static dyn PixelAllocator,
                        quota:usize,mounted:bool)->Answer<Self>{
        let room=home.identity()?;
        if !(1..=MAX_BYTES).contains(&quota){return Err(Error::Invalid.into());}
        let mut server=Server::new(ScreenInfo::new(W,H,FORMAT),alloc)?;
        server.set_appearance(Look::DEFAULT.wm_theme(),Look::DEFAULT.wm_wallpaper());
        Ok(Self{server,room,list,
            watched:None,
            entries:core::array::from_fn(|_|None),order:Vec::with_capacity(5),
            drawings:false,
            board:None,mounted,
            panel:Controls::new(),canvas:Sketch::fresh(),last:Count::default(),
            held:Target::Empty,down:false,picker:None,note_ready:false,message:None,back:page()?,
            image:page()?,painted:false,charge:quota})
    }
    pub fn observe(&mut self,now:u64,reading:Option<gauges::Reading>)->bool {
        if self.focus()!=Some(App::Monitor) || self.modal() || self.down || (!cfg!(feature="startup") && self.local()) ||
            self.metrics().is_some() || now<self.panel.observed_at(){return false;}
        if self.board.is_some_and(|b|now<b.stamp()){return false;}
        self.board=Some(gauges::Board::new(now,reading));
        true
    }
    pub fn observed(&self)->Option<gauges::View>{
        self.board.map(|b|b.view(self.panel.observed_at()))
    }
    pub fn refresh(&mut self,now:u64,data:&[u8])->bool {
        if !cfg!(feature="startup") || !data.starts_with(b"AIP1") {self.board=None;}
        let ok=self.panel.offer(now,data);
        if (!ok || self.panel.health()!=Health::Ready) && matches!(self.held,Target::Button(_)){self.cancel_press();}
        ok
    }
    pub fn health(&self)->Health {self.panel.health()}
    pub fn metrics(&self)->Option<Sample>{self.panel.sample()}
    pub fn issue(&mut self,h:&impl Cabinet,now:u64)->Option<Permit>{
        if self.owner(h).is_err() || !self.panel.tick(now) {return None;}
        self.panel.request()
    }
    pub fn valid(&mut self,h:&impl Cabinet,now:u64,p:&Permit)->bool {self.owner(h).is_ok()&&self.panel.tick(now)&&self.panel.current(p)}
    pub fn local(&self)->bool {self.panel.enabled()}
    pub fn awaiting(&self)->bool {self.panel.modal()}
    pub fn notice(&self)->Option<Fault>{self.message}
    pub fn counts(&self)->Count {self.last}
    pub fn marks(&self)->[u64;32]{self.canvas.pixels}
    pub fn focus(&self)->Option<App>{self.order.last().copied()}
    fn entry(&self,a:App)->Answer<&Slot>{self.entries[a as usize].as_ref().ok_or(Fault::Missing)}
    pub fn receipt(&self,a:App)->Option<Receipt>{self.entry(a).ok().map(|e|e.body.receipt())}
    pub fn editor(&self)->Option<&Editor>{
        match &self.entry(App::Notes).ok()?.body {Body::Text(n)=>Some(n.editor()),_=>None}
    }
    pub fn files(&self)->Option<&Files>{
        match &self.entry(App::Files).ok()?.body {Body::Directory(f)=>Some(f),_=>None}
    }
    pub fn tile(&self,a:App)->Item {
        Item{app:a,state:if self.entry(a).is_err(){LaunchState::Closed}
            else if self.focus()==Some(a){LaunchState::Active}
            else if self.order.contains(&a){LaunchState::Open}else{LaunchState::Hidden},
            dirty: match a{
                App::Notes=>self.editor().is_some_and(|e|e.dirty()),
                App::Canvas=>self.drawings && self.canvas.doc.dirty(&self.canvas.pixels),
                _=>false,
            }}
    }
    pub fn resources(&self)->Answer<(usize,usize)>{
        let mut used=0;let mut count=0;
        for slot in self.entries.iter().flatten(){
            used+=self.server.used(slot.owner)?;count+=1;
        }
        Ok((count,used))
    }
    pub fn verify_focus(&mut self)->Answer<()>{
        for a in APPS {
            if let Ok(slot)=self.entry(a){
                let (r,o)=(slot.body.receipt(),slot.owner);
                let page=self.server.endpoint(o)?.snapshot(r.input)?;
                let expected=match self.tile(a).state {
                    LaunchState::Active=>1,LaunchState::Hidden=>4,_=>0,
                };
                if page[4]!=expected || page[6..8]!=[0,0] || page[24..32]!=[0;8] {
                    return Err(Fault::Conflict);
                }
            }
        }
        Ok(())
    }
    fn authenticate(&self,h:&impl Cabinet)->Answer<()>{
        if h.identity()?!=self.room {return Err(Issue::Owner.into());}
        Ok(())
    }
    fn owner(&mut self,h:&impl Cabinet)->Answer<()>{
        if let Err(e)=self.authenticate(h){
            self.canvas.doc.cancel();
            self.panel.stop();self.note_ready=false;self.painted=false;
            self.down=false;self.cancel_press();self.message=Some(e);return Err(e);
        }
        Ok(())
    }
    fn text_modal(&self)->bool{
        matches!(self.entry(App::Notes),Ok(Slot{body:Body::Text(n),..}) if n.confirming())
    }
    pub fn modal(&self)->bool{self.panel.modal() || self.picker.is_some() || self.text_modal() || self.canvas.doc.choosing()}
    fn cancel_press(&mut self){self.held=Target::Empty;self.canvas.previous=None;}
    fn front(&mut self,a:App){
        self.order.retain(|v|*v!=a);self.order.push(a);self.cancel_press();self.painted=false;
    }
    fn launch(&mut self,a:App,h:&mut impl Cabinet,read:Option<Grant>)->Answer<Effect>{
        if self.modal(){return Err(Fault::Busy);}
        if matches!(a,App::Files|App::Notes){self.authenticate(h)?;}
        if let Ok(s)=self.entry(a){
            if read.is_some(){return Err(Fault::Conflict);}
            let (owner,id)=(s.owner,s.body.receipt().window);
            let mut e=self.server.endpoint(owner)?;
            e.restore(id)?;
            e.activate(id)?;
            self.front(a);
            return Ok(Effect::Focus(a));
        }
        let editor=if a==App::Notes {
            Some(match Editor::open(h,read) {
                Err(Issue::Recovery) if read.is_none()=>Editor::recover(h)?,v=>v?,
            })
        }else{None};
        let owner=self.server.grant(101+a as u64,true,self.charge)?;
        let mut e=self.server.endpoint(owner)?;
        let opened=match a {
            App::Files=>Files::open(&mut e,a.frame(),FORMAT).map(Body::Directory),
            App::Notes=>Notes::open(&mut e,a.frame(),FORMAT,editor.unwrap()).map(Body::Text),
            _=>Window::open(&mut e,a.frame(),a.title(),FORMAT).map(Body::Tool),
        };
        let body=match opened{Ok(b)=>b,Err(e)=>{self.server.disconnect(owner)?;return Err(e.into());}};
        if a==App::Canvas {self.canvas=Sketch::fresh();}
        self.entries[a as usize]=Some(Slot{owner,body});
        self.front(a);Ok(Effect::Open(a))
    }
    /// Pin a verified directory for opt-in refresh after a trusted save.
    pub fn watch_directory(&mut self,h:&mut impl Cabinet)->Answer<()>{
        self.authenticate(h)?;
        if self.watched.is_some() || self.down || self.modal(){return Err(Fault::Busy);}
        let mut p=h.directory(self.list)?;
        if p.list!=self.list{return Err(Fault::Conflict);}
        self.watched=Some(p.service.folder(self.list).map_err(Issue::from)?);
        Ok(())
    }
    /// Retire the old view only for a new List grant on the same object.
    /// The trusted caller must revoke the displaced token after success.
    pub fn renew_directory(&mut self,h:&mut impl Cabinet,old:Grant,next:Grant)->Answer<()>{
        self.authenticate(h)?;
        if self.down || self.modal(){return Err(Fault::Busy);}
        let known=self.watched.as_ref().ok_or(Fault::Conflict)?;
        if self.list!=old || old==next{return Err(Fault::Conflict);}
        let mut p=h.directory(next)?;
        if p.list!=next{return Err(Fault::Conflict);}
        let current=p.service.folder(next).map_err(Issue::from)?;
        if current.volume!=known.volume || current.name!=known.name ||
            current.read_only!=known.read_only || current.version==known.version ||
            !current.version.same_object(known.version){return Err(Fault::Conflict);}
        if let Some(Slot{body:Body::Directory(f),..})=&mut self.entries[App::Files as usize]{
            if f.location().is_some(){
                f.visit(&mut [p],0,||false).map_err(Issue::from)?;
            }
        }
        self.list=next;
        self.watched=Some(current);
        self.painted=false;
        Ok(())
    }
    /// Clear only the notice associated with this exact selection. Dismissal
    /// never opens an application and never creates a capability.
    pub fn dismiss_choice(&mut self,h:&impl Cabinet,p:&Pick)->Answer<()>{
        self.authenticate(h)?;
        if self.modal() || self.focus()!=Some(App::Files){return Err(Fault::Busy);}
        let Pick::Choose{list,item,place:0,..}=p else{return Err(Fault::Conflict);};
        if *list!=self.list{return Err(Fault::Conflict);}
        let Some(Slot{body:Body::Directory(f),..})=&mut self.entries[App::Files as usize]
            else{return Err(Fault::Missing);};
        if f.selected()!=Some(item){return Err(Fault::Conflict);}
        f.accepted(item);
        Ok(())
    }
    /// The trusted file chooser returns only a new, independently approved
    /// read grant. Recheck the exact row, not just the file name.
    pub fn open_choice(&mut self,h:&mut impl Cabinet,p:&Pick,grant:Grant)->Answer<Effect>{
        self.authenticate(h)?;
        if self.modal() || self.focus()!=Some(App::Files) {return Err(Fault::Busy);}
        let Pick::Choose{list,item,right:Right::Read,place:0}=p else{return Err(Fault::Conflict);};
        if *list!=self.list || self.files().and_then(Files::selected)!=Some(item) {return Err(Fault::Conflict);}
        let (f,bytes)=h.read(grant)?;
        if f.name!=item.name || f.revision!=item.revision{return Err(Fault::Conflict);}
        let result=if self.drawings && f.name.ends_with(".pbm"){
            if self.down || self.entry(App::Canvas).is_ok(){return Err(Fault::Busy);}
            if f.revision.bytes!=bytes.len(){return Err(Issue::Changed.into());}
            let pad=drawing::decode(&f.name,&bytes)?;
            let opened=self.launch(App::Canvas,h,Some(grant))?;
            self.canvas=pad;
            opened
        }else{self.launch(App::Notes,h,Some(grant))?};
        if let Some(Slot{body:Body::Directory(f),..})=&mut self.entries[App::Files as usize] {
            f.accepted(item);
        }
        Ok(result)
    }
    pub fn finish(&mut self,h:&mut impl Cabinet,grant:Option<Grant>)->Answer<()>{
        self.owner(h)?;
        if self.canvas.doc.choosing(){
            let result=self.drawing_pick(h,grant);
            self.message=result.err();
            return result;
        }
        if self.focus()!=Some(App::Notes)||self.picker.take().is_none(){return Err(Fault::Conflict);}
        let Some(Slot{body:Body::Text(n),..})=&mut self.entries[App::Notes as usize] else{return Err(Fault::Missing);};
        self.painted=false;
        let result=n.finish(h,grant).map_err(Fault::from);
        self.message=result.err();
        result
    }
    fn hide(&mut self)->Answer<Effect>{
        let a=self.focus().ok_or(Fault::Missing)?;
        let slot=self.entry(a)?;
        let (owner,id)=(slot.owner,slot.body.receipt().window);
        self.server.endpoint(owner)?.hide(id)?;
        self.order.pop();
        self.cancel_press();
        self.painted=false;
        Ok(Effect::Hidden(a))
    }
    fn retire(&mut self,a:App)->Answer<Effect>{
        let owner=self.entry(a)?.owner;
        self.server.disconnect(owner)?;
        self.entries[a as usize]=None;
        self.order.retain(|&x|x!=a);
        self.cancel_press();
        if a==App::Canvas{self.canvas=Sketch::fresh();}
        self.painted=false;
        Ok(Effect::Closed(a))
    }
    fn close(&mut self,h:&mut impl Cabinet)->Answer<Effect>{
        let a=self.focus().ok_or(Fault::Missing)?;
        if a==App::Canvas && self.drawings && self.canvas.doc.dirty(&self.canvas.pixels) {
            self.canvas.doc.choice=DrawingChoice::Discard;
            self.cancel_press();
            self.painted=false;
            return Ok(Effect::Keep);
        }
        if a==App::Notes {self.deliver(a,h,Event::Key(b'w'.into(),CTRL))}
        else {self.retire(a)}
    }
    fn deliver(&mut self,a:App,h:&mut impl Cabinet,event:Event)->Answer<Effect>{
        if self.focus()!=Some(a){return Err(Fault::Conflict);}
        if matches!(a,App::Notes|App::Files){self.authenticate(h)?;}
        let slot=self.entries[a as usize].as_mut().ok_or(Fault::Missing)?;
        let window=slot.body.receipt().window;
        let place=if a==App::Files{Some(h.directory(self.list)?)}else{None};
        match event {
            Event::Key(code,m)=>self.server.key(code,true,m)?,
            Event::Pointer(x,y,b)=>self.server.pointer(window,x,y,b)?,
            _=>return Err(Fault::Conflict),
        }
        self.last.delivered[a as usize]+=1;
        let mut ep=self.server.endpoint(slot.owner)?;
        match &mut slot.body{
            Body::Directory(f)=> {
                let intent=f.step(&mut ep,&mut[place.unwrap()])?;
                match intent {
                    Pick::Close=>return self.retire(a),
                    Pick::Choose{..}=>return Ok(Effect::Access(intent)),
                    _=>{}
                }
            }
            Body::Text(n)=>{
                drop(place);
                self.note_ready=false;
                match n.step(&mut ep,h)?{
                    Note::Closed=>return self.retire(a),
                    Note::Choose(dest)=>{self.picker=Some(dest);return Ok(Effect::Destination(dest));}
                    Note::Confirm=>self.painted=false,
                    Note::Report(issue)=>self.message=Some(issue.into()),
                    Note::None=>{}
                }
            }
            Body::Tool(w)=>{
                let e=w.event(&mut ep)?;
                if e!=event{return Err(Fault::Conflict);}
                if a==App::Canvas {self.canvas.update(e);}
                if a==App::Settings && e==Event::Key(13,0) {
                    self.painted=false;
                    return Ok(Effect::Policy(self.panel.ask()));
                }
            }
        }
        Ok(Effect::Received(a))
    }
    fn key(&mut self,h:&mut impl Cabinet,code:u16,mods:u8)->Answer<Effect>{
        if self.down {return Err(Fault::Busy);}
        if self.canvas.doc.choosing(){return self.drawing_confirm(h,code,mods);}
        if self.panel.modal() {
            if self.focus()!=Some(App::Settings){self.panel.cancel();return Err(Fault::Conflict);}
            self.painted=false;
            return Ok(Effect::Policy(if (code,mods)==(13,CTRL) {self.panel.confirm()}else{self.panel.cancel()}));
        }
        if self.picker.is_some(){
            if code==27 && mods==0 {
                if let Err(e)=self.finish(h,None) {if e!=Fault::Service(Issue::Cancelled){return Err(e);}}
                return Ok(Effect::Keep);
            }
            return Err(Fault::Busy);
        }
        if self.text_modal(){
            if (code,mods)!=(27,0) && !self.note_ready{return Err(Fault::Busy);}
            return self.deliver(App::Notes,h,Event::Key(code,mods));
        }
        if mods==ALT {
            if (49..=53).contains(&code){return self.launch(APPS[code as usize-49],h,None);}
            if code==u16::from(b'm') {return self.hide();}
            if code==9 && self.order.len()>1{return self.launch(self.order[0],h,None);}
            return Ok(Effect::Unhandled);
        }
        if mods==CTRL && code==u16::from(b'w'){return self.close(h);}
        let Some(a)=self.focus()else{return Ok(Effect::Unhandled);};
        if self.drawings && a==App::Canvas && (code,mods)==(115,CTRL) {
            self.cancel_press();
            self.canvas.doc.choice=DrawingChoice::Waiting;
            self.painted=false;
            return Ok(Effect::Destination(Destination::Create));
        }
        self.deliver(a,h,Event::Key(code,mods))
    }
    fn target(&self,x:i32,y:i32)->Target{
        if !(0..W as i32).contains(&x)||!(0..H as i32).contains(&y){return Target::Empty;}
        if self.text_modal()||self.picker.is_some()||self.canvas.doc.choosing(){return Target::Empty;}
        let u=x as usize;
        if !self.panel.modal(){
            if (9..57).contains(&y) && (LAUNCH..LAUNCH+TILE*5).contains(&u)
                && (u-LAUNCH)%TILE<TILE-INSET {return Target::Tab(APPS[(u-LAUNCH)/TILE]);}
            if y>=H as i32-40 && y<H as i32-6 && self.focus().is_some(){
                if (810..950).contains(&u){return Target::Hide;}
                if (958..1104).contains(&u){return Target::Close;}
            }
        }
        for &a in self.order.iter().rev(){
            if !a.frame().contains(x,y){continue;}
            let r=a.client();
            if a==App::Settings && self.focus()==Some(a) {
                let (i,j)=(x-r.x,y-r.y);
                if self.panel.modal(){
                    if (234..288).contains(&j) && (26..281).contains(&i){return Target::Button(0);}
                    if (234..288).contains(&j) && (310..606).contains(&i) && self.panel.visible(){return Target::Button(1);}
                } else if (218..276).contains(&j) && (26..474).contains(&i){return Target::Button(2);}
            }
            if self.panel.modal(){return Target::Empty;}
            return Target::Client(a,self.receipt(a).unwrap().window);
        }
        Target::Empty
    }
    fn dispatch_pointer(&mut self,h:&mut impl Cabinet,x:i32,y:i32,down:bool)->Answer<Effect>{
        let rising=!self.down && down;
        let falling=self.down && !down;
        self.down=down;
        if rising {
            if !self.painted {self.held=Target::Empty;return Err(Fault::Busy);}
            let hit=self.target(x,y);
            if let Target::Client(a,_)=hit {
                let change=self.focus()!=Some(a);
                if change {self.launch(a,h,None)?;}
                // A press that raises a background panel cannot press a control.
                if !a.client().contains(x,y) || a==App::Settings || a==App::Monitor {
                    self.held=Target::Empty;
                    return Ok(if change{Effect::Focus(a)}else{Effect::Shell});
                }
            }
            self.held=hit;
        }
        if !down && !falling {return Ok(Effect::Shell);}
        let captured=self.held;
        if falling {self.held=Target::Empty;}
        if let Target::Client(a,window)=captured{
            if self.receipt(a).map(|r|r.window)!=Some(window)||self.focus()!=Some(a){
                self.cancel_press();return Err(Fault::Conflict);
            }
            let r=a.client();
            let clip=|k:i32,l:i32,n:u32|k.saturating_sub(l).clamp(0,n as i32-1)as u16;
            let (u,v)=(clip(x,r.x,r.w),clip(y,r.y,r.h));
            return self.deliver(a,h,Event::Pointer(u,v,u8::from(down)));
        }
        if falling && captured==self.target(x,y){
            match captured {
                Target::Tab(a)=>return self.launch(a,h,None),
                Target::Hide=>return self.hide(), Target::Close=>return self.close(h),
                Target::Button(i)=>{
                    self.painted=false;
                    return Ok(Effect::Policy(match i {
                        1=>self.panel.confirm(),2=>self.panel.ask(),_=>self.panel.cancel(),
                    }));
                }
                _=>{}
            }
        }
        Ok(Effect::Shell)
    }
    pub fn input(&mut self,h:&mut impl Cabinet,now:u64,ev:Input)->Answer<Effect>{
        self.last.submitted=self.last.submitted.checked_add(1).ok_or(Fault::Conflict)?;
        self.message=None;
        let was=self.panel.modal();
        let before=self.last.delivered;
        let res=if let Err(e)=self.owner(h){Err(e)} else if !self.panel.tick(now){
            self.canvas.doc.cancel();self.painted=false;
            self.cancel_press();Err(Fault::Clock)
        } else if was && !self.panel.modal(){
            self.cancel_press();self.down=false;self.painted=false;Err(Fault::Busy)
        } else {
            match ev{
                Input::Press(c,m)=>self.key(h,c,m),
                Input::Pointer(x,y,b)=>self.dispatch_pointer(h,x,y,b),
                Input::Disconnect=>{
                    self.canvas.doc.cancel();
                    if self.panel.modal(){self.panel.cancel();}
                    self.painted=false;
                    let held=core::mem::replace(&mut self.held,Target::Empty);
                    self.down=false;self.canvas.previous=None;
                    if self.text_modal(){
                        self.note_ready=false;
                        self.deliver(App::Notes,h,Event::Key(27,0))
                    }else if self.picker.is_some(){
                        match self.finish(h,None){
                            Err(Fault::Service(Issue::Cancelled))=>Ok(Effect::Keep),
                            Err(e)=>Err(e),
                            Ok(())=>Err(Fault::Conflict),
                        }
                    }else if let Target::Client(App::Files,_)=held{self.deliver(App::Files,h,Event::Pointer(0,0,0))}
                    else{Ok(Effect::Shell)}
                }
            }
        };
        if let Err(f)=&res {self.message=Some(*f);}
        if self.last.delivered==before{
            if res.is_err(){self.last.refused+=1;}else{self.last.shell+=1;}
        }
        res
    }

    fn invalidate(&mut self){
        self.painted=false;
        self.panel.presented(false);
        self.note_ready=false;
    }
    fn paint_clients(&mut self,h:&mut impl Cabinet)->Answer<()>{
        for &a in &self.order{
            let e=self.entries[a as usize].as_mut().ok_or(Fault::Missing)?;
            let mut app=self.server.endpoint(e.owner)?;
            match &mut e.body {
                Body::Directory(f)=>f.paint_backing(&mut app,&mut[h.directory(self.list)?],self.mounted)?,
                Body::Text(n)=>n.paint(&mut app)?,
                Body::Tool(w)=>w.paint(&mut app,|s|match a{
                    App::Canvas=>self.canvas.draw(s,self.drawings),
                    App::Monitor=>if let Some(b)=self.board{
                        b.draw(s,self.panel.observed_at(),self.mounted);
                    }else{self.panel.monitor(s)},
                    _=>self.panel.settings(s),
                })?,
            }
        }
        Ok(())
    }
    /// The transfer closure must copy the complete frame. Failed delivery
    /// always disarms a pending privileged or destructive action.
    pub fn present(&mut self,h:&mut impl Cabinet,now:u64,send:impl FnOnce(&[u32])->usize)->Answer<()>{
        self.present_view(h,now,|_,pixels|send(pixels))
    }
    fn present_view(&mut self,h:&mut impl Cabinet,now:u64,
                    send:impl FnOnce(Option<&Self>,&[u32])->usize)->Answer<()>{
        self.invalidate();
        let check=self.owner(h).and_then(|()|if self.panel.tick(now){Ok(())}else{Err(Fault::Clock)})
            .and_then(|()|self.paint_clients(h));
        if let Err(e)=check{
            self.message=Some(e);self.cancel_press();
            self.image.fill(0);
            let mut s=Surface::new(&mut self.image,W,H,W,FORMAT).map_err(|_|Fault::Transfer)?;
            text(&mut s,48,82,900,"Workspace unavailable. Reopen your session to continue.",DANGER_DARK);
            if send(None,&self.image)!=self.image.len(){return Err(Fault::Transfer);}
            return Err(e);
        }
        self.server.present(|damage,words,_|{
            self.back.copy_from_slice(words);
            damage.pixels
        });
        self.image.copy_from_slice(&self.back);
        let items=APPS.map(|a|self.tile(a));
        let active=self.focus();
        let modal=self.modal();
        let mut s=Surface::new(&mut self.image,W,H,W,FORMAT).map_err(|_|Fault::Transfer)?;
        bar(&mut s,items,active,self.message,modal,self.picker.is_some(),self.panel.enabled(),self.mounted);
        if send(Some(self),&self.image)!=self.image.len(){
            self.cancel_press();self.message=Some(Fault::Transfer);return Err(Fault::Transfer);
        }
        if self.message==Some(Fault::Transfer){self.message=None;}
        self.panel.presented(active==Some(App::Settings));
        if active==Some(App::Notes) {
            if let Some(Slot{owner,body:Body::Text(n)})=&mut self.entries[App::Notes as usize] {
                self.note_ready=n.presented(&mut self.server.endpoint(*owner)?)? || n.confirming();
            }
        }
        self.painted=true;
        Ok(())
    }
}

fn app_icon(s:&mut Surface<'_>,app:App,x:usize,y:usize,disabled:bool){
    let tint=|c:Rgb|if disabled{mix(c,DISABLED_BG,55)}else{c};
    match app {
        App::Files=>{
            let back=tint(Rgb::rgb(184,107,53));
            let front=tint(Rgb::rgb(223,145,78));
            let lip=tint(Rgb::rgb(247,196,136));
            let clasp=tint(Rgb::rgb(138,76,33));
            let sheet=tint(ELEVATED);
            band(s,x+2,y+4,8,3,back);
            band(s,x+2,y+6,20,14,back);
            band(s,x+5,y+7,14,4,sheet);
            band(s,x+2,y+10,20,10,front);
            band(s,x+3,y+10,18,2,lip);
            band(s,x+8,y+14,8,2,clasp);
            band(s,x+3,y+20,18,1,clasp);
        }
        App::Notes=>{
            let paper=tint(ELEVATED);
            let edge=tint(BORDER_STRONG);
            let head=tint(ACCENT);
            card(s,x+3,y+2,18,20,paper,edge);
            band(s,x+4,y+3,16,4,head);
            band(s,x+6,y+10,10,2,tint(INK));
            band(s,x+6,y+14,11,1,tint(SOFT));
            band(s,x+6,y+17,7,1,tint(MUTED));
            band(s,x+15,y+17,2,2,head);
            band(s,x+17,y+15,2,2,head);
            band(s,x+14,y+19,1,1,head);
        }
        App::Canvas=>{
            let outer=tint(Rgb::rgb(56,70,91));
            let paper=tint(NIGHT);
            let stroke=tint(ACCENT);
            let sage=tint(MINT);
            let sun=tint(Rgb::rgb(224,148,72));
            card(s,x+1,y+2,22,19,paper,outer);
            frame(s,x+2,y+3,20,17,outer);
            band(s,x+5,y+6,3,3,sun);
            band(s,x+5,y+14,3,2,stroke);
            band(s,x+7,y+12,3,2,stroke);
            band(s,x+9,y+10,3,2,stroke);
            band(s,x+11,y+8,3,2,stroke);
            band(s,x+12,y+15,6,2,sage);
            band(s,x+14,y+13,3,2,sage);
            band(s,x+17,y+18,2,2,stroke);
            band(s,x+19,y+20,3,2,tint(INK));
        }
        App::Monitor=>{
            let bezel=tint(Rgb::rgb(36,48,64));
            let screen=tint(Rgb::rgb(22,30,42));
            let stand=tint(Rgb::rgb(82,97,121));
            let pulse=tint(Rgb::rgb(108,201,159));
            let peak=tint(Rgb::rgb(240,178,84));
            card(s,x+1,y+2,22,16,bezel,screen);
            band(s,x+3,y+4,18,12,screen);
            band(s,x+4,y+11,4,1,pulse);
            band(s,x+8,y+11,1,3,pulse);
            band(s,x+9,y+6,2,7,pulse);
            band(s,x+11,y+11,2,3,pulse);
            band(s,x+13,y+8,2,4,peak);
            band(s,x+15,y+11,5,1,pulse);
            band(s,x+10,y+18,4,2,stand);
            band(s,x+7,y+20,10,2,stand);
        }
        App::Settings=>{
            let bg=tint(Rgb::rgb(44,62,85));
            let edge=tint(Rgb::rgb(30,42,58));
            let dawn=tint(Rgb::rgb(247,227,196));
            let sky=tint(Rgb::rgb(107,143,184));
            let core=tint(Rgb::rgb(223,120,79));
            card(s,x+1,y+1,22,22,bg,edge);
            band(s,x+10,y+4,2,2,dawn);
            band(s,x+12,y+4,2,2,sky);
            band(s,x+10,y+18,2,2,dawn);
            band(s,x+12,y+18,2,2,sky);
            band(s,x+4,y+10,2,4,dawn);
            band(s,x+18,y+10,2,4,sky);
            band(s,x+6,y+6,6,12,dawn);
            band(s,x+12,y+6,6,12,sky);
            band(s,x+9,y+9,6,6,bg);
            band(s,x+10,y+10,4,4,core);
        }
    }
}

fn bar(s:&mut Surface<'_>,items:[Item;5],active:Option<App>,issue:Option<Fault>,
       modal:bool,picker:bool,on:bool,_mounted:bool){
    const SHORTCUTS:[&str;5]=["Alt 1","Alt 2","Alt 3","Alt 4","Alt 5"];
    band(s,0,0,W,66,RAIL);
    band(s,0,0,W,1,RIM);
    band(s,0,65,W,1,BORDER);
    brand(s,24,25);
    band(s,126,14,1,38,BORDER);
    // Cohesive light dock tray framing the 5 active app tiles.
    card(s,138,5,896,56,SIDE,BORDER);
    band(s,140,6,892,1,RIM);
    for item in items{
        let i=item.app as usize;
        let x=LAUNCH+i*TILE;
        let w=TILE-INSET;
        let focused=item.state==LaunchState::Active;
        let disabled=modal && !focused;
        let (tile_bg,tile_border)=if focused{
            (ELEVATED,ACCENT)
        }else if disabled{
            (DISABLED_BG,BORDER)
        }else{
            match item.state{
                LaunchState::Closed=>(RAIL,BORDER),
                LaunchState::Open=>(NIGHT,BORDER_STRONG),
                LaunchState::Hidden=>(NIGHT,BORDER),
                LaunchState::Active=>(ELEVATED,ACCENT),
            }
        };
        card(s,x,9,w,48,tile_bg,tile_border);
        if focused {band(s,x+2,10,w-4,1,RIM);}
        app_icon(s,item.app,x+9,18,disabled);
        text(s,x+40,17,72,item.app.title(),if disabled{DISABLED_INK}else{INK});
        let (key_bg,key_bd,key_fg)=if focused{
            (SELECT,ACCENT_RING,ACCENT_TEXT)
        }else if disabled{
            (SIDE,BORDER,DISABLED_INK)
        }else{
            (SIDE,BORDER_STRONG,SOFT)
        };
        card(s,x+118,14,48,14,key_bg,key_bd);
        text(s,x+122,17,40,SHORTCUTS[i],key_fg);
        let (status,status_fg)=if disabled{
            (if item.dirty{"Locked"}else{"Disabled"},DISABLED_INK)
        }else{
            match item.state{
                LaunchState::Active=>("Focused",ACCENT_TEXT),
                LaunchState::Open=>("Running",SOFT),
                LaunchState::Hidden=>("Hidden",AMBER),
                LaunchState::Closed=>("Launch",MUTED),
            }
        };
        text(s,x+40,35,if item.dirty{58}else{124},status,status_fg);
        if item.dirty {
            let (db_bg,db_bd,db_fg)=if disabled{
                (mix(WARN_SOFT,DISABLED_BG,45),mix(AMBER,BORDER,45),mix(AMBER,DISABLED_INK,40))
            }else{
                (WARN_SOFT,AMBER,AMBER)
            };
            card(s,x+102,32,64,14,db_bg,db_bd);
            text(s,x+106,35,56,"Unsaved",db_fg);
        }
        match item.state {
            LaunchState::Active=>band(s,x+68,52,36,3,ACCENT),
            LaunchState::Open=>band(s,x+81,52,10,3,if disabled{DISABLED_INK}else{SOFT}),
            LaunchState::Hidden=>card(s,x+79,51,14,4,
                if disabled{DISABLED_BG}else{ELEVATED},
                if disabled{DISABLED_INK}else{AMBER}),
            LaunchState::Closed=>{}
        }
    }
    if on {
        card(s,1040,17,72,32,OK_SOFT,MINT);
        band(s,1049,30,6,6,MINT);
        text(s,1060,29,44,"AI on",MINT);
    }else{
        card(s,1040,17,72,32,SIDE,BORDER);
        frame(s,1047,30,6,6,MUTED);
        text(s,1057,29,50,"AI off",SOFT);
    }
    #[cfg(feature = "startup")]
    {
        let (bg,border,accent,title,detail)=if _mounted{
            (OK_SOFT,MINT,MINT,"PROJECT VOLUME","Mounted storage")
        }else{
            (WARN_SOFT,AMBER,AMBER,"MEMORY SESSION","No disk save")
        };
        card(s,1118,9,154,48,bg,border);
        band(s,1119,12,3,42,accent);
        text(s,1128,19,136,title,accent);
        text(s,1128,37,136,detail,INK);
    }
    band(s,0,H-46,W,46,RAIL);
    band(s,0,H-46,W,1,BORDER);
    band(s,0,H-45,W,1,RIM);
    if let Some(e)=issue {
        card(s,14,H-40,782,34,DANGER_SOFT,RED);
        band(s,15,H-39,4,32,RED);
        card(s,26,H-31,52,16,RED,RED);
        text(s,32,H-27,40,"ERROR",ELEVATED);
        text(s,88,H-27,700,&format!("{e:?}   /   Check the selection and retry."),RED);
    }else if picker{
        card(s,14,H-40,782,34,WARN_SOFT,AMBER);
        band(s,15,H-39,4,32,AMBER);
        card(s,26,H-31,60,16,AMBER,AMBER);
        text(s,32,H-27,48,"PICKER",ELEVATED);
        text(s,96,H-27,692,"Waiting for a file selection. Esc cancels without saving.",AMBER);
    }else if modal{
        card(s,14,H-40,782,34,WARN_SOFT,AMBER);
        band(s,15,H-39,4,32,AMBER);
        card(s,26,H-31,60,16,AMBER,AMBER);
        text(s,32,H-27,48,"ACTION",ELEVATED);
        text(s,96,H-27,692,"Finish this choice before switching windows. Esc keeps the current state.",AMBER);
    }else{
        card(s,20,H-31,68,16,ELEVATED,BORDER_STRONG);
        text(s,26,H-27,56,"Alt 1-5",INK);
        text(s,96,H-27,136,"Open or focus",SOFT);
        card(s,224,H-31,68,16,ELEVATED,BORDER_STRONG);
        text(s,230,H-27,56,"Alt Tab",INK);
        text(s,300,H-27,144,"Switch windows",SOFT);
    }
    if active.is_some() && !modal{
        card(s,810,H-40,140,34,ELEVATED,BORDER_STRONG);
        card(s,818,H-31,50,16,SIDE,BORDER);
        text(s,823,H-27,40,"Alt M",SOFT);
        text(s,878,H-27,56,"Hide",INK);
        card(s,958,H-40,146,34,DANGER_SOFT,BORDER_STRONG);
        card(s,966,H-31,58,16,ELEVATED,BORDER);
        text(s,971,H-27,48,"Ctrl W",RED);
        text(s,1034,H-27,56,"Close",RED);
    }else if active.is_some(){
        card(s,810,H-40,140,34,DISABLED_BG,BORDER);
        text(s,823,H-27,114,"Alt M  Hide",DISABLED_INK);
        card(s,958,H-40,146,34,DISABLED_BG,BORDER);
        text(s,971,H-27,120,"Ctrl W  Close",DISABLED_INK);
    }
    #[cfg(feature = "startup")]
    {
        let leave_sub=if _mounted{"Parks on exit"}else{"Switch to Console"};
        band(s,1112,H-40,1,34,BORDER);
        if !modal{
            card(s,1120,H-39,56,14,ELEVATED,BORDER_STRONG);
            text(s,1124,H-36,48,"Ctrl Q",INK);
            text(s,1182,H-36,88,"Leave desk",SOFT);
            text(s,1120,H-19,152,leave_sub,MUTED);
        }else{
            card(s,1120,H-39,56,14,DISABLED_BG,BORDER);
            text(s,1124,H-36,48,"Ctrl Q",DISABLED_INK);
            text(s,1182,H-36,88,"Leave desk",DISABLED_INK);
            text(s,1120,H-19,152,leave_sub,DISABLED_INK);
        }
    }
}
