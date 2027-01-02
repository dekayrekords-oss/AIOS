//! Single-owner desktop for a disposable, explicitly selected memory profile.
//! No hardware access, filesystem paths, sockets, wall clock or ambient grants.
#![no_std]
#![forbid(unsafe_code)]
extern crate alloc;
use alloc::{format,string::String,vec::Vec};
use aios_ps2kbd::{InputAudit,SequencedInput};
use aios_text_render::{PixelFormat,Surface};
use aios_vfs::selected::{Grant,Right};
use desktop_apps::{
    clients::MAX_BYTES,files_client::Intent as Pick,notes_client::{CTRL,SHIFT,Destination,Issue},
    wm::PixelAllocator,look::draw_text,app_surface::{band,text,NIGHT,SIDE,INK,MINT,PANEL,SOFT,AMBER}
};
#[cfg(not(feature = "startup"))]
use desktop_apps::app_surface::{brand,SELECT};
use vault::Vault;
use work_input::Handoff;
use work_shell::{App,Desk,Effect,Fault,Input,W,H};

#[cfg(read_card)]
#[path="work_answers.rs"]
pub mod answers;
#[cfg(feature = "startup")]
#[path="work_chat.rs"]
mod chat;
#[cfg(feature = "startup")]
pub use chat::AssistantLink;
const USER:u64=7;
const FIELD:&[u8]=b"FIELD NOTES\n\nKeep changes in this session only.\n";
const GUIDE:&[u8]=b"KEYBOARD GUIDE\n\nAlt 1 through 5   Open an app\nAlt Tab   Switch apps\nCtrl S   Save in memory\nCtrl W   Close an app\nCtrl Q   Leave the session\n\nFiles   J / K to move, Enter to open, R to refresh\nCanvas   Arrow keys and Space to draw\n";
const GREEN:&str="Saved in session memory.";
const SAVED:&str="Saved to the project volume and verified.";
/// Only a host or a trusted kernel owner can supply this typed, mounted object.
pub type Project=work_store::Store<aios_storage_block::BoxBlockDevice>;

#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub enum Stop { Input, Time, Transfer, Memory, Integrity, Volume, Ended }
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub enum State { Ready, Question, Exited }
type Result<T>=core::result::Result<T,Stop>;
enum Request { Read(Pick), Save(Destination,bool), Leave }
struct Choice { request:Request, name:String, refused:bool }
impl Choice {
    fn new(request:Request,name:String)->Self {Self{request,name,refused:false}}
    fn editing(&self)->bool{matches!(self.request,Request::Save(Destination::Create,_))}
    fn target(&self)->String{
        match &self.request{
            Request::Save(Destination::Create,drawing)=>format!("{}.{}",self.name,if *drawing{"pbm"}else{"txt"}),
            _=>self.name.clone()
        }
    }
    fn key(&mut self,k:u16,m:u8)->bool{
        if !self.editing(){return false;}
        if (k,m)==(8,0){
            if self.refused{self.refused=false;return true;}
            return self.name.pop().is_some();
        }
        if !matches!(m,0|SHIFT) || !(32..=126).contains(&k) || self.refused{return false;}
        let c=k as u8;
        if self.name.len()>=24 || (!c.is_ascii_alphanumeric() &&
            (self.name.is_empty() || !matches!(c,b'_'|b'-'))){
            self.refused=true;
            return true;
        }
        self.name.push(c as char);
        true
    }
}

pub struct Session {
    list:Grant,
    desk:Desk, volume:Vault, source:Handoff, layer:Vec<u32>,
    ask:Option<Choice>, drawing:Option<Grant>, message:Option<&'static str>,
    last:u64, frames:u64, stop:Option<Stop>, shown:bool, quiet:bool,
    sampled:Option<u64>,
    project:Option<Project>,
    #[cfg(not(feature = "startup"))]
    tap:Option<u16>,
    held:bool, muted:bool, pointer:bool, status:State,
    #[cfg(read_card)]
    lookup:Option<answers::Lookup>,
    #[cfg(all(read_card, local_link))]
    reader_link:Option<answers::link::Controller>,
    #[cfg(feature = "startup")]
    chat:chat::Chat,
}
impl Session {
    #[cfg(not(feature = "startup"))]
    pub fn start(neutral:InputAudit,pixels:&'static dyn PixelAllocator)->Result<Self>{
        Self::open(neutral,pixels,None)
    }
    #[cfg(feature = "startup")]
    pub fn start(neutral:InputAudit,pixels:&'static dyn PixelAllocator)->Result<Self>{
        Self::boot(neutral,pixels,None)
    }
    #[cfg(feature = "startup")]
    fn boot(neutral:InputAudit,pixels:&'static dyn PixelAllocator,project:Option<Project>)->Result<Self>{
        let mut session=Self::open(neutral,pixels,project)?;
        if let Err(e)=session.enter_startup(){
            session.retire();
            return Err(e);
        }
        Ok(session)
    }
    #[cfg(feature = "startup")]
    fn enter_startup(&mut self)->Result<()>{
        if self.desk.input(&mut self.volume,0,Input::Press(u16::from(b'1'),work_shell::ALT))
            != Ok(Effect::Open(App::Files))
            || self.desk.input(&mut self.volume,0,Input::Press(13,0))
                != Ok(Effect::Received(App::Files))
            || !self.volume.live()
            || self.desk.focus()!=Some(App::Files)
            || self.desk.files().and_then(|f|f.location()).is_none()
        {
            return Err(Stop::Integrity);
        }
        if self.volume.complete_turn().map_err(|_|Stop::Integrity)?!=0{
            return Err(Stop::Integrity);
        }
        Ok(())
    }
    #[cfg(not(feature = "startup"))]
    pub fn resume(neutral:InputAudit,pixels:&'static dyn PixelAllocator,project:Project)->Result<Self>{
        Self::open(neutral,pixels,Some(project))
    }
    #[cfg(feature = "startup")]
    pub fn resume(neutral:InputAudit,pixels:&'static dyn PixelAllocator,project:Project)->Result<Self>{
        Self::boot(neutral,pixels,Some(project))
    }
    fn open(neutral:InputAudit,pixels:&'static dyn PixelAllocator,project:Option<Project>)->Result<Self>{
        let source=Handoff::attach(neutral).ok_or(Stop::Input)?;
        let mut volume=if let Some(mount)=project.as_ref(){
            if mount.user()!=USER || !mount.writable(){return Err(Stop::Volume);}
            let image=mount.image().map_err(|_|Stop::Volume)?;
            Vault::mount(USER,&image).map_err(|_|Stop::Volume)?
        }else{
            Vault::seed(USER,&[("Field-notes.txt",FIELD),("Guide.txt",GUIDE)])
                .map_err(|_|Stop::Memory)?
        };
        let list=volume.approve(Right::List,"").map_err(|_|Stop::Integrity)?;
        let mut desk=Desk::with_backing(&volume,list,pixels,MAX_BYTES,project.is_some())
            .map_err(|_|Stop::Memory)?;
        desk.watch_directory(&mut volume).map_err(|_|Stop::Integrity)?;
        desk.enable_drawings(&volume).map_err(|_|Stop::Integrity)?;
        let mut layer=Vec::new();
        layer.try_reserve_exact(W*H).map_err(|_|Stop::Memory)?;
        layer.resize(W*H,0);
        Ok(Self{list,source,volume,desk,layer,ask:None,drawing:None,message:None,last:0,frames:0,
            #[cfg(read_card)]
            lookup:None,
            #[cfg(all(read_card, local_link))]
            reader_link:None,
            #[cfg(feature = "startup")]
            chat:chat::Chat::new(),
            sampled:None,project,
            stop:None,shown:false,quiet:false,
            #[cfg(not(feature = "startup"))]
            tap:None,
            held:false,muted:false,pointer:false,status:State::Ready})
    }
    /// Account of the current demonstration volume. This is not authentication.
    pub fn workspace_user() -> u64 { USER }
    /// Exclusive ownership linearizes this after the final synchronous turn.
    pub fn retire(mut self) {
        self.interrupt();
        self.volume.retire();
        self.layer.fill(0);
        // Dropping the UI releases memory. No promise of secure heap erasure.
    }
    pub fn project_version(&self)->Option<u64>{
        if matches!(self.stop,Some(Stop::Volume)){return None;}
        self.project.as_ref().map(Project::version)
    }
    fn persist(&mut self)->Result<()>{
        if let Some(d)=self.project.as_mut(){
            let expected=d.version();
            d.commit(expected,&self.volume.image()).map_err(|_|Stop::Volume)?;
        }
        Ok(())
    }
    fn saved(&mut self)->Result<()>{
        let next=self.volume.approve(Right::List,"").map_err(|_|Stop::Integrity)?;
        if self.desk.renew_directory(&mut self.volume,self.list,next).is_err(){
            let _=self.volume.release(next);
            return Err(Stop::Integrity);
        }
        let old=core::mem::replace(&mut self.list,next);
        self.volume.release(old).map_err(|_|Stop::Integrity)?;
        self.message=Some(if self.project.is_some(){SAVED}else{GREEN});
        Ok(())
    }
    pub fn counter_due(&self)->bool{
        self.stop.is_none() && self.status==State::Ready && self.frames>0 &&
            self.focus()==Some(App::Monitor) && !self.decision() && !self.chat_open() && !self.held && !self.muted &&
            self.sampled.is_none_or(|s|self.last.saturating_sub(s)>=work_shell::gauges::INTERVAL_MS)
    }
    pub fn measure(&mut self,raw:Option<work_shell::gauges::Counters>,
                   send:impl FnOnce(&[u32])->usize)->Result<bool>{
        if !self.counter_due(){return Ok(false);}
        let value=raw.and_then(|counters|{
            let (files,slots)=self.volume.occupancy()?;
            Some(work_shell::gauges::Reading{counters,files,slots})
        });
        if !self.desk.observe(self.last,value){return Ok(false);}
        if let Err(e)=self.draw(send){return Err(self.fail(e));}
        self.sampled=Some(self.last);
        Ok(true)
    }
    pub fn focus(&self)->Option<App>{self.desk.focus()}
    pub fn frames(&self)->u64{self.frames}
    pub fn stopped(&self)->Option<Stop>{self.stop}
    pub fn state(&self)->State{self.status}
    pub fn occupied(&self)->Result<(usize,usize)>{self.desk.resources().map_err(|_|Stop::Integrity)}
    #[cfg(runtime_test)]
    pub fn inspect(&self)->&Desk{&self.desk}
    #[cfg(runtime_test)]
    pub fn snapshot(&self)->vault::Image{self.volume.image()}
    fn decision(&self)->bool{
        #[cfg(read_card)]
        if self.lookup.is_some(){return true;}
        self.ask.is_some() || self.desk.modal()
    }
    #[cfg(feature = "startup")]
    fn chat_open(&self)->bool{self.chat.is_open()}
    #[cfg(not(feature = "startup"))]
    fn chat_open(&self)->bool{false}
    fn invalidate(&mut self){self.shown=false;self.quiet=false;}
    fn fail(&mut self,why:Stop)->Stop{
        if let Some(old)=self.stop{return old;}
        self.stop=Some(why);self.source.interrupt();
        #[cfg(read_card)]
        {self.lookup=None;}
        #[cfg(all(read_card, local_link))]
        {self.reader_link=None;}
        #[cfg(feature = "startup")]
        self.chat.reset_on_stop();
        self.ask=None;self.invalidate();
        let _=self.desk.input(&mut self.volume,self.last,Input::Disconnect);
        if let Some(g)=self.drawing.take(){let _=self.volume.release(g);}
        why
    }
    pub fn interrupt(&mut self){self.fail(Stop::Input);}
    fn cancel(&mut self,request:&Request)->Result<()>{
        match request{
            Request::Read(p)=>self.desk.dismiss_choice(&self.volume,p).map_err(|_|Stop::Integrity)?,
            Request::Save(..)=>{
                if self.desk.finish(&mut self.volume,None)!=Err(Fault::Service(Issue::Cancelled)){
                    return Err(Stop::Integrity);
                }
            }
            Request::Leave=>{}
        }
        self.message=Some("Cancelled. Nothing was written.");
        Ok(())
    }
    fn decide(&mut self,choice:Choice)->Result<()>{
        let name=choice.target();
        match choice.request {
            Request::Leave=>{self.status=State::Exited;}
            Request::Read(p)=>{
                let grant=match self.volume.selected(p.clone()){
                    Ok(g)=>g,
                    Err(_)=>{
                        self.cancel(&Request::Read(p))?;
                        self.message=Some("Selection changed. Refresh Files and try again.");
                        return Ok(());
                    }
                };
                let r=self.desk.open_choice(&mut self.volume,&p,grant);
                self.volume.release(grant).map_err(|_|Stop::Integrity)?;
                if r.is_err(){
                    self.cancel(&Request::Read(p))?;
                    self.message=Some("Could not open this file. Close the target app first.");
                }
            }
            Request::Save(dest,drawing)=>{
                let right=if dest==Destination::Create{Right::Create}else{Right::Replace};
                let grant=match self.volume.approve(right,&name){
                    Ok(g)=>g,
                    Err(_)=>{
                        self.cancel(&Request::Save(dest,drawing))?;
                        self.message=Some("Name unavailable. Try another name or reopen the file.");
                        return Ok(());
                    }
                };
                match self.desk.finish(&mut self.volume,Some(grant)){
                    Ok(()) if drawing=>{self.drawing=Some(grant);}
                    Ok(())=>self.saved()?,
                    Err(_)=>{
                        self.volume.release(grant).map_err(|_|Stop::Integrity)?;
                        self.message=Some("Save failed. Keep your changes and check the name.");
                    }
                }
            }
        }
        Ok(())
    }
    fn choose(&mut self,k:u16,m:u8)->Result<bool>{
        let mut c=self.ask.take().ok_or(Stop::Integrity)?;
        if (k,m)==(27,0){
            self.invalidate();
            self.cancel(&c.request)?;
            return Ok(true);
        }
        if (k,m)==(13,CTRL) && self.shown && self.quiet && !c.refused && (!c.editing() || !c.name.is_empty()){
            self.invalidate();
            self.decide(c)?;
            return Ok(true);
        }
        if c.key(k,m){self.invalidate();}
        self.ask=Some(c);
        Ok(false)
    }
    #[cfg(feature = "startup")]
    fn chat_key(&mut self,k:u16,m:u8)->Result<bool>{
        if (k,m)==(27,0) || (k,m)==(u16::from(b'a'),work_shell::ALT){
            self.chat.close_and_cancel();
            return Ok(true);
        }
        if !self.chat.was_painted(){return Ok(false);}
        let active=self.chat.linked()
            && self.volume.live()
            && self.desk.health()==work_shell::Health::Ready
            && self.desk.local();
        if !active || self.chat.is_busy(){return Ok(false);}
        if (k,m)==(13,0){
            if !self.chat.can_submit_input(){
                self.chat.mark_empty_warn();
                return Ok(false);
            }
            let Some(permit)=self.desk.issue(&self.volume,self.last) else {
                self.chat.on_consent_revoked(None,"Local AI permission ended. Enable in Settings.");
                return Ok(true);
            };
            if self.desk.health()!=work_shell::Health::Ready || !self.desk.local(){
                self.chat.on_consent_revoked(None,"Local AI worker became unavailable.");
                return Ok(true);
            }
            self.chat.queue_submit(permit,self.last);
            return Ok(true);
        }
        let _=self.chat.edit_key(k,m);
        Ok(false)
    }
    // Returns true when the rest of this snapshot belongs to an old context.
    fn dispatch(&mut self,i:Input)->Result<bool>{
        self.message=None;
        let modal=self.decision();
        #[cfg(feature = "startup")]
        let was_local=self.desk.local();
        if let Input::Press(k,m)=i {
            if self.held{return Ok(false);}
            #[cfg(feature = "startup")]
            {
                if self.chat.is_open(){return self.chat_key(k,m);}
                if !modal && (k,m)==(u16::from(b'a'),work_shell::ALT){
                    self.chat.open();
                    return Ok(true);
                }
            }
            #[cfg(read_card)]
            {
                if self.lookup.is_some(){return self.lookup_key(k,m);}
                if !modal && (k,m)==(105,CTRL) && self.focus()==Some(App::Notes){
                    self.start_lookup();
                    return Ok(true);
                }
            }
            if self.ask.is_some(){return self.choose(k,m);}
            if modal && (k,m)!=(27,0) && !(self.shown && self.quiet){return Ok(false);}
            if !modal && (k,m)==(113,CTRL) {
                self.ask=Some(Choice::new(Request::Leave,String::new()));
                self.invalidate();return Ok(true);
            }
        }
        let result=self.desk.input(&mut self.volume,self.last,i);
        if !self.volume.live(){return Err(Stop::Integrity);}
        #[cfg(feature = "startup")]
        if was_local && !self.desk.local(){
            self.chat.on_consent_revoked(None,"Local AI was turned off in Settings.");
        }
        if let Some(grant)=self.drawing{
            if !self.desk.modal(){
                self.drawing=None;
                if matches!(result,Ok(Effect::Shell)) && i==Input::Press(13,CTRL){
                    self.saved()?;
                }else{
                    self.volume.release(grant).map_err(|_|Stop::Integrity)?;
                }
            }
        }
        match result {
            Ok(Effect::Access(p))=>{
                let Pick::Choose{item,right,..}=&p else{return Err(Stop::Integrity)};
                if *right==Right::Read {
                    let name=item.name.clone();
                    self.ask=Some(Choice::new(Request::Read(p),name));
                }else{
                    self.desk.dismiss_choice(&self.volume,&p).map_err(|_|Stop::Integrity)?;
                    self.message=Some("Use Enter to open a file. Save changes from Notes.");
                }
            }
            Ok(Effect::Destination(dest))=>{
                let canvas=self.focus()==Some(App::Canvas);
                let name=match dest {
                    Destination::Create=>String::new(),
                    Destination::Replace(r)=>{
                        let file=self.desk.editor().and_then(|e|e.file()).ok_or(Stop::Integrity)?;
                        if file.revision!=r || canvas{return Err(Stop::Integrity);}
                        file.name.clone()
                    }
                };
                self.ask=Some(Choice::new(Request::Save(dest,canvas),name));
            }
            Ok(_)|Err(Fault::Busy|Fault::Missing|Fault::Service(_))=>{}
            Err(_)=>return Err(Stop::Integrity),
        }
        let transition=modal!=self.decision() || self.ask.is_some();
        if transition || modal {self.invalidate();}
        Ok(transition)
    }
    fn draw(&mut self,send:impl FnOnce(&[u32])->usize)->Result<()>{
        let (x,y)=self.source.position();
        let pointer=self.pointer && !self.decision() && !self.chat_open();
        #[cfg(not(feature = "startup"))]
        let empty=self.focus().is_none();
        let mounted=self.project.is_some();
        let layer=&mut self.layer;
        let c=self.ask.as_ref();
        let leaving=if mounted && c.is_some_and(|q|matches!(q.request,Request::Leave)){
            Some(ExitSummary::read(&self.desk))
        }else{None};
        let message=self.message;
        #[cfg(read_card)]
        let lookup=self.lookup.as_ref();
        #[cfg(read_card)]
        let show_lookup_hint=self.desk.focus()==Some(App::Notes) && !self.desk.modal() && self.desk.notice().is_none();
        #[cfg(all(feature = "startup", read_card))]
        let lookup_open=lookup.is_some();
        #[cfg(all(feature = "startup", not(read_card)))]
        let lookup_open=false;
        #[cfg(feature = "startup")]
        let (ai_health,ai_on,desk_modal,desk_notice)=(
            self.desk.health(),
            self.desk.local(),
            self.desk.modal(),
            self.desk.notice().is_some(),
        );
        #[cfg(feature = "startup")]
        let chat=&self.chat;
        let count=self.frames.checked_add(1).ok_or(Stop::Integrity)?;
        let r=self.desk.present(&mut self.volume,self.last,|frame|{
            layer.copy_from_slice(frame);
            let Ok(mut s)=Surface::new(layer,W,H,W,PixelFormat::GOP_BGR)else{return 0};
            #[cfg(not(feature = "startup"))]
            if empty {welcome(&mut s,mounted);}
            if let Some(q)=c{
                card(&mut s,q,mounted,leaving);
                band(&mut s,0,H-46,W,46,SIDE);
                let hint=match &q.request{
                    Request::Save(Destination::Replace(_),_)=>"Review the file name. Esc keeps the current revision.",
                    Request::Save(..)=>"Choose a new name. Esc cancels without saving.",
                    Request::Read(_)=>"Review the selected file. Esc keeps it closed.",
                    Request::Leave=>leave_hint(mounted),
                };
                text(&mut s,20,H-27,W-40,hint,AMBER);
            }
            else if let Some(m)=message{
                band(&mut s,0,H-44,805,42,SIDE);
                text(&mut s,20,H-27,776,m,if m==GREEN || m==SAVED{MINT}else{AMBER});
            }
            #[cfg(read_card)]
            if let Some(panel)=lookup {panel.paint(&mut s);}
            else if c.is_none() && message.is_none() && show_lookup_hint{
                text(&mut s,614,H-27,188,"Ctrl I   Ask note",MINT);
            }
            #[cfg(feature = "startup")]
            if chat.is_open(){
                chat.paint(&mut s,ai_health,ai_on);
            }else if chat.linked() && c.is_none() && message.is_none() && !desk_modal && !desk_notice && !lookup_open{
                chat::paint_footer_hint(&mut s,ai_on);
            }
            if pointer{cursor(&mut s,x as usize,y as usize);}
            send(layer)
        });
        r.map_err(|e|if e==Fault::Transfer{Stop::Transfer}else{Stop::Integrity})?;
        self.frames=count;
        self.shown=self.decision();
        self.status=if self.shown{State::Question}else{State::Ready};
        #[cfg(feature = "startup")]
        self.chat.on_painted();
        Ok(())
    }
    #[cfg(feature = "startup")]
    fn record_assistant_paint(
        &mut self,
        link_appeared: bool,
        before: (work_shell::Health, bool, bool, bool, u64),
    ) {
        let after = (
            self.desk.health(),
            self.desk.local(),
            self.desk.awaiting(),
            self.desk.metrics().is_some(),
            self.chat.visual_rev(),
        );
        let consent_changed = before.1 != after.1;
        let awaiting_changed = before.2 != after.2;
        let health_changed = before.0 != after.0 || before.3 != after.3;
        let chat_changed = before.4 != after.4;
        let settings_visible = matches!(
            self.desk.tile(App::Settings).state,
            work_shell::LaunchState::Active | work_shell::LaunchState::Open
        );
        let monitor_visible = matches!(
            self.desk.tile(App::Monitor).state,
            work_shell::LaunchState::Active | work_shell::LaunchState::Open
        );
        if awaiting_changed {
            self.invalidate();
        }
        if link_appeared
            || consent_changed
            || awaiting_changed
            || (self.chat.is_open() && (chat_changed || health_changed))
            || (health_changed && (settings_visible || monitor_visible))
        {
            self.chat.request_paint();
        }
    }

    #[cfg(feature = "startup")]
    fn revalidate_assistant(&mut self, now_ms: u64, mut link: Option<&mut dyn AssistantLink>) {
        let live = self.volume.live();
        let ready = self.desk.health() == work_shell::Health::Ready;
        let local = self.desk.local();
        let active_ok = if let Some(permit) = self.chat.active_permit() {
            live && ready && local && self.desk.valid(&self.volume, now_ms, permit)
        } else {
            live && ready && local
        };
        if !active_ok {
            let reason = if !ready {
                "Local AI worker became unavailable. Request cancelled."
            } else {
                "Local AI permission ended. Enable in Settings."
            };
            let forward = match link.as_mut() {
                Some(r) => Some(&mut **r),
                None => None,
            };
            self.chat.on_consent_revoked(forward, reason);
        }
        self.chat.check_timeout(now_ms, link);
    }

    /// Poll a configured non-blocking local AI link immediately before `turn()`
    /// with the same monotonic timestamp. Never blocks, never weakens Settings
    /// opt-in, and marks a repaint only on actual visible state changes.
    #[cfg(feature = "startup")]
    pub fn assistant_tick(&mut self, now_ms: u64, link: &mut dyn AssistantLink) {
        if self.stop.is_some() {
            if let Some(id) = self.chat.take_pending_cancel() {
                link.cancel(id);
            }
            return;
        }
        if now_ms < self.last {
            self.chat.reset_on_stop();
            if let Some(id) = self.chat.take_pending_cancel() {
                link.cancel(id);
            }
            return;
        }
        let link_appeared = !self.chat.linked();
        self.chat.mark_linked();
        let before = (
            self.desk.health(),
            self.desk.local(),
            self.desk.awaiting(),
            self.desk.metrics().is_some(),
            self.chat.visual_rev(),
        );
        if let Some(id) = self.chat.take_pending_cancel() {
            link.cancel(id);
        }
        match link.health(now_ms) {
            Some(packet) => {
                let _ = self.desk.refresh(now_ms, &packet);
            }
            None => {
                let _ = self.desk.issue(&self.volume, now_ms);
            }
        }
        self.revalidate_assistant(now_ms, Some(link));
        {
            let volume = &self.volume;
            let desk = &mut self.desk;
            self.chat.drain_replies(link, |permit| {
                volume.live()
                    && desk.health() == work_shell::Health::Ready
                    && desk.local()
                    && desk.valid(volume, now_ms, permit)
            });
        }
        {
            let volume = &self.volume;
            let desk = &mut self.desk;
            self.chat.try_deliver(now_ms, link, |permit| {
                volume.live()
                    && desk.health() == work_shell::Health::Ready
                    && desk.local()
                    && desk.valid(volume, now_ms, permit)
            });
        }
        self.record_assistant_paint(link_appeared, before);
    }

    #[cfg(feature = "startup")]
    fn sync_assistant_clock(&mut self, now_ms: u64) {
        if !self.chat.linked() {
            return;
        }
        let before = (
            self.desk.health(),
            self.desk.local(),
            self.desk.awaiting(),
            self.desk.metrics().is_some(),
            self.chat.visual_rev(),
        );
        let _ = self.desk.issue(&self.volume, now_ms);
        self.revalidate_assistant(now_ms, None);
        self.record_assistant_paint(false, before);
    }

    /// Call with an empty initial snapshot. After a visible choice, a subsequent
    /// empty drain must separate the paint from confirmation. The producer
    /// owns decoder loss detection and must supply a complete ordered batch.
    pub fn turn(&mut self,now_ms:u64,input:&[SequencedInput],audit:InputAudit,
                send:impl FnOnce(&[u32])->usize)->Result<State>{
        self.advance(now_ms,input,audit,None,send)
    }

    /// The trusted owner can report a sampled health packet together with
    /// the input it observed. An unsettled input gap still advances time.
    #[cfg(owner_link)]
    pub fn supervised(&mut self,now_ms:u64,input:&[SequencedInput],audit:InputAudit,
        neutral:bool,packet:Option<&[u8;48]>,send:impl FnOnce(&[u32])->usize)->Result<State>{
        self.advance(now_ms,input,audit,Some((neutral,packet)),send)
    }

    #[cfg(not(feature = "startup"))]
    fn pointer_event(&mut self,x:i32,y:i32,down:bool,tail:bool,dirty:&mut bool)->Option<Input>{
        let rising=down && !self.held;
        self.held=down;
        self.pointer=true;
        if tail || self.muted || self.decision(){
            self.muted=down;
            self.tap=None;
            return None;
        }
        if self.focus().is_none() && rising {self.tap=shortcut(x,y);}
        if let Some(code)=self.tap{
            *dirty=true;
            if down{return None;}
            self.tap=None;
            if shortcut(x,y)!=Some(code){return None;}
            return Some(Input::Press(code,work_shell::ALT));
        }
        Some(Input::Pointer(x,y,down))
    }
    #[cfg(feature = "startup")]
    fn pointer_event(&mut self,x:i32,y:i32,down:bool,tail:bool,_dirty:&mut bool)->Option<Input>{
        self.held=down;
        self.pointer=true;
        if tail || self.muted || self.decision() || self.chat_open(){
            self.muted=down;
            return None;
        }
        Some(Input::Pointer(x,y,down))
    }

    fn advance(&mut self,now_ms:u64,input:&[SequencedInput],audit:InputAudit,
        _supervision:Option<(bool,Option<&[u8;48]>)>,send:impl FnOnce(&[u32])->usize)->Result<State>{
        if let Some(stop)=self.stop{return Err(stop);}
        if now_ms<self.last{return Err(self.fail(Stop::Time));}
        self.last=now_ms;
        if (self.frames==0 && !input.is_empty()) || !self.source.accept(input,audit){
            return Err(self.fail(Stop::Input));
        }
        let before=self.decision();
        #[cfg(feature = "startup")]
        let assistant_drop={
            let was_modal=self.decision();
            self.sync_assistant_clock(now_ms);
            was_modal && !self.decision()
        };
        #[cfg(not(feature = "startup"))]
        let assistant_drop=false;
        #[cfg(feature = "startup")]
        let chat_paint=self.chat.paint_needed();
        #[cfg(not(feature = "startup"))]
        let chat_paint=false;
        #[cfg(read_card)]
        let update=self.lookup_tick();
        #[cfg(not(read_card))]
        let update=false;
        #[cfg(owner_link)]
        let (update,paint)=match _supervision {
            // An unsupervised caller still owns its explicit health transition.
            None=>(update,false),
            Some((_,packet))=>self.reader_status(update,packet).map_err(|e|self.fail(e))?,
        };
        #[cfg(not(owner_link))]
        let paint=false;
        #[cfg(owner_link)]
        if matches!(_supervision,Some((false,_))) && input.is_empty() {
            // Never create a quiet boundary from a partial input. Preserve a
            // previous genuine boundary across a held Ctrl modifier.
            if update { self.quiet=false; }
            if update||paint||chat_paint { self.draw(send).map_err(|e|self.fail(e))?; }
            return Ok(self.status);
        }
        if input.is_empty() && self.frames>0{
            #[cfg(all(read_card, local_link))]
            let update=if !update && self.shown {
                self.pump_reader().map_err(|e|self.fail(e))?
            }else{update};
            if self.shown && !self.held {self.quiet=true;}
            if update||paint||chat_paint{self.draw(send).map_err(|e|self.fail(e))?;}
            return Ok(self.status);
        }
        let mut tail=(update && before) || assistant_drop;
        let mut dirty=update || paint || chat_paint || self.frames==0;
        let mut changed=false;
        while let Some(t)=self.source.next(){
            let Some(i)=t.input else{continue};
            if i==Input::Disconnect{return Err(self.fail(Stop::Input));}
            let i=if let Input::Pointer(x,y,down)=i {
                let Some(ev)=self.pointer_event(x,y,down,tail,&mut dirty)else{continue};
                ev
            }else{self.pointer=false;i};
            if tail{continue;}
            dirty=true;
            match self.dispatch(i){
                Ok(changed)=>tail=changed,
                Err(e)=>return Err(self.fail(e)),
            }
            match self.volume.complete_turn(){
                Ok(n)=>changed|=n!=0,
                Err(_)=>return Err(self.fail(Stop::Integrity)),
            }
            if self.status==State::Exited{break;}
        }
        // A single batch can contain several edits. Finish one complete
        // snapshot before the first possible success frame or clean exit.
        if changed && self.persist().is_err(){
            return Err(self.fail(Stop::Volume));
        }
        if self.status==State::Exited{
            #[cfg(all(read_card, local_link))]
            {self.reader_link=None;}
            #[cfg(feature = "startup")]
            self.chat.reset_on_stop();
            self.stop=Some(Stop::Ended);
            return Ok(self.status);
        }
        if dirty{
            if let Err(e)=self.draw(send){return Err(self.fail(e));}
        }
        Ok(self.status)
    }
}

fn cursor(s:&mut Surface<'_>,x:usize,y:usize){
    for r in 0..16 {
        let wide=1+r/2;
        band(s,x,y+r,wide+2,1,NIGHT);
        if r>1{band(s,x+1,y+r,wide,1,INK);}
    }
    for r in 0..5 {band(s,x+4+r/2,y+14+r,3,1,INK);}
}
#[cfg(not(feature = "startup"))]
fn shortcut(x:i32,y:i32)->Option<u16>{
    if !(318..442).contains(&y){return None;}
    (0..3).find(|i| (152+i*276..410+i*276).contains(&x)).map(|i|49+i as u16)
}
#[cfg(not(feature = "startup"))]
fn welcome(s:&mut Surface<'_>,mounted:bool){
    band(s,0,66,W,H-112,NIGHT);
    let x=152;
    brand(s,x,174);
    text(s,x+107,178,300,"/   WORKSPACE",SOFT);
    draw_text(s,x,222,"Your workspace",INK,3);
    text(s,x,274,807,"Choose an app or hold Alt and press its number.",SOFT);
    for (i,(key,title,hint)) in [
        ("ALT 1","Files",if mounted{"Browse project files"}else{"Open the sample notes"}),
        ("ALT 2","Notes","Write and edit text"),
        ("ALT 3","Canvas","Draw a small bitmap"),
    ].into_iter().enumerate(){
        let pos=x+i*276;
        band(s,pos,318,258,124,PANEL);
        band(s,pos,318,258,3,if i==0{MINT}else{SELECT});
        text(s,pos+20,342,210,key,MINT);
        draw_text(s,pos+20,371,title,INK,2);
        text(s,pos+20,411,222,hint,SOFT);
    }
    band(s,x,494,810,1,SELECT);
    if mounted{
        text(s,x,518,809,"Project volume   /   Save files and recover a Notes draft.",MINT);
    }else{
        text(s,x,518,809,"Session memory only. Files and drawings disappear when you leave.",AMBER);
    }
    text(s,x,547,800,"Ctrl Q   Leave workspace      /      Alt 4   Monitor      /      Alt 5   Settings",SOFT);
}
#[derive(Clone,Copy)]
struct ExitSummary {
    notes:&'static str, drawing:&'static str, at_risk:bool,
}
impl ExitSummary {
    fn read(desk:&Desk)->Self{
        let (notes,exposed)=match desk.editor(){
            Some(e) if e.dirty() && e.saved_draft()=>
                ("Saved files stay. Reopen Notes to recover your draft.",false),
            Some(e) if e.dirty()=>
                ("Your latest Notes edits may be lost. Cancel to save.",true),
            _=>("Saved files stay on this project volume.",false),
        };
        // The active window may obscure a different client's unsaved drawing.
        let dirty=desk.tile(App::Canvas).dirty;
        let drawing=if dirty{"Unsaved Canvas changes will be lost."}
            else{"No Canvas changes to discard."};
        Self{notes,drawing,at_risk:exposed || dirty}
    }
}

#[cfg(feature = "startup")]
fn leave_hint(mounted:bool)->&'static str{
    if mounted{"Review your changes. Confirm ends and parks this session. Esc stays."}
    else{"Confirm clears session memory and switches to Console. Esc stays."}
}
#[cfg(not(feature = "startup"))]
fn leave_hint(_mounted:bool)->&'static str{
    "Review your changes. Esc returns to your workspace."
}
#[cfg(feature = "startup")]
const LEAVE_DETAIL:&str="Clears temporary workspace and switches to Console.";
#[cfg(not(feature = "startup"))]
const LEAVE_DETAIL:&str="This action clears the entire temporary workspace.";
#[cfg(feature = "startup")]
const CARD_X:usize=(W-628)/2;
#[cfg(feature = "startup")]
const CARD_Y:usize=(H-286)/2-5;
#[cfg(not(feature = "startup"))]
const CARD_X:usize=246;
#[cfg(not(feature = "startup"))]
const CARD_Y:usize=202;

fn card(s:&mut Surface<'_>,q:&Choice,mounted:bool,leaving:Option<ExitSummary>){
    let (title,detail,confirm)=match &q.request{
        Request::Read(_)=>("Open selected file?","Only this file will be opened.","Open"),
        Request::Save(Destination::Replace(_),_) if mounted=>("Replace this note?","Replace the selected revision on your project volume.","Replace"),
        Request::Save(Destination::Replace(_),_)=>("Replace this note?","The previous text in this session will be replaced.","Replace"),
        Request::Save(_,true)=>("Name your drawing","Enter a new name, then review it in Canvas.","Review"),
        Request::Save(_,false)=>("Name your note","Enter a new name. Existing files are protected.","Create"),
        Request::Leave if mounted=>("Leave workspace?",leaving.map_or(
            "Check unsaved changes before leaving.",|x|x.notes),"End session"),
        Request::Leave=>("Leave workspace?","All files and drawings in session memory will be lost.","End session"),
    };
    let danger=matches!(q.request,Request::Save(Destination::Replace(_),_))
        || (matches!(q.request,Request::Leave) && leaving.is_none_or(|x|x.at_risk));
    let accent=if danger{AMBER}else{MINT};
    band(s,CARD_X+9,CARD_Y+10,630,288,NIGHT);
    band(s,CARD_X,CARD_Y,628,286,PANEL);
    band(s,CARD_X,CARD_Y,628,4,accent);
    text(s,CARD_X+36,CARD_Y+30,533,if mounted{"MEOW OS     /     PROJECT VOLUME"}else{"MEOW OS     /     SESSION MEMORY"},accent);
    draw_text(s,CARD_X+36,CARD_Y+61,title,INK,2);
    text(s,CARD_X+36,CARD_Y+101,553,detail,SOFT);
    band(s,CARD_X+36,CARD_Y+128,556,48,NIGHT);
    let line=if let Some(summary)=leaving{String::from(summary.drawing)}
        else if matches!(q.request,Request::Leave){String::from(LEAVE_DETAIL)}
        else if q.editing() && q.name.is_empty(){String::from("Type a name here")}
        else {format!("Projects  /  {}",q.target())};
    let tone=if leaving.is_some_and(|x|x.at_risk){AMBER}else{INK};
    text(s,CARD_X+52,CARD_Y+148,521,&line,tone);
    if q.refused{
        text(s,CARD_X+36,CARD_Y+191,553,"Invalid or too long. Backspace clears this warning.",AMBER);
    }else if q.editing(){
        text(s,CARD_X+36,CARD_Y+191,553,"Start with a letter or digit. Up to 24 characters, - or _.",SOFT);
    }
    #[cfg(feature = "startup")]
    if mounted && matches!(q.request,Request::Leave){
        text(s,CARD_X+36,CARD_Y+191,553,"Confirming ends this mounted session and parks the system.",SOFT);
    }
    text(s,CARD_X+36,CARD_Y+237,231,"Esc   Cancel",INK);
    let c=if q.editing() && q.name.is_empty(){SOFT}else{accent};
    band(s,CARD_X+325,CARD_Y+219,267,42,SIDE);
    if q.refused{
        text(s,CARD_X+346,CARD_Y+237,235,"Check the name",AMBER);
    }else if q.editing() && q.name.is_empty(){
        text(s,CARD_X+346,CARD_Y+237,235,"Waiting for a name",c);
    }else{
        text(s,CARD_X+346,CARD_Y+237,235,&format!("Ctrl Enter   {confirm}"),c);
    }
}
