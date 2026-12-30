use device_bay::*;
use desktop_apps::{clients::MAX_BYTES,wm::HEAP_PIXELS};
use work_shell::{Desk,App,Input,Effect,ALT,W,H};
use aios_vfs::selected::Right;
use publication::{Loss,MAX};
use vault::Vault;
fn host()->(Desk,Vault){
    let mut v=Vault::seed(6,&[("old",b"safe")]).unwrap();
    let list=v.approve(Right::List,"").unwrap();
    let desk=Desk::new(&v,list,&HEAP_PIXELS,MAX_BYTES).unwrap();
    (desk,v)
}
fn key(mods:u8,k:u8)->Report{Report::Keys([mods,0,k,0,0,0,0,0])}
fn idle()->Report{Report::Mouse([0;3])}
fn arm()->Seat{
    let mut h=Seat::start(true).unwrap();
    assert_eq!(h.observe(1,0,key(0,0)),Delivery::Quiet);
    assert_eq!(h.observe(2,1,idle()),Delivery::Quiet);
    assert!(h.armed());h
}
fn send(d:&mut Desk,v:&mut Vault,ms:u64,r:Delivery)->Option<Effect>{
    r.event().map(|ev|d.input(v,ms,ev).unwrap())
}
fn frame(d:&mut Desk,v:&mut Vault,t:u64){
    let mut n=0;
    d.present(v,t,|pixels|{n=pixels.len();n}).unwrap();
    assert_eq!(n,W*H);d.verify_focus().unwrap();
}
#[test]
fn held_modifier_gap_and_timeout_clear_before_real_notes_resumes(){
    let (mut d,mut v)=host();let mut h=arm();
    let open=h.observe(3,2,key(4,31));
    assert_eq!(open,Delivery::Input(Input::Press(50,ALT)));
    assert_eq!(send(&mut d,&mut v,2,open),Some(Effect::Open(App::Notes)));
    assert_eq!(h.observe(4,3,key(4,31)),Delivery::Quiet);
    let loss=h.observe(6,6,key(4,4));
    assert_eq!(loss,Delivery::Reset);send(&mut d,&mut v,6,loss);
    assert!(!h.armed());assert_eq!(h.observe(7,7,key(0,4)),Delivery::Quiet);
    assert_eq!(d.editor().unwrap().text(),"");
    h.observe(8,8,key(0,0));h.observe(9,9,idle());
    assert!(h.armed());
    send(&mut d,&mut v,10,h.observe(10,10,key(2,4)));
    assert_eq!(d.editor().unwrap().text(),"A");
    assert_eq!(h.tick(259),Delivery::Quiet);
    let timeout=h.tick(260);
    assert_eq!(timeout,Delivery::Reset);send(&mut d,&mut v,260,timeout);
    h.observe(11,261,key(0,0));h.observe(12,262,idle());
    send(&mut d,&mut v,263,h.observe(13,263,key(0,5)));
    assert_eq!(d.editor().unwrap().text(),"Ab");frame(&mut d,&mut v,264);
    let loss=h.detach();send(&mut d,&mut v,265,loss);
    assert_eq!(h.observe(14,266,key(0,6)),Delivery::Quiet);assert!(!h.armed());
    assert_eq!(d.editor().unwrap().text(),"Ab");
}
#[test]
fn pointer_disconnect_aborts_pressed_launch_and_requires_new_click(){
    let (mut d,mut v)=host();let mut h=arm();frame(&mut d,&mut v,2);
    for (id,q) in [(3,[0,100,32]),(4,[0,70,0]),(5,[1,0,0])]{
        send(&mut d,&mut v,id,h.observe(id,id,Report::Mouse(q)));
    }
    assert_eq!(d.focus(),None);
    let gap=h.observe(7,7,idle());assert_eq!(gap,Delivery::Reset);
    send(&mut d,&mut v,7,gap);
    h.observe(8,8,key(0,0));h.observe(9,9,idle());
    send(&mut d,&mut v,10,h.observe(10,10,idle()));
    assert_eq!(d.focus(),None);frame(&mut d,&mut v,11);
    send(&mut d,&mut v,12,h.observe(11,12,Report::Mouse([1,0,0])));
    assert_eq!(send(&mut d,&mut v,13,h.observe(12,13,idle())),Some(Effect::Open(App::Files)));
    frame(&mut d,&mut v,14);
    for id in 13..30 {h.observe(id,id+1,Report::Mouse([0,127,127]));}
    assert_eq!(h.observe(30,31,idle()),Delivery::Input(Input::Pointer(W as i32-1,H as i32-1,false)));
}
#[test]
fn unsupported_ambiguous_or_replayed_reports_fail_closed(){
    assert!(matches!(Seat::start(false),Err(Fault::Denied)));
    for q in [key(0,1),key(0,2),key(0,255),key(8,0),Report::Mouse([2,0,0]),Report::Keys([0,1,0,0,0,0,0,0]),
      Report::Keys([0,0,4,4,0,0,0,0]),Report::Keys([0,0,4,5,0,0,0,0])]{
        let mut h=arm();
        assert_eq!(h.observe(3,3,q),Delivery::Reset);
        assert!(!h.armed());h.observe(4,4,idle());h.observe(5,5,key(1,0));
        assert!(!h.armed());h.observe(6,6,key(0,0));assert!(h.armed());
        assert_eq!(h.observe(6,6,q),Delivery::Reset);
    }
    let mut h=arm();assert_eq!(h.observe(3,0,idle()),Delivery::Reset);
    h.observe(4,4,key(0,0));h.observe(5,5,idle());assert!(!h.armed());
}
#[test]
fn two_stereo_clients_saturate_both_rails_and_revoke_at_a_block_boundary(){
    let mut m=Mixer::connect(false);
    assert!(m.quiet());
    let a=m.request(1,false,true,256).unwrap();
    assert_eq!(m.request(1,false,true,256).unwrap_err(),Fault::Busy);
    let b=m.request(2,false,true,128).unwrap();
    assert_eq!(m.request(3,false,true,12).unwrap_err(),Fault::Full);
    assert_eq!(m.request(3,false,true,257).unwrap_err(),Fault::Denied);
    let packet=[[30000,-30000];FRAMES];
    assert_eq!(m.play(&a,1,&packet),Err(Fault::Denied));assert_eq!(m.mix(),SILENCE);
    m.mute(false);
    for i in 0..512i32{
        let x=std::array::from_fn(|j|[(i*7919+j as i32*1381)as i16,(i*3001-j as i32*15)as i16]);
        let y=std::array::from_fn(|j|[(i*3661+j as i32*773)as i16,(i*9011-j as i32*302)as i16]);
        m.play(&a,1,&x).unwrap();m.play(&b,2,&y).unwrap();
        let output=m.mix();
        for j in 0..FRAMES{for c in 0..2{
            let ideal=i64::from(x[j][c])+i64::from(y[j][c])/2;
            assert_eq!(output[j][c],ideal.clamp(-32768,32767)as i16);
        }}
    }
    m.play(&a,1,&packet).unwrap();m.play(&b,2,&packet).unwrap();
    assert_eq!(m.play(&a,1,&packet),Err(Fault::Full));
    assert_eq!(m.mix(),[[32767,-32768];FRAMES]);assert_eq!(m.mix(),SILENCE);
    m.play(&a,1,&packet).unwrap();
    assert_eq!(m.revoke(&a,2),Err(Fault::Stale));m.revoke(&a,1).unwrap();
    let fresh=m.request(1,false,true,256).unwrap();
    assert_eq!(m.play(&a,1,&packet),Err(Fault::Stale));
    assert_eq!(m.mix(),SILENCE);
    m.play(&fresh,1,&packet).unwrap();m.mute(true);m.mute(false);assert_eq!(m.mix(),SILENCE);
    println!("MIX_CHECK blocks=512 samples=65536 clients=2 saturated=2");
}
#[test]
fn capture_requires_independent_consent_and_cannot_survive_detach(){
    let mut m=Mixer::connect(false);
    assert_eq!(m.request(7,true,true,256).unwrap_err(),Fault::Denied);
    let mut other=Mixer::connect(true);
    assert_eq!(other.request(7,true,false,256).unwrap_err(),Fault::Denied);
    let speaker=other.request(7,false,true,128).unwrap();
    assert_eq!(other.capture(&speaker,7,&SILENCE),Err(Fault::Denied));
    let p=other.request(7,true,true,256).unwrap();
    assert_eq!(other.request(8,true,true,256).unwrap_err(),Fault::Busy);
    let data=[[42,-22];FRAMES];
    assert_eq!(other.capture(&p,8,&data),Err(Fault::Stale));assert_eq!(m.capture(&p,7,&data),Err(Fault::Stale));
    assert_eq!(other.capture(&p,7,&data),Ok(data));other.disconnect();assert!(other.quiet());
    assert_eq!(other.capture(&p,7,&data),Err(Fault::Stale));
    assert_eq!(other.request(8,true,true,256).unwrap_err(),Fault::Offline);
    assert_eq!(other.mix(),SILENCE);
}
fn init(data:&[u8])->(Bay,Media,Access){
    let mut tray=Bay::empty();let media=Media::seeded(b"old").unwrap();
    let a=tray.attach(&media,1,true).unwrap();
    assert_eq!(tray.stage(&media,&a,1,data),Ok(1));
    (tray,media,a)
}
#[test]
fn remove_at_every_boundary_and_reconcile_exactly_once(){
    let data:Vec<_>=(0..1153).map(|i|(17*i+83)as u8).collect();
    let (mut b,mut m,a)=init(&data);
    assert_eq!(b.flush(&mut m,&a,1,None),Ok(DeliveryState::Committed));
    let steps=b.last_steps();assert!(steps>=14);
    let mut retried=0;let mut recovered=0;
    for i in 0..steps{for at in [Loss::Before,Loss::After,Loss::Prefix(211),Loss::Subset(0x55005500)]{
        let (mut tray,mut media,t)=init(&data);
        let neighbor=media.snapshot()[18*512..].to_vec();
        assert_eq!(tray.flush(&mut media,&t,1,Some((i,at))),Err(Fault::Unknown));
        assert!(!tray.mounted() && tray.pending());
        let observed=media.inspect().unwrap();
        let already=match observed.tx{
            0=>{assert_eq!(observed.data.as_deref(),Some(&b"old"[..]));false}
            1=>{assert_eq!(observed.data.as_deref(),Some(data.as_slice()));true}
            _=>panic!("unexpected transaction")
        };
        let wrong=Media::seeded(b"old").unwrap();
        assert_eq!(tray.attach(&wrong,1,true).unwrap_err(),Fault::Changed);
        assert_eq!(tray.attach(&media,2,true).unwrap_err(),Fault::Changed);
        assert_eq!(tray.attach(&media,1,false).unwrap_err(),Fault::Denied);
        let next=tray.attach(&media,1,true).unwrap();
        assert_eq!(tray.flush(&mut media,&t,1,None),Err(Fault::Stale));
        let result=tray.flush(&mut media,&next,1,None).unwrap();
        if already{assert_eq!(result,DeliveryState::Recovered);assert_eq!(tray.last_steps(),0);recovered+=1;}
        else{assert_eq!(result,DeliveryState::Committed);retried+=1;}
        assert_eq!(tray.flush(&mut media,&next,1,None),Err(Fault::Stale));
        let final_doc=media.inspect().unwrap();
        assert_eq!((final_doc.tx,final_doc.generation),(1,2));
        assert_eq!(final_doc.data.as_deref(),Some(data.as_slice()));
        assert_eq!(&media.snapshot()[18*512..],&neighbor);assert!(!tray.pending());
    }}
    assert!(retried>0&&recovered>0);assert_eq!(steps*4,retried+recovered);
    println!("BAY_CUT steps={steps} retried={retried} recovered={recovered} repeats=0 partial=0");
}
#[test]
fn pending_write_owns_bytes_and_refuses_competing_mount_or_changed_content(){
    let mut payload=vec![42;MAX];
    let (mut left,mut m,old)=init(&payload);
    payload.fill(8);
    assert_eq!(left.attach(&m,2,true).unwrap_err(),Fault::Busy);
    assert_eq!(left.stage(&m,&old,1,&payload),Err(Fault::Busy));
    assert_eq!(left.flush(&mut m,&old,2,None),Err(Fault::Stale));
    let mut other=Media::seeded(b"old").unwrap();
    assert_eq!(left.flush(&mut other,&old,1,None),Err(Fault::Stale));
    left.remove();
    let mut right=Bay::empty();let grant=right.attach(&m,8,true).unwrap();
    right.stage(&m,&grant,8,b"independent edit").unwrap();
    right.flush(&mut m,&grant,8,None).unwrap();right.remove();
    let saved=m.snapshot().to_vec();
    let p=left.attach(&m,1,true).unwrap();
    assert_eq!(left.flush(&mut m,&p,1,None),Err(Fault::Changed));
    assert_eq!(saved,m.snapshot());assert!(left.pending());assert!(left.discard_intent());
    let t=left.attach(&m,1,true).unwrap();
    assert_eq!(left.stage(&m,&t,1,&[0;MAX+1]),Err(Fault::Full));
    assert_eq!(left.stage(&m,&t,1,&payload),Ok(2));
    payload.fill(55);
    left.flush(&mut m,&t,1,None).unwrap();
    assert_eq!(m.inspect().unwrap().data.unwrap(),vec![8;MAX]);
}
#[test]
fn unrelated_service_loss_never_blocks_keyboard_or_compositor(){
    let (mut d,mut v)=host();
    let mut h=arm();
    let (mut b,mut m,a)=init(b"unsure");
    let mut audio=Mixer::connect(false);
    let p=audio.request(1,false,true,256).unwrap();
    audio.mute(false);
    send(&mut d,&mut v,3,h.observe(3,3,key(4,31)));
    for i in 0..64{
        let n=4+2*i;
        h.observe(n,n,key(0,0));
        if i==3{audio.play(&p,1,&[[4,5];FRAMES]).unwrap();audio.disconnect();}
        if i==8{assert_eq!(b.flush(&mut m,&a,1,Some((4,Loss::After))),Err(Fault::Unknown));}
        send(&mut d,&mut v,n+1,h.observe(n+1,n+1,key(0,4)));
        if i%8==0{frame(&mut d,&mut v,n+1);}
        assert_eq!(d.editor().unwrap().text().len(),i as usize+1);
    }
    assert!(b.pending() && audio.quiet());assert_eq!(audio.mix(),SILENCE);
    assert_eq!(d.editor().unwrap().text(),"a".repeat(64));frame(&mut d,&mut v,140);
    assert!(std::mem::size_of::<Seat>()<=128 && std::mem::size_of::<Mixer>()<=1024);
    println!("BAY_LIVE keys=64 present=9 media=unresolved audio=disconnected");
}
