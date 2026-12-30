use scanout::{Mode,Output,Dispatch,Via,Mapping,Route,Fence,Frame,Completion,Error,Profile};
use scanout::framebuffer::PixelFormat::{self as Format,Bgr,Rgb};
use desktop_apps::{clients::MAX_BYTES,wm::HEAP_PIXELS};
use aios_vfs::selected::Right;
use std::io::Write;
use vault::Vault;
use work_shell::{W,H,Desk,Effect,App,Input,ALT};
const MID:Mode=Mode{w:41,h:29,pitch:49,format:Bgr};
const SMALL:Mode=Mode{w:101,h:61,pitch:106,format:Rgb};
const GOP:Mode=Mode{w:1280,h:720,pitch:1312,format:Bgr};
fn dev(m:Mode)->Route{Route::Device(Mapping::fixture(m).unwrap())}
fn submitted(q:Result<Dispatch,Error>)->Fence{
    match q.unwrap(){Dispatch::Queued(t)=>t,d=>panic!("{d:?}")}
}
fn shown(q:Result<Dispatch,Error>)->Via{
    match q.unwrap(){Dispatch::Done(v)=>v,d=>panic!("{d:?}")}
}
fn patch(buf:&[u32])->Frame<'_>{Frame{w:7,h:5,pitch:8,format:Bgr,scale:2,words:buf}}
fn source(v:&[u32],w:usize,h:usize,gap:usize,format:Format,k:usize)->Frame<'_>{
    Frame{w,h,pitch:w+gap,format,scale:k,words:v}
}
// Expand from source coordinates, independent of both transfer implementations.
fn expected(m:Mode,v:&Frame<'_>)->Vec<u32>{
    let mut flat=vec![0;m.w*m.h];
    let (x,y)=((m.w-v.w*v.scale)/2,(m.h-v.h*v.scale)/2);
    for i in 0..v.h{
        for j in 0..v.w{
            let input=v.words[i*v.pitch+j];
            let mut bytes=input.to_le_bytes();bytes[3]=0;
            if v.format!=m.format{bytes.swap(0,2);}
            for p in 0..v.scale {for q in 0..v.scale{
                flat[(y+i*v.scale+p)*m.w+x+j*v.scale+q]=u32::from_le_bytes(bytes);
            }}
        }
    }
    flat
}
fn verify(d:&Output,reference:&[u32]){
    let actual=d.visible();
    assert_eq!(actual.len(),reference.len());
    assert_eq!(actual.iter().zip(reference).position(|(a,b)|a!=b),None);
    assert!(d.guarded());
}
#[test]
fn every_pixel_and_padding_for_two_formats_odd_strides_and_integer_scale(){
    let mut cases=0;let mut pixels=0usize;
    for (w,h) in [(1usize,1usize),(7,5),(31,17),(113,63)]{
        for (b,p) in [(0,0),(1,11),(97,128)]{
            let mut words=vec![0xaa1234dc;(w+b)*h];
            for y in 0..h {for x in 0..w {
                words[y*(w+b)+x]=u32::from_le_bytes([(5*x+3)as u8,(2*x+7*y)as u8,(x+3*y+88)as u8,0xcf]);
            }}
            for sf in [Bgr,Rgb]{for df in [Bgr,Rgb]{for k in 1..=3{for margin in [0,7]{
                let m=Mode{w:w*k+margin,h:h*k+3*margin,pitch:w*k+margin+p,format:df};
                let mut out=Output::new(m).unwrap();
                let f=||source(&words,w,h,b,sf,k);
                let reference=expected(m,&f());
                assert_eq!(shown(out.post(f(),Route::Cpu)),Via::Software);
                verify(&out,&reference);
                let t=submitted(out.post(f(),dev(m)));
                assert_eq!(out.complete(&t,Completion::Signal),Ok(Via::Simulated));
                verify(&out,&reference);
                assert_eq!(out.stats(),(2,0,0));
                cases+=1; pixels+=reference.len()*2;
            }}}}
        }
    }
    assert_eq!(cases,288);
    println!("SCAN_MATRIX layouts={cases} compared={pixels} canary_faults=0");
}
#[test]
fn unavailable_and_bad_mapping_stay_on_checked_software_transfer(){
    let bytes=[0xf1d62136;40];
    let mut out=Output::new(MID).unwrap();
    let reference=expected(MID,&patch(&bytes));
    assert_eq!(shown(out.post(patch(&bytes),Route::Missing)),Via::Unavailable);
    verify(&out,&reference);
    for i in 0..8{
        let mut m=Mapping::fixture(MID).unwrap();
        match i{0=>m.domain=5,1=>m.base=0,2=>m.base+=4,3=>m.bytes-=4,4=>m.bytes=u64::MAX,
          5=>m.write=true,6=>m.read=false,_=>m.vector=0}
        assert_eq!(shown(out.post(patch(&bytes),Route::Device(m))),Via::InvalidMap);
        verify(&out,&reference);
    }
    assert_eq!(out.stats(),(9,0,0));
}
#[test]
fn preflight_is_atomic_and_diagnostic_mode_is_distinct(){
    let bytes=[0xff1478ab;40];
    let mut out=Output::new(MID).unwrap();
    assert_eq!(GOP.profile(),Profile::Desktop);
    assert_eq!(Mode{w:1024,h:768,pitch:1024,format:Bgr}.profile(),Profile::Diagnostics);
    assert_eq!(Mode{w:1024,h:768,pitch:999,format:Bgr}.profile(),Profile::Unsupported);
    assert_eq!(MID.profile(),Profile::Unsupported);
    shown(out.post(patch(&bytes),Route::Cpu));
    let before=out.visible();
    let fence=submitted(out.post(patch(&bytes),dev(MID)));
    for m in [Mode{w:0,..MID},Mode{pitch:1,..MID},Mode{h:usize::MAX,..MID},Mode{w:usize::MAX,..MID},Mode{pitch:usize::MAX,..MID},Mode{h:0,..MID}]{
        assert_eq!(out.configure(m),Err(Error::Mode));verify(&out,&before);
    }
    assert_eq!(out.complete(&fence,Completion::Signal),Ok(Via::Simulated));
    for i in 0..9{
        let mut f=patch(&bytes);
        match i{0=>f.h=usize::MAX,1=>f.pitch=6,2=>f.w=usize::MAX,3=>f.pitch=usize::MAX,
            4=>f.scale=0,5=>f.scale=4,6=>f.h=0,7=>f.w=0,_=>f.words=&bytes[..39]}
        assert_eq!(out.post(f,dev(MID)).unwrap_err(),Error::Size);
        assert_eq!(out.stats(),(2,0,0));verify(&out,&before);
    }
}
#[test]
fn prior_fences_and_foreign_outputs_never_publish_a_buffer(){
    let mut a=Output::new(MID).unwrap();let mut b=Output::new(MID).unwrap();
    let mut words=[0xff60ccba;40];
    let prior=expected(MID,&patch(&words));
    let t=submitted(a.post(patch(&words),dev(MID)));
    let u=submitted(b.post(patch(&words),dev(MID)));
    words.fill(1);
    assert_eq!(b.complete(&t,Completion::Signal),Err(Error::Stale));
    assert_eq!(a.complete(&u,Completion::DeviceError),Err(Error::Stale));
    assert_eq!(a.post(patch(&words),Route::Cpu).unwrap_err(),Error::Busy);
    assert_eq!(a.stats().0,0);assert!(a.visible().iter().all(|p|*p==0));
    assert_eq!(a.complete(&t,Completion::Signal),Ok(Via::Simulated));
    verify(&a,&prior);
    let v=submitted(a.post(patch(&words),dev(MID)));
    assert_eq!(a.complete(&t,Completion::Signal),Err(Error::Stale));
    assert_eq!(a.complete(&v,Completion::Signal),Ok(Via::Simulated));
    verify(&a,&expected(MID,&patch(&words)));
    assert_eq!(b.complete(&u,Completion::Signal),Ok(Via::Simulated));verify(&b,&prior);
}
#[test]
fn interruption_quarantines_only_abandoned_lease_and_response_is_immediate(){
    for action in 0..4{
        let mut d=Output::new(MID).unwrap();
        let mut words=[0xa081920;40];
        let t=submitted(d.post(patch(&words),dev(MID)));
        let old=d.stats().1;
        assert!(old>0);
        match action{
            0=>assert_eq!(d.reset(),Ok(Some(Via::Reset))),
            1=>{assert_eq!(d.advance(15),Ok(None));assert_eq!(d.advance(16),Ok(Some(Via::Timeout)));},
            2=>assert_eq!(d.complete(&t,Completion::DeviceError),Ok(Via::Fault)),
            _=>assert_eq!(d.complete(&t,Completion::WrongBytes),Ok(Via::Corrupt)),
        }
        assert_eq!(d.stats(),(1,0,old));verify(&d,&expected(MID,&patch(&words)));
        assert_eq!(d.complete(&t,Completion::Signal),Err(Error::Stale));
        words.fill(0xff00a0b0);
        assert_eq!(shown(d.post(patch(&words),dev(MID))),Via::Quarantined);
        verify(&d,&expected(MID,&patch(&words)));
        let mut other=Output::new(MID).unwrap();
        let foreign=submitted(other.post(patch(&words),dev(MID)));
        assert_eq!(d.quiesced(&foreign),Err(Error::Stale));assert_eq!(d.stats(),(2,0,old));
        d.quiesced(&t).unwrap();assert_eq!(d.quiesced(&t),Err(Error::Stale));
        let next=submitted(d.post(patch(&words),dev(MID)));
        assert_eq!(d.complete(&next,Completion::Signal),Ok(Via::Simulated));
        assert_eq!(d.stats(),(3,0,0));
    }
}
#[test]
fn mode_change_stale_signal_and_clock_regression_do_not_reveal_pixels(){
    let mut d=Output::new(MID).unwrap();
    let words=[0xcd123456u32;40];
    d.advance(123).unwrap();
    shown(d.post(patch(&words),Route::Cpu));
    let t=submitted(d.post(patch(&words),dev(MID)));
    d.configure(SMALL).unwrap();
    assert_eq!(d.complete(&t,Completion::Signal),Err(Error::Stale));
    verify(&d,&vec![0;SMALL.w*SMALL.h]);
    assert_eq!(shown(d.post(patch(&words),Route::Cpu)),Via::Software);
    verify(&d,&expected(SMALL,&patch(&words)));
    d.quiesced(&t).unwrap();
    let t=submitted(d.post(patch(&words),dev(SMALL)));
    assert_eq!(d.advance(122),Err(Error::Clock));assert!(d.is_locked());
    assert_eq!(d.complete(&t,Completion::Signal),Err(Error::Stale));d.quiesced(&t).unwrap();
    verify(&d,&vec![0;SMALL.w*SMALL.h]);
    d.configure(MID).unwrap();assert!(d.is_locked());
    assert_eq!(d.post(patch(&words),Route::Cpu).unwrap_err(),Error::Stopped);
}
#[test]
fn full_desktop_pixels_match_after_fallback_and_reset(){
    let doc=b"MEOW OS   /   Display recovery\n\n01  Render Files and Notes\n02  Compare the full image\n03  Reset the simulated device\n04  Continue on the software path\n\nReference screen   1280 x 720\nDesktop surface    1120 x 700";
    let mut v=Vault::seed(71,&[("Display test.txt",doc),("Status.txt",b"host fixture only")]).unwrap();
    let before=v.image();
    let list=v.approve(Right::List,"").unwrap();
    let mut d=Desk::new(&v,list,&HEAP_PIXELS,MAX_BYTES).unwrap();
    assert_eq!(d.input(&mut v,10,Input::Press(49,ALT)),Ok(Effect::Open(App::Files)));
    d.input(&mut v,10,Input::Press(13,0)).unwrap();
    let Effect::Access(pick)=d.input(&mut v,10,Input::Press(13,0)).unwrap() else{panic!()};
    let grant=v.selected(pick.clone()).unwrap();
    assert_eq!(d.open_choice(&mut v,&pick,grant),Ok(Effect::Open(App::Notes)));
    assert_eq!(d.editor().unwrap().text().as_bytes(),doc);
    let mut desktop=Vec::new();
    d.present(&mut v,10,|w|{desktop.extend_from_slice(w);w.len()}).unwrap();
    assert_eq!(desktop.len(),W*H);d.verify_focus().unwrap();
    let f=||source(&desktop,W,H,0,Bgr,1);
    let mut out=Output::new(GOP).unwrap();
    let truth=expected(GOP,&f());
    assert_eq!(shown(out.post(f(),Route::Missing)),Via::Unavailable);
    verify(&out,&truth);
    let t=submitted(out.post(f(),dev(GOP)));
    assert_eq!(out.complete(&t,Completion::Signal),Ok(Via::Simulated));verify(&out,&truth);
    let t=submitted(out.post(f(),dev(GOP)));
    assert_eq!(out.reset(),Ok(Some(Via::Reset)));verify(&out,&truth);
    assert_eq!(out.complete(&t,Completion::Signal),Err(Error::Stale));
    assert_eq!(out.stats(),(3,0,4*1024*1024));
    assert_eq!(v.image(),before);
    let mode=if cfg!(debug_assertions){"checked"}else{"optimized"};
    let path=std::path::Path::new(env!("CARGO_TARGET_DIR")).join(format!("fallback-{mode}"));
    let mut file=std::fs::File::options().write(true).create_new(true).open(path).unwrap();
    let bytes:Vec<u8>=out.visible().into_iter().flat_map(|v|v.to_le_bytes()).collect();
    file.write_all(&bytes).unwrap();file.sync_all().unwrap();
    let alternate=Mode{w:2240,h:1400,pitch:2255,format:Rgb};
    out.quiesced(&t).unwrap();out.configure(alternate).unwrap();
    let f=||source(&desktop,W,H,0,Bgr,2);
    let t=submitted(out.post(f(),dev(alternate)));
    assert_eq!(out.complete(&t,Completion::Signal),Ok(Via::Simulated));
    verify(&out,&expected(alternate,&f()));assert_eq!(out.stats(),(4,0,0));
    println!("SCAN_DESK logical=1120x700 gop=1280x720 pitch=1312 second=2240x1400 pitch=2255 formats=2");
}
