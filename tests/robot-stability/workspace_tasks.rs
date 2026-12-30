use aios_vfs::selected::Right;
use desktop_apps::{notes_client::{CTRL,Issue,Home,RIGHT},clients::{MAX_BYTES,Error},wm::HEAP_PIXELS};
use vault::Vault;
use work_shell::*;
use std::io::Write;
const NAME:&str="control.txt";
const DOC:&[u8]=b"CONTROL LOOP\nUse the latest complete frame.\nNever move on stale input.";
fn fresh()->(Vault,Desk){
    let mut v=Vault::seed(7,&[(NAME,DOC),("vision.txt",b"unchanged")]).unwrap();
    let list=v.approve(Right::List,"").unwrap();
    let d=Desk::new(&v,list,&HEAP_PIXELS,MAX_BYTES).unwrap();
    (v,d)
}
fn key(d:&mut Desk,v:&mut Vault,k:u16,m:u8)->Effect{d.input(v,10,Input::Press(k,m)).unwrap()}
fn launch(d:&mut Desk,v:&mut Vault,a:App)->Effect{key(d,v,49+a as u16,ALT)}
fn close(d:&mut Desk,v:&mut Vault)->Effect{key(d,v,b'w'.into(),CTRL)}
fn hide(d:&mut Desk,v:&mut Vault)->Effect{key(d,v,b'm'.into(),ALT)}
fn touch(d:&mut Desk,v:&mut Vault,x:i32,y:i32,down:bool)->Effect{
    d.input(v,10,Input::Pointer(x,y,down)).unwrap()
}
fn click(d:&mut Desk,v:&mut Vault,x:i32,y:i32)->Effect{
    touch(d,v,x,y,true);touch(d,v,x,y,false)
}
fn frame(d:&mut Desk,v:&mut Vault)->Vec<u32>{
    let mut out=Vec::new();
    d.present(v,10,|f|{out.extend_from_slice(f);f.len()}).unwrap();
    assert_eq!(out.len(),W*H);d.verify_focus().unwrap();
    out
}
fn export(tag:&str,words:&[u32]){
    let mode=if cfg!(debug_assertions){"checked"}else{"optimized"};
    let path=std::path::Path::new(env!("CARGO_TARGET_DIR")).join(format!("shell-{tag}-{mode}.bgrx"));
    let data:Vec<_>=words.iter().flat_map(|w|w.to_le_bytes()).collect();
    let mut f=std::fs::File::options().write(true).create_new(true).open(path).unwrap();
    f.write_all(&data).unwrap();f.sync_all().unwrap();
}
fn wire(seq:u64,t:u64,flags:u32)->[u8;48]{
    let mut b=[0;48];b[..4].copy_from_slice(b"MON1");
    b[4..12].copy_from_slice(&seq.to_le_bytes());b[12..20].copy_from_slice(&t.to_le_bytes());
    for (n,k) in [8u32,352,4341,16384,51624,131072,flags].into_iter().enumerate(){
        b[n*4+20..n*4+24].copy_from_slice(&k.to_le_bytes());
    }
    b
}

#[test]
fn launch_restore_minimize_close_preserve_pixels_and_retire_each_owner(){
    let (mut v,mut d)=fresh();
    for mode in 0..2{
        let before=frame(&mut d,&mut v);
        for a in APPS {
            assert_eq!(d.tile(a).state,LaunchState::Closed);
            let activate=|w:&mut Desk,b:&mut Vault|if mode==0 {launch(w,b,a)}
                else{click(w,b,170+178*a as i32,33)};
            assert_eq!(activate(&mut d,&mut v),Effect::Open(a));
            let original=frame(&mut d,&mut v);
            assert_ne!(original,before);
            assert_eq!(d.focus(),Some(a));
            let r=d.receipt(a).unwrap();
            assert_eq!(activate(&mut d,&mut v),Effect::Focus(a));
            let shown=frame(&mut d,&mut v);
            assert_eq!(original,shown);
            let hidden=if mode==0{hide(&mut d,&mut v)}else{click(&mut d,&mut v,821,675)};
            assert_eq!(hidden,Effect::Hidden(a));
            assert_eq!(d.tile(a).state,LaunchState::Hidden);
            frame(&mut d,&mut v);
            assert_eq!(activate(&mut d,&mut v),Effect::Focus(a));
            assert_eq!(d.receipt(a),Some(r));
            assert_eq!(frame(&mut d,&mut v),original);
        }
        assert_eq!(d.resources().unwrap().0,5);
        for a in APPS.into_iter().rev(){
            assert_eq!(d.focus(),Some(a));
            let gone=if mode==0{close(&mut d,&mut v)}else{click(&mut d,&mut v,988,675)};
            assert_eq!(gone,Effect::Closed(a));
            assert_eq!(d.receipt(a),None);
            frame(&mut d,&mut v);
        }
        assert_eq!(before,frame(&mut d,&mut v));
        assert_eq!(d.resources().unwrap(),(0,0));
    }
    println!("SHELL_LIFE entries=5 paths=2 restored=10 focus_errors=0 outstanding=0");
}
#[test]
fn covered_click_drag_across_notes_release_outside_and_single_delivery(){
    let (mut v,mut d)=fresh();
    launch(&mut d,&mut v,App::Notes);
    key(&mut d,&mut v,b'Z'.into(),0);
    assert!(d.tile(App::Notes).dirty);
    launch(&mut d,&mut v,App::Canvas);
    let before=frame(&mut d,&mut v);
    let r=App::Canvas.client();
    let x=r.x+12;let y=r.y+62;
    let n=d.counts().delivered;
    for (i,j,k)in[(1,1,true),(17,9,true),(35,27,true),(-500,33,true),(i32::MIN,i32::MAX,false)]{
        assert_eq!(touch(&mut d,&mut v,x.saturating_add(i),y.saturating_add(j),k),Effect::Received(App::Canvas));
    }
    assert_eq!(d.counts().delivered,[n[0],n[1],n[2]+5,n[3],n[4]]);
    assert_eq!(d.marks()[0]&1,1);
    assert_ne!(d.marks()[3]&16,0);
    assert_eq!(d.focus(),Some(App::Canvas));assert_eq!(d.editor().unwrap().text(),"Z");
    let drawn=frame(&mut d,&mut v);assert_ne!(before,drawn);
    hide(&mut d,&mut v);assert_eq!(d.focus(),Some(App::Notes));
    launch(&mut d,&mut v,App::Canvas);assert_eq!(frame(&mut d,&mut v),drawn);
    key(&mut d,&mut v,RIGHT,0);key(&mut d,&mut v,32,0);
    assert_ne!(frame(&mut d,&mut v),drawn);
    assert_eq!(key(&mut d,&mut v,9,ALT),Effect::Focus(App::Notes));
    key(&mut d,&mut v,b'X'.into(),0);
    assert_eq!(d.editor().unwrap().text(),"ZX");
    let keypress=frame(&mut d,&mut v);
    click(&mut d,&mut v,700,295);
    assert_eq!(d.focus(),Some(App::Notes));
    assert_eq!(keypress,frame(&mut d,&mut v));
    let c=d.counts();
    assert_eq!(c.submitted,c.shell+c.delivered.iter().sum::<u64>()+c.refused);
    assert_eq!(c.refused,0);
    println!("SHELL_ROUTE submitted={} routed={} shell={} refused=0 unexplained=0",c.submitted,c.delivered.iter().sum::<u64>(),c.shell);
}
#[test]
fn dirty_notes_modal_and_short_transfers_stay_in_the_original_window(){
    let(mut v,mut d)=fresh();
    launch(&mut d,&mut v,App::Files);launch(&mut d,&mut v,App::Notes);
    key(&mut d,&mut v,65,0);let snap=v.image();
    assert_eq!(close(&mut d,&mut v),Effect::Received(App::Notes));
    assert!(d.modal());
    assert_eq!(d.present(&mut v,10,|s|s.len()-1),Err(Fault::Transfer));
    assert_eq!(d.input(&mut v,10,Input::Press(13,CTRL)),Err(Fault::Busy));
    frame(&mut d,&mut v);frame(&mut d,&mut v);
    click(&mut d,&mut v,150,19);assert_eq!(d.focus(),Some(App::Notes));
    key(&mut d,&mut v,27,0);
    assert!(!d.modal());assert_eq!(snap,v.image());assert_eq!(d.editor().unwrap().text(),"A");
    close(&mut d,&mut v);frame(&mut d,&mut v);frame(&mut d,&mut v);
    assert_eq!(key(&mut d,&mut v,13,CTRL),Effect::Closed(App::Notes));
    assert!(v.draft().unwrap().1.is_none());
    assert_eq!(d.focus(),Some(App::Files));d.verify_focus().unwrap();
}
#[test]
fn picker_keeps_exact_selection_and_reports_conflicts(){
    let(mut v,mut d)=fresh();
    let snap=v.image();
    launch(&mut d,&mut v,App::Files);
    key(&mut d,&mut v,13,0);
    let Effect::Access(pick)=key(&mut d,&mut v,13,0)else{panic!()};
    let other=v.approve(Right::Read,"vision.txt").unwrap();
    assert_eq!(d.open_choice(&mut v,&pick,other),Err(Fault::Conflict));
    let r=v.selected(pick.clone()).unwrap();
    assert_eq!(d.open_choice(&mut v,&pick,r),Ok(Effect::Open(App::Notes)));
    assert_eq!(d.editor().unwrap().text().as_bytes(),DOC);
    key(&mut d,&mut v,b'a'.into(),CTRL); key(&mut d,&mut v,b'Q'.into(),0);
    assert!(matches!(key(&mut d,&mut v,b's'.into(),CTRL),Effect::Destination(_)));
    assert_eq!(d.input(&mut v,10,Input::Press(51,ALT)),Err(Fault::Busy));
    key(&mut d,&mut v,27,0);
    assert!(!d.modal());assert_eq!(v.image()[0],snap[0]);
    key(&mut d,&mut v,b's'.into(),CTRL);
    let w=v.approve(Right::Replace,NAME).unwrap();
    d.finish(&mut v,Some(w)).unwrap();
    assert_eq!(snap[1],v.image()[1]);assert!(!d.tile(App::Notes).dirty);
    assert_eq!(close(&mut d,&mut v),Effect::Closed(App::Notes));
    assert_eq!(d.open_choice(&mut v,&pick,r),Err(Fault::Service(Issue::Storage(aios_vfs::selected::Fault::Stale))));
    let mut cold=Vault::mount(7,&v.image()).unwrap();
    let g=cold.approve(Right::Read,NAME).unwrap();
    assert_eq!(cold.read(g).unwrap().1,b"Q");
}

fn allow(d:&mut Desk,v:&mut Vault)->Permit{
    assert_eq!(key(d,v,13,0),Effect::Policy(Verdict::Asked));
    frame(d,v);
    assert_eq!(key(d,v,13,CTRL),Effect::Policy(Verdict::Enabled));
    d.issue(v,10).unwrap()
}
#[test]
fn approval_requires_present_and_off_cancels_outstanding_and_future_admission(){
    let (mut v,mut d)=fresh();
    launch(&mut d,&mut v,App::Settings);
    assert!(d.issue(&v,10).is_none());
    assert_eq!(key(&mut d,&mut v,13,0),Effect::Policy(Verdict::Denied));
    assert!(d.refresh(10,&wire(1,10,6)));
    key(&mut d,&mut v,13,0);
    assert_eq!(d.present(&mut v,10,|_|0),Err(Fault::Transfer));
    assert_eq!(key(&mut d,&mut v,13,CTRL),Effect::Policy(Verdict::Denied));
    assert!(!d.local());
    for (k,m) in [(49,ALT),(13,0),(13,CTRL|1),(27,0),(b'w'.into(),CTRL)]{
        key(&mut d,&mut v,13,0);frame(&mut d,&mut v);
        assert_eq!(key(&mut d,&mut v,k,m),Effect::Policy(Verdict::Kept));
        assert_eq!(d.focus(),Some(App::Settings));assert!(!d.local());
    }
    let first=allow(&mut d,&mut v);
    assert!(d.valid(&v,10,&first));
    key(&mut d,&mut v,13,0);frame(&mut d,&mut v);
    assert_eq!(key(&mut d,&mut v,13,CTRL),Effect::Policy(Verdict::Disabled));
    assert!(d.issue(&v,10).is_none()&&!d.valid(&v,10,&first));
    let second=allow(&mut d,&mut v);
    assert!(d.valid(&v,10,&second)&&!d.valid(&v,10,&first));
    let (v2,mut d2)=fresh();
    assert!(!d2.valid(&v2,10,&second));
    assert!(!d.valid(&v2,10,&second));assert!(!d.local()&&!d.valid(&v,10,&second));
    println!("SHELL_POLICY failed_transfer=1 cancelled=5 stale=3 implicit=0");
}
#[test]
fn clicking_covered_controls_dragging_between_buttons_and_disconnect_cannot_confirm(){
    let (mut v,mut d)=fresh();
    assert!(d.refresh(10,&wire(1,10,6)));
    launch(&mut d,&mut v,App::Settings);launch(&mut d,&mut v,App::Monitor);
    let r=App::Settings.client();let (x,y)=(r.x+356,r.y+245);
    frame(&mut d,&mut v);
    click(&mut d,&mut v,x,y);
    assert!(!d.awaiting() && !d.local());
    assert_eq!(d.focus(),Some(App::Monitor));
    click(&mut d,&mut v,r.x+42,y);
    assert_eq!(d.focus(),Some(App::Settings));
    assert!(!d.awaiting());
    frame(&mut d,&mut v);
    assert_eq!(click(&mut d,&mut v,x,y),Effect::Policy(Verdict::Asked));
    let seen=frame(&mut d,&mut v);export("policy",&seen);
    touch(&mut d,&mut v,r.x+45,y,true);touch(&mut d,&mut v,x,y,false);
    assert!(d.awaiting()&&!d.local());
    touch(&mut d,&mut v,x,y,true);
    d.input(&mut v,10,Input::Disconnect).unwrap();
    assert!(!d.awaiting()&&!d.local());
    frame(&mut d,&mut v);touch(&mut d,&mut v,x,y,false);
    assert!(!d.local());click(&mut d,&mut v,x,y);frame(&mut d,&mut v);
    assert_eq!(click(&mut d,&mut v,x,y),Effect::Policy(Verdict::Enabled));
}
#[test]
fn stats_expire_or_die_closed_without_affecting_notes_or_the_keyboard(){
    let (mut v,mut d)=fresh();
    launch(&mut d,&mut v,App::Settings);
    assert!(d.refresh(10,&wire(1,9,6)));
    let p=allow(&mut d,&mut v);
    assert!(d.valid(&v,1009,&p));
    assert!(!d.valid(&v,1010,&p));assert_eq!(d.health(),Health::Stale);
    assert!(!d.refresh(1010,&wire(2,11,0)[..17]));assert_eq!(d.health(),Health::Invalid);
    assert!(d.refresh(1011,&wire(3,1011,3)));assert_eq!(d.health(),Health::Down);
    let m=d.metrics().unwrap();assert!(m.read_only&&m.files&&!m.worker);
    assert_eq!(d.input(&mut v,1011,Input::Press(13,0)),Ok(Effect::Policy(Verdict::Denied)));
    assert_eq!(d.input(&mut v,1012,Input::Press(50,ALT)),Ok(Effect::Open(App::Notes)));
    assert_eq!(d.input(&mut v,1013,Input::Press(77,0)),Ok(Effect::Received(App::Notes)));
    assert_eq!(d.editor().unwrap().text(),"M");
    assert!(d.refresh(1014,&wire(4,1014,6)));assert!(!d.local());
    assert_eq!(d.input(&mut v,1,Input::Press(78,0)),Err(Fault::Clock));
    assert_eq!(d.health(),Health::Clock);assert_eq!(d.editor().unwrap().text(),"M");
    d.verify_focus().unwrap();
}
#[test]
fn rejects_invalid_flags_counts_totals_clock_order_and_every_short_packet(){
    let (_,mut d)=fresh();
    let valid=wire(1,10,6);
    for n in 0..48{assert!(!d.refresh(10,&valid[..n]));}
    assert!(!d.refresh(10,&[0u8;49]));
    for (i,k) in [(0,0u32),(4,0),(20,0),(20,4097),(24,1001),(28,u32::MAX),(32,0),
        (36,131073),(40,0),(44,8),(44,u32::MAX)]{
        let mut bad=valid;bad[i..i+4].copy_from_slice(&k.to_le_bytes());
        assert!(!d.refresh(10,&bad));assert!(d.metrics().is_none());assert_eq!(d.health(),Health::Invalid);
    }
    assert!(d.refresh(10,&valid));
    for b in [valid,wire(2,11,6),wire(3,9,6)]{
        assert!(!d.refresh(10,&b));assert!(d.metrics().is_none());assert_eq!(d.health(),Health::Stale);
    }
    assert!(d.refresh(10,&wire(4,10,7)));
    assert!(!d.refresh(1011,&wire(5,10,6)));
    println!("SHELL_INVALID shape=49 range=11 time=4 stale_values=0");
}
#[test]
fn empty_quota_recovers_every_failed_launch_and_keeps_the_bar(){
    let (mut v,_)=fresh();
    let list=v.approve(Right::List,"").unwrap();
    let mut d=Desk::new(&v,list,&HEAP_PIXELS,4096).unwrap();
    for _ in 0..10 {for a in APPS {
        let z=d.input(&mut v,10,Input::Press(49+a as u16,ALT));
        assert_eq!(z,Err(Fault::Surface(Error::Exhausted)));
        assert_eq!(d.notice(),Some(Fault::Surface(Error::Exhausted)));
        assert_eq!(d.resources().unwrap(),(0,0));
    }}
    let shown=frame(&mut d,&mut v);
    assert!(shown[(H-30)*W..(H-10)*W].iter().any(|&x|x!=0));
    assert_eq!(d.counts().refused,50);
}
#[test]
fn monitor_replaces_live_values_on_error_and_private_content_on_user_switch(){
    let (mut v,mut d)=fresh();
    let (mut other,_)=fresh();
    assert!(d.refresh(10,&wire(1,2,6)));
    launch(&mut d,&mut v,App::Files);key(&mut d,&mut v,13,0);
    launch(&mut d,&mut v,App::Monitor);
    let r=App::Monitor.client();let live=frame(&mut d,&mut v);export("monitor",&live);
    let mut bad=wire(2,10,6);bad[20..24].fill(0);
    assert!(!d.refresh(10,&bad));let gone=frame(&mut d,&mut v);export("missing",&gone);
    let n=|x:i32,y:i32|(y+r.y)as usize*W+(x+r.x)as usize;
    assert_ne!(live[n(50,118)],gone[n(50,118)]);
    assert_eq!(gone[n(50,118)],gone[n(50,316)]);
    let mut cleared=Vec::new();
    assert_eq!(d.present(&mut other,10,|f|{cleared=f.to_vec();f.len()}),Err(Fault::Service(Issue::Owner)));
    assert!(cleared[110*W..].iter().all(|&p|p==0));
    assert_eq!(frame(&mut d,&mut v).len(),W*H);
    assert!(!d.local());
}
