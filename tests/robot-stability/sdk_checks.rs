use aios_text_render::PixelFormat;
use aios_vfs::selected::Right;
use desktop_apps::{clients::{Server,Principal,MAX_BYTES,EVENTS as MAX_EVENTS},
    files_client::Files,wm::{HEAP_PIXELS,Rect,ScreenInfo}};
use meow_package::{Authority,Error,Result,canonical,store::Store,UI,EVENTS,READ_SELECTED};
use meow_sdk::{Route,Fault,Effect,Picker};
use meow_wire::*;
use vault::Vault;
#[path="../../package-manager/provider.rs"]mod provider;
use provider::{digest,fixtures::Issuer};
extern "C"{fn swatch(p:*const u8,n:usize,out:*mut u8)->i32;}
const MODE:PixelFormat=PixelFormat::GOP_BGR;
const ALL:u32=UI|EVENTS|READ_SELECTED;
const TEXT:&[u8]="day 1\ncafé / 界\n".as_bytes();
const PATH:&str="Reports.txt";
const WIDTH:usize=640;
const HEIGHT:usize=360;
fn full()->Rect{Rect::new(0,0,WIDTH as u32,HEIGHT as u32)}
fn c_run(p:&[u8])->Option<Packet>{
    let mut out=[0xa5;HEADER+16];
    // Pinned C client reads only p[..len] and writes its own separate output.
    let status=unsafe{swatch(p.as_ptr(),p.len(),out[8..].as_mut_ptr())};
    assert!(out[..8].iter().chain(&out[8+HEADER..]).all(|v|*v==0xa5));
    if status==0{assert_eq!(out,[0xa5;HEADER+16]);return None;}
    assert_eq!(status,1);
    Some(out[8..8+HEADER].try_into().unwrap())
}
fn both(p:&[u8])->Packet{
    let answer=swatch_rust::swatch(p).unwrap();
    assert_eq!(c_run(p),Some(answer));answer
}
fn package(lang:&str,rights:u32)->(Vec<u8>,[u8;32]){
    let (src,h):(&[u8],&[u8])=match lang{
        "rust"=>(include_bytes!("../../sdk/example.rs"),include_bytes!("../../sdk/client.rs")),
        "c"=>(include_bytes!("../../sdk/example.c"),include_bytes!("../../sdk/app_v1.h")),
        _=>panic!("unknown sample"),
    };
    let mut manifest=b"SWATCH01".to_vec();
    manifest.extend_from_slice(&(h.len()as u32).to_le_bytes());
    manifest.extend_from_slice(h);manifest.extend_from_slice(src);
    let source=digest(&manifest).unwrap();
    (canonical(&format!("swatch.{lang}"),1,1,rights,source,src).unwrap(),source)
}
fn installed(lang:&str,rights:u32)->Store{
    let key=Issuer::fresh();
    let name=format!("swatch.{lang}");
    let policy=Authority::provision(&name,key.pk,ALL).unwrap();
    let (mut blob,source)=package(lang,rights);
    let sig=key.sign(&blob);
    provider::verify(&key.pk,&sig,&blob).unwrap();
    blob.extend_from_slice(&sig);
    let mut x=Store::empty(policy,77,b"local").unwrap();
    let t=x.preview(&blob,source,|_|true).unwrap();
    x.confirm(t).unwrap();
    let x=Store::mount(Authority::provision(&name,key.pk,ALL).unwrap(),77,x.checkpoint(),x.medium()).unwrap();
    let checked=x.installed().unwrap().unwrap();
    assert_eq!(checked.summary().rights,rights);
    assert_eq!(checked.contents(),&blob[94+name.len()..blob.len()-64]);
    x
}
fn server()->(Server,Principal,Vault){
    let mut s=Server::new(ScreenInfo::new(WIDTH,HEIGHT,MODE),&HEAP_PIXELS).unwrap();
    let p=s.grant(77,true,MAX_BYTES).unwrap();
    (s,p,Vault::seed(77,&[(PATH,TEXT),("Sibling.txt",b"not selected")]).unwrap())
}
fn start(lang:&str,rights:u32)->(Server,Principal,Vault,Route){
    let (mut s,p,v)=server();
    let pkg=installed(lang,rights);
    let x=Route::open(&mut s,p,&v,&pkg.installed().unwrap().unwrap(),1,full(),MODE).unwrap();
    (s,p,v,x)
}
fn input(x:&mut Route,s:&mut Server)->Vec<u8>{x.event(s).unwrap().unwrap()}
fn launch(x:&mut Route,s:&mut Server){
    let data=input(x,s);
    let event=Message::read(&data).unwrap();
    assert_eq!(event.kind(),OPEN);
    assert!(event.a()>80 && event.b()>40);
    assert_eq!(x.reply(s,&both(&data)),Ok(Effect::Changed));
}
fn choose(x:&mut Route,s:&mut Server)->Picker{
    s.key(32,true,0).unwrap();
    let q=input(x,s);
    let Effect::OpenPicker(t)=x.reply(s,&both(&q)).unwrap() else{panic!("no picker")};
    t
}
fn pixel(s:&mut Server,rgb:u32){
    let mut seen=0;
    assert!(s.present(|report,words,_|{
        let target=MODE.pack((rgb>>16)as u8,(rgb>>8)as u8,rgb as u8);
        assert_eq!(words[WIDTH*HEIGHT/2+WIDTH/2],target);
        seen=words.iter().filter(|p|**p==target).count();report.pixels
    })>0);
    assert!(seen>WIDTH*HEIGHT/2);
}

#[test]
fn signed_source_matches_portable_packer(){
    for lang in ["rust","c"]{
        let (bytes,pin)=package(lang,ALL);
        assert_eq!(package(lang,ALL),(bytes.clone(),pin));
        let key=Issuer::fresh();
        let policy=Authority::provision(&format!("swatch.{lang}"),key.pk,ALL).unwrap();
        assert!(policy.verify(&bytes,pin).is_err());
        let mut sealed=bytes.clone();sealed.extend_from_slice(&key.sign(&bytes));
        assert!(policy.verify(&sealed,pin).is_ok());
        assert!(policy.verify(&sealed,[8;32]).is_err());
        sealed[94]^=1;
        assert!(policy.verify(&sealed,pin).is_err());
        let hex=digest(&bytes).unwrap().iter().map(|b|format!("{b:02x}")).collect::<String>();
        println!("SDK_BYTES {lang} {} {hex}",bytes.len());
    }
}
#[test]
fn both_desktop_paths_choose_through_files_and_compose(){
    for lang in ["rust","c"]{
        let (mut s,p,mut v,mut x)=start(lang,ALL);
        let before=v.image();
        launch(&mut x,&mut s);
        pixel(&mut s,0x142f43);
        let t=choose(&mut x,&mut s);
        let mut f=Files::open(&mut s.endpoint(p).unwrap(),full(),MODE).unwrap();
        assert_eq!(x.complete(&mut s,&t,&mut v,None),Err(Fault::Busy));
        let list=v.approve(Right::List,"").unwrap();
        s.key(13,true,0).unwrap();
        v.step(&mut f,&mut s.endpoint(p).unwrap(),list).unwrap();
        assert_eq!(f.selected().unwrap().name,PATH);
        s.key(13,true,0).unwrap();
        let approved=v.step(&mut f,&mut s.endpoint(p).unwrap(),list).unwrap();
        let grant=v.selected(approved).unwrap();
        f.close(&mut s.endpoint(p).unwrap()).unwrap();
        let page=x.complete(&mut s,&t,&mut v,Some(grant)).unwrap();
        let notice=Message::read(&page).unwrap();
        assert_eq!(notice.kind(),SELECTED);assert_eq!(notice.body(),TEXT);
        assert_eq!(x.complete(&mut s,&t,&mut v,None),Err(Fault::Stale));
        let reply=both(&page);
        assert_eq!(x.reply(&mut s,&reply),Ok(Effect::Changed));
        let rgb=TEXT.iter().fold(17u64,|n,b|((n*33)^u64::from(*b))&0xffff_ffff);
        pixel(&mut s,((rgb as u32)&0x7f7f7f)|0x404040);
        assert_eq!(v.image(),before);
        s.key(27,true,0).unwrap();
        let evt=input(&mut x,&mut s);
        assert_eq!(x.reply(&mut s,&both(&evt)),Ok(Effect::Closed));
        assert_eq!(s.used(p),Ok(0));
    }
}
#[test]
fn version_size_and_forged_event_refuse_before_change(){
    let (mut s,p,v)=server();
    let pkg=installed("rust",ALL);
    for vno in [0,2,u16::MAX]{
        assert!(matches!(Route::open(&mut s,p,&v,&pkg.installed().unwrap().unwrap(),vno,full(),MODE),Err(Fault::Version)));
        assert_eq!(s.used(p),Ok(0));
    }
    let mut x=Route::open(&mut s,p,&v,&pkg.installed().unwrap().unwrap(),1,full(),MODE).unwrap();
    let msg=input(&mut x,&mut s);
    let answer=both(&msg);
    for n in 0..HEADER{assert_eq!(x.reply(&mut s,&answer[..n]),Err(Fault::Size));}
    assert_eq!(x.reply(&mut s,&[1;HEADER+1]),Err(Fault::Size));
    let mut bad=answer;
    for (offset,fault) in [(0,Fault::Version),(3,Fault::Malformed),(4,Fault::Size),(9,Fault::Stale),(18,Fault::Stale),(27,Fault::Malformed),(30,Fault::Malformed)]{
        bad[offset]^=128;assert_eq!(x.reply(&mut s,&bad),Err(fault));bad=answer;
    }
    assert_eq!(x.reply(&mut s,&msg),Err(Fault::Malformed));
    assert_eq!(x.event(&mut s),Err(Fault::Busy));
    assert_eq!(x.reply(&mut s,&answer),Ok(Effect::Changed));
    assert_eq!(x.reply(&mut s,&answer),Err(Fault::Stale));
    x.stop(&mut s);
}
#[test]
fn both_clients_reject_invalid_frames_and_agree_on_every_length(){
    let (mut s,_,_,mut x)=start("c",ALL);
    let mut row=input(&mut x,&mut s);
    for i in 0..32{assert_eq!(swatch_rust::swatch(&row[..i]),None);assert_eq!(c_run(&row[..i]),None);}
    for i in 0..32{
        for mask in [1,128,255]{
            row[i]^=mask;
            assert_eq!(swatch_rust::swatch(&row),c_run(&row));
            row[i]^=mask;
        }
    }
    row[2]=SELECTED;row[24..32].fill(0);
    for n in 0..=LIMIT+1{
        row.resize(HEADER+n,n as u8);
        row[4..8].copy_from_slice(&((HEADER+n)as u32).to_le_bytes());
        if n<=LIMIT{both(&row);}else{
            assert_eq!(swatch_rust::swatch(&row),None);assert_eq!(c_run(&row),None);
        }
    }
    for k in 0..=255{
        row.truncate(HEADER);row[4..8].copy_from_slice(&(HEADER as u32).to_le_bytes());row[2]=k;
        assert_eq!(swatch_rust::swatch(&row),c_run(&row));
    }
    x.stop(&mut s);
}
#[test]
fn no_chooser_right_or_gesture_no_transfer(){
    let (mut s,p,v,mut x)=start("c",UI|EVENTS);
    let before=v.image();
    launch(&mut x,&mut s);
    s.key(32,true,0).unwrap();
    let msg=input(&mut x,&mut s);
    assert_eq!(x.reply(&mut s,&both(&msg)),Err(Fault::Denied));
    x.stop(&mut s);assert_eq!(s.used(p),Ok(0));assert_eq!(v.image(),before);
    let (mut s,_,_,mut y)=start("rust",ALL);
    let msg=input(&mut y,&mut s);
    let fake=Message::read(&msg).unwrap().answer(CHOOSE,0);
    assert_eq!(y.reply(&mut s,&fake),Err(Fault::Denied));
    y.reply(&mut s,&both(&msg)).unwrap();
    for (key,modifiers) in [(32,1),(27,2),(13,0)]{
        s.key(key,true,modifiers).unwrap();
        let k=input(&mut y,&mut s);
        assert_eq!(y.reply(&mut s,&Message::read(&k).unwrap().answer(CHOOSE,0)),Err(Fault::Denied));
        assert_eq!(y.reply(&mut s,&both(&k)),Ok(Effect::Waiting));
    }
    y.stop(&mut s);
}
#[test]
fn cancel_and_revocation_are_isolated_and_cannot_be_replayed(){
    let (mut s,_,mut v,mut x)=start("rust",ALL);
    launch(&mut x,&mut s);
    let t=choose(&mut x,&mut s);
    s.key(32,true,0).unwrap();
    let cancel=x.complete(&mut s,&t,&mut v,None).unwrap();
    assert_eq!(cancel[2],CANCEL);assert_eq!(cancel.len(),HEADER);
    assert_eq!(x.reply(&mut s,&both(&cancel)),Ok(Effect::Waiting));
    assert_eq!(x.event(&mut s),Ok(None));
    let before=v.image();
    let mut other=Vault::seed(77,&[(PATH,b"unrelated")]).unwrap();
    for action in 0..4{
        let ticket=choose(&mut x,&mut s);
        assert_eq!(x.complete(&mut s,&t,&mut v,None),Err(Fault::Stale));
        let home=if action==2{&mut other}else{&mut v};
        let g=home.approve(if action==0{Right::Replace}else{Right::Read},PATH).unwrap();
        if action==1{home.deny(g);}
        if action==3{home.expire();}
        assert_eq!(x.complete(&mut s,&ticket,home,Some(g)),Err(Fault::Denied));
        assert_eq!(x.complete(&mut s,&ticket,home,None),Err(Fault::Stale));
    }
    assert_eq!(v.image(),before);x.stop(&mut s);
}
#[test]
fn disconnect_while_waiting_or_replying_cannot_cross_a_reused_slot(){
    for action in 0..4{
        let (mut s,p,mut v,mut x)=start("c",ALL);
        let old=x.id().unwrap();
        launch(&mut x,&mut s);
        let t=choose(&mut x,&mut s);
        assert_eq!(x.event(&mut s),Err(Fault::Busy));
        let g=v.approve(Right::Read,PATH).unwrap();
        match action{
            0=>{s.disconnect(p).unwrap();},
            1=>s.request_close(old).unwrap(),
            2=>{x.stop(&mut s);x.stop(&mut s);},
            _=>{
                let e=x.complete(&mut s,&t,&mut v,Some(g)).unwrap();
                s.request_close(old).unwrap();
                assert_eq!(x.reply(&mut s,&both(&e)),Err(Fault::Closed));
            }
        }
        assert_eq!(x.complete(&mut s,&t,&mut v,Some(g)),Err(Fault::Closed));
        assert_eq!(x.event(&mut s),Err(Fault::Closed));
        if action!=0{assert_eq!(s.used(p),Ok(0));s.disconnect(p).unwrap();}
        let p=s.grant(77,true,MAX_BYTES).unwrap();
        let pkg=installed("rust",ALL);
        let mut y=Route::open(&mut s,p,&v,&pkg.installed().unwrap().unwrap(),1,full(),MODE).unwrap();
        assert_ne!(old,y.id().unwrap());launch(&mut y,&mut s);
        let _fresh=choose(&mut y,&mut s);
        assert_eq!(y.complete(&mut s,&t,&mut v,Some(g)),Err(Fault::Stale));
        y.stop(&mut s);assert_eq!(s.used(p),Ok(0));
    }
}
#[test]
fn focus_pointer_and_overflow_have_explicit_delivery(){
    let (mut s,_,_,mut x)=start("rust",ALL);
    launch(&mut x,&mut s);
    s.pointer(x.id().unwrap(),11,15,1).unwrap();
    let point=input(&mut x,&mut s);
    let event=Message::read(&point).unwrap();
    assert_eq!((event.kind(),event.a(),event.b()),(POINT,11|(15<<16),1));
    assert_eq!(x.reply(&mut s,&both(&point)),Ok(Effect::Waiting));
    for _ in 0..MAX_EVENTS+7{s.key(32,true,0).unwrap();}
    let q=input(&mut x,&mut s);
    assert_eq!(q[2],LOST);
    assert_eq!(x.reply(&mut s,&both(&q)),Ok(Effect::Waiting));
    assert_eq!(x.event(&mut s),Ok(None));
    x.stop(&mut s);
}
