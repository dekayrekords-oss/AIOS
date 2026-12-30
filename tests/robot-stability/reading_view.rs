//! Treat the reading view as an external client of the public host desk.
use aios_vfs::selected::Right;
use desktop_apps::{wm::HEAP_PIXELS,clients::MAX_BYTES,files_client::Notice,
    notes_client::{Home,Issue,CTRL,SHIFT,LEFT,RIGHT}};
use vault::Vault;
use work_shell::{Desk,Effect,Input,Fault,App,ALT,APPS,Verdict,access::*};
use std::io::Write;

const TEXT:&str="Field notes\nUse the latest complete frame.\nKeep manual control.";
fn start()->(Vault,Desk){
    let mut v=Vault::seed(7,&[("control.txt",TEXT.as_bytes()),("next.txt",b"next object")]).unwrap();
    let list=v.approve(Right::List,"").unwrap();
    let d=Desk::new(&v,list,&HEAP_PIXELS,MAX_BYTES).unwrap();
    (v,d)
}
fn active(d:&mut Desk,v:&mut Vault,a:App){
    assert_eq!(d.input(v,10,Input::Press(49+a as u16,ALT)),Ok(Effect::Open(a)));
}
fn size()->Size{Size::new(640,360,Scale::Double).unwrap()}
fn show(r:&mut Reader<'_>,v:&mut Vault)->Presentation{
    r.show(v,10,size(),|p|p.len()).unwrap()
}
fn send(r:&mut Reader<'_>,v:&mut Vault,req:Request<'_>)->Result<Effect,Fault>{
    let before=show(r,v);
    r.input(v,10,&before.ticket,req)
}
fn press(r:&mut Reader<'_>,v:&mut Vault,k:u16,m:u8)->Effect{
    send(r,v,Request::Key(k,m)).unwrap()
}
fn capture(r:&mut Reader<'_>,v:&mut Vault,tag:&str,w:usize,h:usize,s:Scale)->Tree{
    let mode=if cfg!(debug_assertions){"checked"}else{"optimized"};
    let target=std::path::Path::new(env!("CARGO_TARGET_DIR")).join(format!("access-{tag}-{mode}"));
    r.show(v,10,Size::new(w,h,s).unwrap(),|words|{
        let data:Vec<_>=words.iter().flat_map(|w|w.to_le_bytes()).collect();
        assert_eq!(data.len(),w*h*4);
        let mut f=std::fs::File::options().write(true).create_new(true).open(target).unwrap();
        f.write_all(&data).unwrap();f.sync_all().unwrap();words.len()
    }).unwrap().tree
}
fn pick(d:&mut Desk,v:&mut Vault){
    active(d,v,App::Files);
    d.input(v,10,Input::Press(13,0)).unwrap();
    let Ok(Effect::Access(x))=d.input(v,10,Input::Press(13,0))else{panic!()};
    assert_eq!(d.files().unwrap().notice(),Some(Notice::Confirmation));
    let wrong=v.approve(Right::Read,"next.txt").unwrap();
    assert_eq!(d.open_choice(v,&x,wrong),Err(Fault::Conflict));
    assert_eq!(d.files().unwrap().notice(),Some(Notice::Confirmation));
    let right=v.selected(x.clone()).unwrap();
    assert_eq!(d.open_choice(v,&x,right),Ok(Effect::Open(App::Notes)));
    assert_eq!(d.files().unwrap().notice(),None);
}
fn ready(d:&mut Desk){
    let mut b=[0;48];b[..4].copy_from_slice(b"MON1");
    b[4..12].copy_from_slice(&1u64.to_le_bytes());b[12..20].copy_from_slice(&10u64.to_le_bytes());
    for (i,n)in [8u32,352,4341,16384,51624,131072,6].into_iter().enumerate(){
        b[20+4*i..24+4*i].copy_from_slice(&n.to_le_bytes());
    }
    assert!(d.refresh(10,&b));
}

#[test]
fn tab_visits_every_control_once_and_reverses(){
    let mut visited=0;
    for item in [None,Some(App::Files),Some(App::Notes),Some(App::Canvas),Some(App::Monitor),Some(App::Settings)]{
        let (mut v,mut d)=start();
        ready(&mut d);
        if let Some(a)=item{active(&mut d,&mut v,a);}
        let mut r=d.reader(&v).unwrap();
        let t=show(&mut r,&mut v).tree;
        assert_eq!(t.focus,0);
        assert!(!t.name.is_empty());
        assert!(t.actions.iter().all(|a|a.role==Role::Button && !a.name.is_empty() && !a.shortcut.is_empty()));
        for a in APPS{assert!(t.actions.iter().any(|n|n.name==a.title()));}
        for i in 1..=t.actions.len(){
            press(&mut r,&mut v,9,0);
            let current=show(&mut r,&mut v).tree;
            assert_eq!(current.focus,i);assert_eq!(current.focused(),Some(&t.actions[i-1]));
            assert!(current.announce().contains(t.actions[i-1].name));visited+=1;
        }
        press(&mut r,&mut v,9,0);
        assert_eq!(show(&mut r,&mut v).tree.focus,0);
        for i in (0..=t.actions.len()).rev(){
            press(&mut r,&mut v,9,SHIFT);
            assert_eq!(show(&mut r,&mut v).tree.focus,i);
        }
        drop(r);assert_eq!(d.focus(),item);d.verify_focus().unwrap();
    }
    assert!(visited>=60);println!("READ_FOCUS windows=6 actions={visited} directions=2");
}

#[test]
fn shell_canvas_files_and_monitor_use_existing_routes(){
    let (mut v,mut d)=start();ready(&mut d);
    let mut r=d.reader(&v).unwrap();
    for _ in 0..3{press(&mut r,&mut v,9,0);}
    assert_eq!(show(&mut r,&mut v).tree.focused().unwrap().name,"Canvas");
    assert_eq!(press(&mut r,&mut v,13,0),Effect::Open(App::Canvas));
    press(&mut r,&mut v,RIGHT,0);press(&mut r,&mut v,32,0);
    let t=show(&mut r,&mut v).tree;assert_eq!(t.role,Role::Grid);
    assert_eq!(t.value,"Column 18 row 13 marked");
    press(&mut r,&mut v,52,ALT);
    let t=show(&mut r,&mut v).tree;
    assert_eq!(t.role,Role::Readout);assert!(t.value.contains("35.2%"));
    assert_eq!(press(&mut r,&mut v,109,ALT),Effect::Hidden(App::Monitor));
    assert_eq!(press(&mut r,&mut v,52,ALT),Effect::Focus(App::Monitor));
    assert_eq!(press(&mut r,&mut v,119,CTRL),Effect::Closed(App::Monitor));
    press(&mut r,&mut v,49,ALT);
    press(&mut r,&mut v,13,0);
    assert_eq!(show(&mut r,&mut v).tree.value,"control.txt");
    press(&mut r,&mut v,106,0);assert_eq!(show(&mut r,&mut v).tree.value,"next.txt");
    assert!(matches!(press(&mut r,&mut v,13,0),Effect::Access(_)));
    drop(r);d.verify_focus().unwrap();
    assert_eq!(d.marks()[12],1<<17);
}

#[test]
fn input_composition_unicode_and_same_focus_clipboard(){
    let (mut v,mut d)=start();active(&mut d,&mut v,App::Notes);
    let mut r=d.reader(&v).unwrap();let before=v.image();
    let sample="A界e\u{301} 🐾 אבجد \u{200f}ס";
    assert_eq!(send(&mut r,&mut v,Request::Preedit("e")),Ok(Effect::Shell));
    send(&mut r,&mut v,Request::Preedit(sample)).unwrap();
    let info=show(&mut r,&mut v).tree;
    assert_eq!(info.role,Role::Composition);assert!(info.modal);assert_eq!(info.value,sample);
    assert_eq!(send(&mut r,&mut v,Request::Key(49,ALT)),Err(Fault::Busy));
    assert_eq!(v.image(),before);
    assert_eq!(send(&mut r,&mut v,Request::Cancel),Ok(Effect::Keep));
    assert_eq!(v.image(),before);
    for bad in ["","\n","\0","tab\t","bad\u{7f}"]{
        assert_eq!(send(&mut r,&mut v,Request::Preedit(bad)),Err(Fault::Service(Issue::Text)));
    }
    assert_eq!(send(&mut r,&mut v,Request::Preedit(&"x".repeat(257))),Err(Fault::Service(Issue::Full)));
    send(&mut r,&mut v,Request::Preedit(sample)).unwrap();
    assert_eq!(send(&mut r,&mut v,Request::Commit),Ok(Effect::Received(App::Notes)));
    assert_eq!(send(&mut r,&mut v,Request::Commit),Err(Fault::Missing));
    press(&mut r,&mut v,LEFT,SHIFT);
    let a=show(&mut r,&mut v).tree;
    assert_eq!(a.value,sample);
    let s=a.selection.unwrap();
    assert_eq!((s.anchor_byte,s.focus_byte),(sample.len(),sample.len()-2));
    assert_eq!((s.anchor_scalar,s.focus_scalar),(sample.chars().count(),sample.chars().count()-1));
    press(&mut r,&mut v,97,CTRL);press(&mut r,&mut v,120,CTRL);
    assert!(show(&mut r,&mut v).tree.value.is_empty());
    press(&mut r,&mut v,118,CTRL);
    assert_eq!(show(&mut r,&mut v).tree.value,sample);
    press(&mut r,&mut v,122,CTRL);assert_eq!(show(&mut r,&mut v).tree.value,"");
    press(&mut r,&mut v,121,CTRL);
    assert_eq!(show(&mut r,&mut v).tree.value,sample);
    press(&mut r,&mut v,51,ALT);press(&mut r,&mut v,50,ALT);
    assert_eq!(send(&mut r,&mut v,Request::Key(118,CTRL)),Err(Fault::Missing));
    drop(r);assert_eq!(d.editor().unwrap().text(),sample);
    assert_eq!(v.draft().unwrap().1.unwrap(),sample.as_bytes());
}

#[test]
fn stale_view_wrong_user_and_partial_delivery_have_no_authority(){
    let (mut v,mut d)=start();active(&mut d,&mut v,App::Notes);
    let mut r=d.reader(&v).unwrap();
    let old=show(&mut r,&mut v);
    let now=show(&mut r,&mut v);
    assert_eq!(r.input(&mut v,10,&old.ticket,Request::Key(90,0)),Err(Fault::Conflict));
    assert_eq!(r.input(&mut v,10,&now.ticket,Request::Key(90,0)),Err(Fault::Conflict));
    let shown=show(&mut r,&mut v);
    send(&mut r,&mut v,Request::Preedit("text")).unwrap();
    assert!(matches!(r.show(&mut v,10,size(),|p|p.len()-1),Err(Fault::Transfer)));
    assert_eq!(r.input(&mut v,10,&shown.ticket,Request::Commit),Err(Fault::Conflict));
    let mut other=Vault::seed(8,&[("wrong",b"unrelated")]).unwrap();
    let legal=show(&mut r,&mut v);
    assert_eq!(r.input(&mut other,10,&legal.ticket,Request::Key(90,0)),Err(Fault::Service(Issue::Owner)));
    let mut blank=false;
    assert!(r.show(&mut other,10,size(),|p|{blank=p.iter().all(|v|*v==0);p.len()}).is_err());
    assert!(blank);
    assert_eq!(show(&mut r,&mut v).tree.value,"");
    let cross=show(&mut r,&mut v);drop(r);
    assert!(d.reader(&other).is_err());
    let mut r=d.reader(&v).unwrap();
    let _=show(&mut r,&mut v);
    assert_eq!(r.input(&mut v,10,&cross.ticket,Request::Key(90,0)),Err(Fault::Conflict));
    drop(r);
    assert_eq!(d.editor().unwrap().text(),"");assert!(v.draft().unwrap().1.is_none());
}

#[test]
fn settings_chord_requires_current_prompt_and_active_fresh_worker(){
    for branch in 0..7 {
        let (mut v,mut d)=start();ready(&mut d);active(&mut d,&mut v,App::Settings);
        let mut r=d.reader(&v).unwrap();
        assert_eq!(press(&mut r,&mut v,13,0),Effect::Policy(Verdict::Asked));
        let view=show(&mut r,&mut v);
        assert!(view.tree.modal);assert_eq!(view.tree.value,"Allow local AI?");
        assert_eq!(view.tree.actions.len(),2);
        assert_eq!(view.tree.actions.iter().filter(|a|a.requires_chord).count(),1);
        match branch{
            0=>{assert_eq!(send(&mut r,&mut v,Request::Cancel),Ok(Effect::Policy(Verdict::Kept)));}
            1=>{assert_eq!(r.input(&mut v,40000,&view.ticket,Request::Key(13,CTRL)),Err(Fault::Busy));}
            2=>{assert_eq!(r.input(&mut v,9,&view.ticket,Request::Key(13,CTRL)),Err(Fault::Clock));}
            3=>{
                assert!(r.show(&mut v,10,size(),|_|0).is_err());
                assert_eq!(r.input(&mut v,10,&view.ticket,Request::Key(13,CTRL)),Err(Fault::Conflict));
            }
            4=>{
                press(&mut r,&mut v,9,0);
                assert_eq!(send(&mut r,&mut v,Request::Key(13,CTRL)),Err(Fault::Busy));
                assert_eq!(press(&mut r,&mut v,13,0),Effect::Policy(Verdict::Kept));
            }
            _=>{
                press(&mut r,&mut v,9,SHIFT);
                assert_eq!(press(&mut r,&mut v,13,0),Effect::Keep);
                let t=show(&mut r,&mut v);
                assert_eq!(t.tree.status,"Use Ctrl Enter");
                assert!(t.tree.focused().unwrap().requires_chord);
                assert_eq!(r.input(&mut v,10,&t.ticket,Request::Key(13,CTRL)),Ok(Effect::Policy(Verdict::Enabled)));
                assert_eq!(r.input(&mut v,10,&t.ticket,Request::Key(13,CTRL)),Err(Fault::Conflict));
                if branch==6{
                    assert_eq!(press(&mut r,&mut v,13,0),Effect::Policy(Verdict::Asked));
                    assert_eq!(show(&mut r,&mut v).tree.value,"Turn off local AI?");
                    assert_eq!(press(&mut r,&mut v,13,CTRL),Effect::Policy(Verdict::Disabled));
                }
            }
        }
        drop(r);
        assert_eq!(d.local(),branch==5);
    }
}

#[test]
fn opened_file_cancel_save_and_discard_are_separate(){
    let (mut v,mut d)=start();pick(&mut d,&mut v);
    let mut r=d.reader(&v).unwrap();
    assert_eq!(show(&mut r,&mut v).tree.value,TEXT);
    press(&mut r,&mut v,97,CTRL);press(&mut r,&mut v,99,CTRL);
    assert_eq!(show(&mut r,&mut v).tree.status,"Private copy");
    let edit="Field notes\nUse the latest complete frame.\nKeep manual control.";
    press(&mut r,&mut v,33,0);
    let snapshot=v.image();
    assert_eq!(show(&mut r,&mut v).tree.value,"!");
    assert!(matches!(press(&mut r,&mut v,115,CTRL),Effect::Destination(_)));
    let shape=show(&mut r,&mut v).tree;
    assert!(shape.modal);assert_eq!(shape.actions.len(),1);assert_eq!(shape.name,"Save destination");
    assert_eq!(send(&mut r,&mut v,Request::Key(13,CTRL)),Err(Fault::Busy));
    assert_eq!(send(&mut r,&mut v,Request::Cancel),Ok(Effect::Keep));
    assert_eq!(send(&mut r,&mut v,Request::Key(118,CTRL)),Err(Fault::Missing));
    assert_eq!(v.image(),snapshot);
    press(&mut r,&mut v,119,CTRL);
    assert_eq!(send(&mut r,&mut v,Request::Key(49,ALT)),Err(Fault::Busy));
    press(&mut r,&mut v,9,SHIFT);
    let tree=capture(&mut r,&mut v,"readmodal",360,320,Scale::Double);
    assert_eq!(tree.focused().unwrap().name,"Discard draft");
    assert_eq!(tree.value,"Discard draft?");assert_eq!(tree.live,Live::Alert);
    assert_eq!(tree.pages,1);assert_eq!(tree.role,Role::Dialog);
    assert_eq!(press(&mut r,&mut v,13,0),Effect::Keep);
    let seen=show(&mut r,&mut v);
    assert!(r.show(&mut v,10,size(),|f|f.len()+1).is_err());
    assert_eq!(r.input(&mut v,10,&seen.ticket,Request::Key(13,CTRL)),Err(Fault::Conflict));
    assert_eq!(v.image(),snapshot);
    send(&mut r,&mut v,Request::Cancel).unwrap();
    assert_eq!(show(&mut r,&mut v).tree.value,"!");
    press(&mut r,&mut v,119,CTRL);
    assert_eq!(press(&mut r,&mut v,13,CTRL),Effect::Closed(App::Notes));
    drop(r);
    assert_eq!(d.focus(),Some(App::Files));
    assert!(v.draft().unwrap().1.is_none());
    let g=v.approve(Right::Read,"control.txt").unwrap();
    assert_eq!(v.read(g).unwrap().1,edit.as_bytes());
}

#[test]
fn disconnect_revokes_clip_composition_and_modal(){
    let (mut v,mut d)=start();active(&mut d,&mut v,App::Notes);
    let mut r=d.reader(&v).unwrap();
    press(&mut r,&mut v,120,0);press(&mut r,&mut v,97,CTRL);
    press(&mut r,&mut v,99,CTRL);
    let stored=v.image();
    send(&mut r,&mut v,Request::Preedit("private input")).unwrap();
    let lost=show(&mut r,&mut v);
    r.disconnect(&mut v,10).unwrap();
    assert_eq!(r.input(&mut v,10,&lost.ticket,Request::Commit),Err(Fault::Conflict));
    assert_eq!(send(&mut r,&mut v,Request::Commit),Err(Fault::Missing));
    assert_eq!(send(&mut r,&mut v,Request::Key(118,CTRL)),Err(Fault::Missing));
    press(&mut r,&mut v,119,CTRL);
    assert!(show(&mut r,&mut v).tree.modal);
    r.disconnect(&mut v,10).unwrap();
    assert_eq!(show(&mut r,&mut v).tree.role,Role::Editor);
    assert_eq!(send(&mut r,&mut v,Request::Cancel),Ok(Effect::Keep));
    assert_eq!(v.image(),stored);
}

#[test]
fn high_contrast_palette_layout_and_bounds(){
    for (w,h) in [(0,0),(359,320),(360,319),(2049,500),(700,1537),(usize::MAX,usize::MAX)]{
        assert!(Size::new(w,h,Scale::Double).is_none());
    }
    let (mut v,mut d)=start();pick(&mut d,&mut v);
    let mut r=d.reader(&v).unwrap();press(&mut r,&mut v,9,0);
    let painted=capture(&mut r,&mut v,"readentry",1120,700,Scale::Large);
    assert_eq!(painted.focused().unwrap().name,"Save");
    assert_eq!(painted.value,TEXT);
    let bright=[0xf5f8ffu32,0xc8daf4,0x76f2ce,0xffd173];
    let dark=[0x081321u32,0x102039,0x133746];
    let lum=|c:u32|{
        let lin=|n:u32|{
            let u=((c>>n)&255)as f64/255.;
            if u<=0.04045{u/12.92}else{((u+0.055)/1.055).powf(2.4)}
        };
        0.2126*lin(16)+0.7152*lin(8)+0.0722*lin(0)
    };
    for fg in bright{for bg in dark{assert!((lum(fg)+0.05)/(lum(bg)+0.05)>=7.0);}}
    let mut count=0;
    for scale in [Scale::Normal,Scale::Large,Scale::Double]{
        for (w,h) in [(360,320),(451,431),(456,320),(640,360),(683,340),(684,376),(911,320),
                      (912,320),(917,337),(392,858),(1120,700),(2048,1536)]{
            let sz=Size::new(w,h,scale).unwrap();
            let presentation=r.show(&mut v,10,sz,|p|{
                assert_eq!(p.len(),w*h);
                assert!(p.contains(&bright[0])&&p.contains(&bright[2]));
                assert!(p.iter().all(|c|bright.contains(c)||dark.contains(c)));
                assert!(p.iter().filter(|w|**w==0x76f2ce).count()>1200);
                p.len()
            }).unwrap();
            assert_eq!(presentation.tree.focus,1);assert_eq!(presentation.tree.value,TEXT);
            count+=1;
        }
    }
    assert_eq!(count,36);
    println!("READ_LAYOUT renders={count} scales=3 palette_pairs=12 minimum=7 bounds=6");
}

#[test]
fn composition_byte_limit_copy_limit_and_pagination(){
    let (mut v,mut d)=start();active(&mut d,&mut v,App::Notes);
    let mut r=d.reader(&v).unwrap();
    let chunk="🦀".repeat(64);
    for _ in 0..14{
        send(&mut r,&mut v,Request::Preedit(&chunk)).unwrap();
        press(&mut r,&mut v,13,0);
    }
    let normal=show(&mut r,&mut v).tree;
    assert_eq!((normal.page,normal.pages),(74,75));
    assert_eq!(normal.value,chunk.repeat(14));
    let small=Size::new(360,320,Scale::Double).unwrap();
    let first=r.show(&mut v,10,small,|p|p.len()).unwrap();
    let tail=first.tree;
    assert_eq!(tail.value,normal.value);assert_eq!(tail.pages,225);
    assert!(tail.pages>80);assert_eq!(tail.page+1,tail.pages);
    assert_eq!(r.input(&mut v,10,&first.ticket,Request::Key(91,ALT)),Ok(Effect::Shell));
    let back=r.show(&mut v,10,small,|p|p.len()).unwrap();
    assert_eq!(back.tree.page+2,tail.pages);
    for _ in 0..2{
        let ticket=r.show(&mut v,10,small,|p|p.len()).unwrap().ticket;
        assert_eq!(r.input(&mut v,10,&ticket,Request::Key(93,ALT)),Ok(Effect::Shell));
    }
    assert_eq!(r.show(&mut v,10,small,|p|p.len()).unwrap().tree.page+1,tail.pages);
    assert_eq!(show(&mut r,&mut v).tree,normal);
    press(&mut r,&mut v,91,ALT);
    assert_eq!(show(&mut r,&mut v).tree.page+2,normal.pages);
    for _ in 0..2{press(&mut r,&mut v,93,ALT);}
    assert_eq!(show(&mut r,&mut v).tree.page+1,normal.pages);
    println!("READ_REFLOW width640=75 width360=225 caret=896 boundary=3584");
    let snapshot=v.image();
    send(&mut r,&mut v,Request::Preedit("x")).unwrap();
    assert_eq!(send(&mut r,&mut v,Request::Commit),Err(Fault::Service(Issue::Full)));
    let err=show(&mut r,&mut v).tree;
    assert_eq!(err.live,Live::Alert);assert_eq!(err.value,tail.value);
    press(&mut r,&mut v,97,CTRL);
    assert_eq!(send(&mut r,&mut v,Request::Key(120,CTRL)),Err(Fault::Service(Issue::Full)));
    assert_eq!(v.image(),snapshot);
    let sel=show(&mut r,&mut v).tree;
    assert_eq!(sel.selection.unwrap().focus_scalar,896);
    assert_eq!(sel.selection.unwrap().focus_byte,3584);
    send(&mut r,&mut v,Request::Preedit("ok")).unwrap();
    press(&mut r,&mut v,9,SHIFT);press(&mut r,&mut v,13,0);
    assert_eq!(show(&mut r,&mut v).tree.value,"ok");
    press(&mut r,&mut v,122,CTRL);
    assert_eq!(show(&mut r,&mut v).tree.value,tail.value);
}

#[test]
fn modal_rejects_unrelated_keys_and_hidden_edits(){
    let (mut v,mut d)=start();ready(&mut d);active(&mut d,&mut v,App::Settings);
    let mut r=d.reader(&v).unwrap();let bytes=v.image();
    assert_eq!(send(&mut r,&mut v,Request::Preedit("x")),Err(Fault::Busy));
    press(&mut r,&mut v,13,0);
    let mut denied=0;
    for mods in 0..8{
        for code in [13,27,49,50,51,52,53,99,109,115,118,119,120]{
            if (code,mods)==(13,CTRL) || (code,mods)==(27,0){continue;}
            assert_eq!(send(&mut r,&mut v,Request::Key(code,mods)),Err(Fault::Busy));
            denied+=1;
        }
    }
    assert_eq!(denied,102);
    let t=capture(&mut r,&mut v,"readpolicy",640,360,Scale::Double);
    assert_eq!(t.actions.len(),2);assert!(t.modal);
    send(&mut r,&mut v,Request::Cancel).unwrap();
    drop(r);
    assert_eq!(v.image(),bytes);assert!(!d.local());assert_eq!(d.focus(),Some(App::Settings));
    println!("READ_BARRIER denied=102 writes=0 elevated=0");
}
