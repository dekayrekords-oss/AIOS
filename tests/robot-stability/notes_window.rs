//! Host-only service death and software window exercises. No device access.
#[path="notes_service.rs"] mod service;
use service::{DRAFT,Vault};
use aios_text_render::PixelFormat;
use aios_vfs::selected::{Broker,Fault,Grant,Right};
use desktop_apps::clients::{Server,Principal,Error,EVENTS,MAX_BYTES};
use desktop_apps::files_client::{Files,Intent as Pick};
use desktop_apps::notes_client::*;
use desktop_apps::wm::{Rect,ScreenInfo,HEAP_PIXELS};
use publication::Loss;
use std::io::Write;
const USER:u64=3;
const PATH:&str="Control loop.txt";
const NEAR:&str="Vision log.txt";
const ORIGINAL:&str="CONTROL LOOP   /   SIMULATION NOTES\n\n01   Keep the control loop independent.\n02   Use the latest complete camera frame.\n03   Stop on stale input.\n\nReview\n\nNo physical devices connected.";
const OTHER:&[u8]=b"neighbor stays unchanged\n";
const WIDTH:usize=920;
const HEIGHT:usize=542;
const MODE:PixelFormat=PixelFormat::GOP_BGR;

fn new()->Vault {Vault::seed(USER,&[(PATH,ORIGINAL.as_bytes()),(NEAR,OTHER)]).unwrap()}
fn read(v:&mut Vault,name:&str)->(File,Vec<u8>){
    let g=v.approve(Right::Read,name).unwrap();v.read(g).unwrap()
}
fn open(v:&mut Vault)->Editor {
    let g=v.approve(Right::Read,PATH).unwrap();
    Editor::open(v,Some(g)).unwrap()
}
fn cold(v:&Vault)->Vault {Vault::mount(USER,&v.image()).unwrap()}
fn edit(v:&mut Vault,s:&str)->Editor {
    let mut e=open(v);
    e.select_all();
    assert!(e.insert(s).unwrap());
    e.checkpoint(v).unwrap();
    assert!(e.dirty() && e.saved_draft());
    e
}
fn replace(v:&mut Vault,e:&mut Editor)->Result<(),Issue> {
    let g=v.approve(Right::Replace,PATH)?;
    e.save(v,g,e.target(false))
}
fn output(name:&str,data:&[u8]){
    let profile=if cfg!(debug_assertions){"checked"}else{"optimized"};
    let path=std::path::Path::new(env!("CARGO_TARGET_DIR")).join(format!("notes-{profile}-{name}"));
    let mut file=std::fs::File::create_new(path).unwrap();
    file.write_all(data).unwrap();
    file.sync_all().unwrap();
}

struct Desk {s:Server,p:Principal,n:Notes}
impl Desk {
    fn start(v:&mut Vault)->Self {
        let mut s=Server::new(ScreenInfo::new(WIDTH,HEIGHT,MODE),&HEAP_PIXELS).unwrap();
        let p=s.grant(USER,true,MAX_BYTES).unwrap();
        let full=Rect::new(0,0,WIDTH as u32,HEIGHT as u32);
        let mut f=Files::open(&mut s.endpoint(p).unwrap(),full,MODE).unwrap();
        let list=v.approve(Right::List,"").unwrap();
        s.key(13,true,0).unwrap();
        assert_eq!(v.step(&mut f,&mut s.endpoint(p).unwrap(),list),Ok(Pick::None));
        assert_eq!(f.selected().unwrap().name,PATH);
        s.key(13,true,0).unwrap();
        let request=v.step(&mut f,&mut s.endpoint(p).unwrap(),list).unwrap();
        assert!(matches!(request,Pick::Choose{right:Right::Read,..}));
        let grant=v.selected(request).unwrap();
        let e=Editor::open(v,Some(grant)).unwrap();
        assert_eq!(e.file().unwrap().revision,f.selected().unwrap().revision);
        f.close(&mut s.endpoint(p).unwrap()).unwrap();
        let n=Notes::open(&mut s.endpoint(p).unwrap(),full,MODE,e).unwrap();
        Self{s,p,n}
    }
    fn send(&mut self,v:&mut Vault,code:u16,mods:u8)->Intent {
        self.s.key(code,true,mods).unwrap();
        self.step(v)
    }
    fn step(&mut self,v:&mut Vault)->Intent {
        self.n.step(&mut self.s.endpoint(self.p).unwrap(),v).unwrap()
    }
    fn text(&mut self,v:&mut Vault,s:&str){
        for c in s.bytes() {assert_eq!(self.send(v,c.into(),0),Intent::None);}
    }
    fn ctrl(&mut self,v:&mut Vault,c:u8)->Intent {self.send(v,c.into(),CTRL)}
    fn paint(&mut self)->Vec<u8>{
        self.n.paint(&mut self.s.endpoint(self.p).unwrap()).unwrap();
        let mut data=Vec::new();
        let shown=self.s.present(|damage,words,_|{
            data.extend(words.iter().flat_map(|x|x.to_le_bytes()));damage.pixels
        });
        assert!(shown>0);
        assert_eq!(data.len(),WIDTH*HEIGHT*4);
        data
    }
    fn presented(&mut self)->bool{self.n.presented(&mut self.s.endpoint(self.p).unwrap()).unwrap()}
}

#[test]
fn actual_files_selection_keyboard_save_restart_and_smaller_rewrite(){
    let mut v=new();
    let mut d=Desk::start(&mut v);
    let original=d.n.editor().file().unwrap().revision;
    let before=v.image();
    output("unrelated-before",&before[1]);
    d.ctrl(&mut v,b'a');
    d.text(&mut v,"alpha gamma");
    d.ctrl(&mut v,b'z');
    assert_eq!(d.n.editor().text(),"alpha gamm");
    d.send(&mut v,b'z' as u16,CTRL|SHIFT);
    assert_eq!(d.n.editor().text(),"alpha gamma");
    assert_eq!(d.ctrl(&mut v,b's'),Intent::Choose(Destination::Replace(original)));
    assert_eq!(d.n.insert(&mut v,"ignored"),Err(Issue::Pending));
    d.text(&mut v,"ignored");
    let grant=v.approve(Right::Replace,PATH).unwrap();
    d.n.finish(&mut v,Some(grant)).unwrap();
    assert_eq!(d.n.editor().notice(),Notice::Saved);
    assert!(!d.n.editor().dirty());
    let saved=d.n.editor().file().unwrap().revision;
    assert!(saved!=original && original.same_object(saved));
    assert_eq!(d.ctrl(&mut v,b'w'),Intent::Closed);
    assert_eq!(d.s.used(d.p),Ok(0));
    let snapshots=v.image();
    assert_ne!(&before[0],&snapshots[0]);
    assert_eq!(&before[1..DRAFT],&snapshots[1..DRAFT]);
    output("unrelated-after",&snapshots[1]);
    drop((v,d));
    let mut v=Vault::mount(USER,&snapshots).unwrap();
    assert!(v.draft().unwrap().1.is_none());
    let d=Desk::start(&mut v);
    assert_eq!(d.n.editor().text(),"alpha gamma");
    assert_ne!(d.n.editor().file().unwrap().revision,saved);
    assert_eq!(read(&mut v,NEAR).1,OTHER);
    println!("NOTES_REOPEN bytes=11 original_object=preserved new_mount=1 draft=cleared neighbor=unchanged");
}

#[test]
fn utf8_navigation_history_oriented_selection_and_failed_transactions(){
    let mut v=new();
    let mut e=Editor::open(&mut v,None).unwrap();
    let s="a🌸b\nx\nq\u{301}r🍀\n";
    e.insert(s).unwrap();
    e.motion(UP,false);e.motion(END,false);
    e.motion(UP,false);
    assert_eq!(e.point().1,"a🌸b\nx".len());
    e.motion(DOWN,false);
    assert_eq!(e.point().1,s.len()-1);
    e.motion(LEFT,true);
    let p=e.point();
    assert_eq!(&s[p.1..p.0],"🍀");
    e.insert("日").unwrap();
    assert_eq!(e.text(),"a🌸b\nx\nq\u{301}r日\n");
    assert!(e.history(false));
    assert_eq!((e.text(),e.point()),(s,p));
    assert_eq!(e.insert("\0"),Err(Issue::Text));
    assert_eq!(e.insert(&"x".repeat(LIMIT+1)),Err(Issue::Full));
    assert!(e.history(true));
    e.delete(true).unwrap();
    assert_eq!(e.text(),"a🌸b\nx\nq\u{301}r\n");
    e.motion(HOME,false);
    e.delete(false).unwrap();
    assert!(e.text().contains("\n\u{301}r"));
    e.select_all();
    e.insert(&"ø".repeat(LIMIT/2)).unwrap();
    assert_eq!(e.insert("a"),Err(Issue::Full));
    e.checkpoint(&mut v).unwrap();
    assert_eq!(Editor::recover(&mut cold(&v)).unwrap().text().len(),LIMIT);
    e.select_all();e.delete(false).unwrap();
    for _ in 0..40 {e.insert("☃").unwrap();}
    for _ in 0..16 {assert!(e.history(false));}
    assert!(!e.history(false));
    assert_eq!(e.text(),"☃".repeat(24));
    e.insert("ab").unwrap();
    assert!(!e.history(true));
}

#[test]
fn randomized_independent_scalar_edits(){
    let mut v=new();let mut e=Editor::open(&mut v,None).unwrap();
    let mut r=5481u64;
    let mut data=Vec::<char>::new();let (mut a,mut c)=(0usize,0usize);
    for _ in 0..12000 {
        r=r.wrapping_mul(6364136223846793005).wrapping_add(1);
        let key=(r>>32)%11;
        let (l,h)=(a.min(c),a.max(c));
        match key {
            0..=3=>{
                let right=key%2!=0;let ext=key>1;
                c=if l!=h && !ext {if right{h}else{l}}
                    else if right{(c+1).min(data.len())}else{c.saturating_sub(1)};
                if !ext {a=c;}
                e.motion(if right{RIGHT}else{LEFT},ext);
            }
            4|5=>{
                let lo=if l==h && key==4 {l.saturating_sub(1)}else{l};
                let hi=if l==h && key==5 {(h+1).min(data.len())}else{h};
                data.drain(lo..hi);a=lo;c=lo;
                e.delete(key==4).unwrap();
            }
            6=>{a=0;c=data.len();e.select_all();}
            _=>{
                let ch=['a','\n','🌱','\u{301}','é','\t'][(r as usize)%6];
                if data[l..h]!=[ch] {data.splice(l..h,[ch]);c=l+1;a=c;}
                e.insert(&ch.to_string()).unwrap();
            }
        }
        let expected=data.iter().collect::<String>();
        let at=|i|data[..i].iter().map(|x|x.len_utf8()).sum::<usize>();
        assert_eq!(e.text(),expected);
        assert_eq!(e.point(),(at(a),at(c)));
    }
    println!("NOTES_SCALAR cases=12000");
}

#[test]
fn immutable_recovery_is_new_file_only_explicit_chooser_required(){
    let mut v=new();let mut d=Desk::start(&mut v);
    let read_permission=v.approve(Right::Read,PATH).unwrap();
    d.ctrl(&mut v,b'a');d.text(&mut v,"unsaved!");
    assert_eq!(d.send(&mut v,b's' as u16,CTRL|SHIFT),Intent::Choose(Destination::Create));
    assert_eq!(d.n.finish(&mut v,None),Err(Issue::Cancelled));
    let snapshot=v.image();drop((v,d));
    let mut v=Vault::mount(USER,&snapshot).unwrap();
    assert!(matches!(Editor::open(&mut v,None),Err(Issue::Recovery)));
    assert!(v.read(read_permission).is_err());
    let mut recovered=Editor::recover(&mut v).unwrap();
    assert_eq!(recovered.text(),"unsaved!");
    assert!(recovered.dirty() && recovered.saved_draft() && recovered.file().is_none());
    assert_eq!(recovered.target(false),Destination::Create);
    let prior=read(&mut v,PATH).0.revision;
    let grant=v.approve(Right::Replace,PATH).unwrap();
    assert_eq!(recovered.save(&mut v,grant,Destination::Replace(prior)),Err(Issue::Changed));
    assert!(recovered.save(&mut v,grant,Destination::Create).is_err());
    assert_eq!(v.approve(Right::Create,PATH),Err(Issue::Storage(Fault::Conflict)));
    let copy=v.approve(Right::Create,"Recovered.txt").unwrap();
    recovered.save(&mut v,copy,Destination::Create).unwrap();
    let mut check=cold(&v);
    assert_eq!(read(&mut check,PATH).1,ORIGINAL.as_bytes());
    assert_eq!(read(&mut check,"Recovered.txt").1,b"unsaved!");
    assert!(check.draft().unwrap().1.is_none());
    assert_eq!(check.image()[1],snapshot[1]);
}

#[test]
fn stale_revision_cannot_win_against_same_bytes_or_intervening_writer(){
    for latest in ["third-party change",ORIGINAL] {
        let mut v=new();
        let mut e=edit(&mut v,"draft");
        let old=e.file().unwrap().revision;
        let stale=v.approve(Right::Replace,PATH).unwrap();
        let g=v.approve(Right::Replace,PATH).unwrap();
        v.store(g,Destination::Replace(old),latest).unwrap();
        let after=v.image();
        let dest=e.target(false);
        assert_eq!(e.save(&mut v,stale,dest),Err(Issue::Storage(Fault::Conflict)));
        assert_eq!(replace(&mut v,&mut e),Err(Issue::Storage(Fault::Conflict)));
        let wrong=v.approve(Right::Replace,NEAR).unwrap();
        assert_eq!(e.save(&mut v,wrong,dest),Err(Issue::Storage(Fault::Conflict)));
        assert!(e.dirty() && e.saved_draft());
        assert_eq!(after,v.image());
        let mut check=cold(&v);
        assert_eq!(read(&mut check,PATH).1,latest.as_bytes());
        assert_eq!(Editor::recover(&mut check).unwrap().text(),"draft");
    }
}

#[test]
fn denial_retirement_expiry_full_and_wrong_service_are_non_destructive(){
    for reason in 0..6 {
        let mut v=new();
        let mut e=edit(&mut v,"pending");
        let g=v.approve(if reason==0{Right::Read}else{Right::Replace},PATH).unwrap();
        let before=v.image();
        match reason {
            1=>v.deny(g),
            2=>v.expire(),
            3=>v.read_only(),
            4=>v.space=0,
            5=>{
                let mut detached=cold(&v);
                assert_eq!(e.save(&mut detached,g,e.target(false)),Err(Issue::Owner));
                assert_eq!(detached.image(),before);
                v.deny(g);
            }
            _=>{}
        }
        let result=e.save(&mut v,g,e.target(false));
        assert!(result.is_err());
        if reason==4 {assert_eq!(result,Err(Issue::Full));}
        assert!(e.dirty() && e.saved_draft());
        assert_eq!(v.image(),before);
        let mut check=cold(&v);
        assert_eq!(read(&mut check,PATH).1,ORIGINAL.as_bytes());
        assert_eq!(Editor::recover(&mut check).unwrap().text(),"pending");
    }
}

#[test]
fn simultaneous_editors_cannot_erase_the_other_private_copy(){
    let mut v=new();
    let mut a=open(&mut v);let mut b=open(&mut v);
    a.insert("a").unwrap();a.checkpoint(&mut v).unwrap();
    b.insert("b").unwrap();
    assert_eq!(b.checkpoint(&mut v),Err(Issue::Changed));
    assert_eq!(replace(&mut v,&mut b),Err(Issue::Changed));
    assert_eq!(Editor::recover(&mut cold(&v)).unwrap().text(),a.text());
    replace(&mut v,&mut a).unwrap();
    assert_eq!(b.checkpoint(&mut v),Err(Issue::Changed));
    assert_eq!(read(&mut cold(&v),PATH).1,a.text().as_bytes());
}

#[test]
fn stable_mount_checks_all_records_and_rejects_ambiguous_bindings(){
    let mut v=new();let _e=edit(&mut v,"mine");let stable=v.image();
    assert!(matches!(Vault::mount(USER+1,&stable),Err(Issue::Owner)));
    let mut swapped=stable.clone();
    swapped.swap(0,DRAFT);
    assert!(Vault::mount(USER,&swapped).is_err());
    let mut short=stable.clone();short[0].pop();
    assert!(Vault::mount(USER,&short).is_err());
    let mut corrupt=stable.clone();
    corrupt[0].fill(0);
    assert!(Vault::mount(USER,&corrupt).is_err());
    assert!(matches!(Vault::seed(USER,&[("x",b"ok"),("x",b"same")]),Err(Issue::Storage(Fault::Conflict))));
    for leaf in ["", "..","a/b","temp.","\u{202e}txt"] {
        assert!(Vault::seed(USER,&[(leaf,b"fail")]).is_err());
    }
    for bytes in [b"\xff".as_slice(),b"\0"] {
        let mut bad=Vault::seed(USER,&[(PATH,bytes)]).unwrap();
        let g=bad.approve(Right::Read,PATH).unwrap();
        assert!(matches!(Editor::open(&mut bad,Some(g)),Err(Issue::Text)));
    }
    assert!(matches!(Broker::from_records(1,b"F",[("ok".into(),vec![0;65537])]),Err(Fault::Capacity)));
    assert!(matches!(Broker::from_records(1,b"F",(0..129).map(|i|(i.to_string(),vec![]))),Err(Fault::Capacity)));
    let mut full=Vault::seed(USER,&[("a",b""),("b",b""),("c",b""),("d",b""),("e",b""),("f",b""),("g",b""),("h",b"")]).unwrap();
    let g=full.approve(Right::Create,"excess").unwrap();
    let initial=full.image();
    assert_eq!(full.store(g,Destination::Create,"no"),Err(Issue::Full));
    assert_eq!(full.image(),initial);
}

#[test]
fn close_uses_a_fresh_visible_confirmation_keep_save_discard_and_overflow(){
    let mut v=new();let mut d=Desk::start(&mut v);
    d.text(&mut v,"A");
    let edited=d.n.editor().text().to_owned();
    let win=d.n.receipt().window;
    d.s.request_close(win).unwrap();
    d.s.key(13,true,CTRL).unwrap();
    assert_eq!(d.step(&mut v),Intent::Confirm);
    assert!(!d.presented());
    assert_eq!(d.ctrl(&mut v,13),Intent::Confirm);
    d.paint();
    d.s.key(13,true,CTRL).unwrap();
    assert!(d.presented());
    assert_eq!(d.step(&mut v),Intent::None);
    assert_eq!(d.n.insert(&mut v,"x"),Err(Issue::Pending));
    for _ in 0..=EVENTS {d.s.key(13,true,CTRL).unwrap();}
    assert_eq!(d.step(&mut v),Intent::None);
    assert_eq!(d.n.editor().notice(),Notice::LostKeys);
    assert_eq!(d.n.editor().text(),edited);
    assert!(d.n.editor().dirty());
    assert_eq!(d.ctrl(&mut v,b'w'),Intent::Confirm);
    d.paint();assert!(d.presented());
    assert_eq!(d.send(&mut v,27,0),Intent::None);
    assert!(!d.n.confirming());
    assert_eq!(d.ctrl(&mut v,b'w'),Intent::Confirm);
    d.paint();assert!(d.presented());
    assert_eq!(d.ctrl(&mut v,b's'),Intent::Choose(d.n.editor().target(false)));
    let g=v.approve(Right::Replace,PATH).unwrap();
    d.n.finish(&mut v,Some(g)).unwrap();
    assert!(!d.n.editor().dirty());
    d.text(&mut v,"B");
    assert_eq!(d.ctrl(&mut v,b'w'),Intent::Confirm);
    d.paint();assert!(d.presented());
    d.s.key(13,true,CTRL).unwrap();d.s.key(13,true,CTRL).unwrap();
    assert_eq!(d.step(&mut v),Intent::Confirm);
    d.paint();assert!(d.presented());
    assert_eq!(d.ctrl(&mut v,13),Intent::Closed);
    assert_eq!(d.n.step(&mut d.s.endpoint(d.p).unwrap(),&mut v),Err(Error::Stale));
    assert_eq!(d.s.used(d.p),Ok(0));
    let mut remount=cold(&v);
    assert_eq!(read(&mut remount,PATH).1,edited.as_bytes());
    assert!(remount.draft().unwrap().1.is_none());
}

#[test]
fn cannot_silently_close_when_draft_is_full_and_undo_clears_the_right_draft(){
    let mut v=new();
    let mut d=Desk::start(&mut v);
    d.text(&mut v,"!");
    let before=v.image();
    v.draft_space=0;
    assert_eq!(d.send(&mut v,63,0),Intent::Report(Issue::Full));
    assert_eq!(d.n.editor().text(),format!("!?{ORIGINAL}"));
    assert!(!d.n.editor().saved_draft());
    assert_eq!(d.ctrl(&mut v,b'w'),Intent::Confirm);
    d.paint();assert!(d.presented());
    assert_eq!(d.ctrl(&mut v,13),Intent::Report(Issue::Full));
    assert!(d.s.used(d.p).unwrap()>0);
    assert_eq!(before,v.image());
    assert_eq!(Editor::recover(&mut cold(&v)).unwrap().text(),format!("!{ORIGINAL}"));
    v.draft_space=4096;
    d.ctrl(&mut v,b'z');d.ctrl(&mut v,b'z');
    assert!(!d.n.editor().dirty());
    assert!(v.draft().unwrap().1.is_none());
    assert_eq!(d.ctrl(&mut v,b'w'),Intent::Closed);
}

#[test]
fn every_file_draft_and_cleanup_cut_restarts_with_original_or_exact_new_document(){
    let target="Nøtes🍀".repeat(337);
    let mut refv=new();
    let mut e=edit(&mut refv,&target);
    let draft=refv.count(DRAFT);
    replace(&mut refv,&mut e).unwrap();
    let (file,clear)=(refv.count(0),refv.count(DRAFT)-draft);
    assert!(draft>18 && file>18 && clear>10);
    let (mut cases,mut old,mut new_count)=(0,0,0);
    for (phase,limit) in [draft,file,clear].into_iter().enumerate() {
        for at in 0..limit {
            for loss in [Loss::Before,Loss::After,Loss::Prefix(17),Loss::Prefix(175),Loss::Subset(0xaaaaa)] {
                let mut v=new();
                let original=v.image();
                let mut note=open(&mut v);
                note.select_all();note.insert(&target).unwrap();
                if phase==0 {
                    v.arm(DRAFT,at,loss);
                    assert_eq!(note.checkpoint(&mut v),Err(Issue::Uncertain));
                } else {
                    note.checkpoint(&mut v).unwrap();
                    v.arm(if phase==1 {0}else{DRAFT},at,loss);
                    let r=replace(&mut v,&mut note);
                    if phase==1 {
                        assert_eq!(r,Err(Issue::Uncertain));
                        assert!(note.dirty());
                    } else {
                        r.unwrap();assert!(!note.dirty());assert_eq!(note.notice(),Notice::Retained);
                    }
                }
                assert!(!v.live());
                assert!(v.approve(Right::Read,PATH).is_err() && v.draft().is_err());
                let stable=v.image();drop((v,note));
                assert_eq!(&original[1..DRAFT],&stable[1..DRAFT]);
                for i in 0..=DRAFT {
                    let n=stable[i].len();
                    assert_eq!(stable[i][n-512..],original[i][n-512..]);
                }
                let mut v=Vault::mount(USER,&stable).unwrap();
                let data=read(&mut v,PATH).1;
                let private=v.draft().unwrap().1;
                assert!(data==ORIGINAL.as_bytes() || data==target.as_bytes());
                if data==ORIGINAL.as_bytes(){old+=1;}else{new_count+=1;}
                if phase==0 {assert_eq!(data,ORIGINAL.as_bytes());}
                if phase==1 {assert_eq!(private.as_deref(),Some(target.as_bytes()));}
                if phase==2 {assert_eq!(data,target.as_bytes());}
                if let Some(bytes)=private {
                    assert_eq!(bytes,target.as_bytes());
                    assert_eq!(Editor::recover(&mut v).unwrap().text(),target);
                }
                assert_eq!(read(&mut v,NEAR).1,OTHER);
                cases+=1;
            }
        }
    }
    assert_eq!(cases,5*(draft+file+clear));
    assert!(old>0 && new_count>0);
    println!("NOTES_CUTS cases={cases} draft={draft} file={file} clear={clear} old={old} new={new_count}");
}

#[test]
fn real_window_synthetic_edit_and_before_close(){
    let mut v=new();
    let mut d=Desk::start(&mut v);
    for _ in 0..6 {d.send(&mut v,DOWN,0);}
    d.send(&mut v,END,0);
    d.text(&mut v," the replay before the next run.");
    for _ in 0..9 {d.send(&mut v,LEFT,SHIFT);}
    let e=d.n.editor();
    let (a,b)=e.point();
    assert_eq!(&e.text()[b..a],"next run.");
    assert!(e.dirty() && e.saved_draft());
    let edit=d.paint();
    assert_eq!(d.ctrl(&mut v,b'w'),Intent::Confirm);
    let prompt=d.paint();
    assert!(d.presented());
    assert_ne!(prompt,edit);
    d.send(&mut v,27,0);
    assert_eq!(d.paint(),edit);
    output("edit.bgrx",&edit);
    output("confirm.bgrx",&prompt);
}
