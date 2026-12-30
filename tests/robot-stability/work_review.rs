//! Host work profile. Advice stays inert. This trusted side alone holds
//! the read/replace pair, the authority for the current assistant epoch
//! and the proof that every visible page was successfully transferred.
use aios_text_render::{PixelFormat,Surface};
use aios_vfs::selected::Grant;
use change_preview::{Question,Problem,WIDTH,HEIGHT};
use project_reader::{Inspector,Citation};
use vault::{Vault,review::{Review,Painted,Outcome,Key}};
use work_shell::{Desk,Permit};
use desktop_apps::notes_client::Home;

pub struct Pending {
    session:Permit,
    preview:Review,
    shown:Option<Painted>,
    seen:u64,
    input:u64,
}
fn clear(d:&Desk,v:&mut Vault)->bool{
    !d.modal() && d.editor().map_or(true,|e|!e.dirty()) && matches!(v.draft(),Ok((_,None)))
}
impl Pending {
    pub fn start(d:&mut Desk,v:&mut Vault,s:&Inspector,read:Grant,write:Grant,c:&Citation,now:u64)
        ->Result<(Self,Question),Problem>{
        if !clear(d,v){return Err(Problem::Stale);}
        let session=d.issue(v,now).ok_or(Problem::Unavailable)?;
        let mut preview=Review::default();
        let q=preview.invite(v,s,read,write,c,now)?;
        Ok((Self{session,preview,shown:None,seen:now,input:d.counts().submitted},q))
    }
    fn check(&mut self,d:&mut Desk,v:&mut Vault,now:u64)->Result<(),Problem>{
        if !d.valid(v,now,&self.session) || now<self.seen || !clear(d,v)
            || d.counts().submitted!=self.input {
            self.shown=None;self.preview.clear();return Err(Problem::Stale);
        }
        self.seen=now;Ok(())
    }
    pub fn offer(&mut self,d:&mut Desk,v:&mut Vault,s:&Inspector,c:&Citation,wire:&[u8],
                 text:&str,now:u64)->Result<(),Problem>{
        self.check(d,v,now)?;
        self.shown=None;
        self.preview.suggest(v,s,c,wire,text,now)
    }
    pub fn show(&mut self,d:&mut Desk,v:&mut Vault,s:&Inspector,now:u64,
                pixels:&mut [u32],transfer:impl FnOnce(&[u32])->usize)->Result<bool,Problem>{
        pixels.fill(0);
        self.shown=None;
        self.check(d,v,now)?;
        if pixels.len()!=WIDTH*HEIGHT{return Err(Problem::Unseen);}
        let mut target=Surface::new(pixels,WIDTH,HEIGHT,WIDTH,PixelFormat::GOP_BGR)
            .map_err(|_|Problem::Unseen)?;
        let proof=self.preview.draw(v,s,&mut target,now)?;
        if transfer(pixels)!=pixels.len() {self.preview.clear();pixels.fill(0);return Err(Problem::Unseen);}
        let last=proof.last();
        self.shown=Some(proof);
        Ok(last)
    }
    pub fn press(&mut self,d:&mut Desk,v:&mut Vault,s:&Inspector,key:Key,now:u64)->Result<Outcome,Problem>{
        self.check(d,v,now)?;
        let proof=self.shown.take().ok_or(Problem::Unseen)?;
        self.preview.choose(v,s,proof,key,now)
    }
}
