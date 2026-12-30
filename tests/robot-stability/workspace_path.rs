use work_path::*;
use work_shell::{App,W,H};
use work_runtime::{State,Stop};
use aios_ps2kbd::{InputQueue,InputEvent as E,InputConsumer,Decoder,MouseButton};
use desktop_apps::wm::HEAP_PIXELS;
use std::io::Write;

struct Directory{sig:[u8;4],catalog:Vec<u8>,data:Vec<Vec<u8>>,pos:usize,key:u16}
impl Firmware for Directory{
    fn select(&mut self,k:u16){self.pos=0;self.key=k;}
    fn byte(&mut self)->u8{
        let data:&[u8]=match self.key{
            0=>&self.sig,0x19=>&self.catalog,
            k if k>=0x20=>self.data.get((k-0x20) as usize).map_or(&[],Vec::as_slice),
            _=>&[],
        };
        let b=data.get(self.pos).copied().unwrap_or(0);
        self.pos+=1;
        b
    }
}
fn directory(files:&[(&str,&[u8])])->Directory{
    let mut c=(files.len() as u32).to_be_bytes().to_vec();
    let mut data=vec![];
    for (i,&(n,v)) in files.iter().enumerate(){
        c.extend((v.len() as u32).to_be_bytes());
        c.extend((0x20+i as u16).to_be_bytes());
        c.extend([0,0]);
        let mut name=[0;56];
        name[..n.len()].copy_from_slice(n.as_bytes());
        c.extend(name);
        data.push(v.to_vec());
    }
    Directory{sig:*b"QEMU",catalog:c,data,pos:0,key:0}
}
const DESK:(&str,&[u8])=("opt/aios.boot",b"desktop");
const PROFILE:(&str,&[u8])=("opt/meow.workspace",b"workspace-v1");
const TABLE:(&str,&[u8])=("etc/table-loader",b"table");
#[test]
fn exclusive_profile(){
    for a in [[DESK,TABLE,PROFILE],[PROFILE,DESK,TABLE],[TABLE,PROFILE,DESK]]{
        assert!(requested(&mut directory(&a)));
    }
    assert!(requested(&mut directory(&[DESK,PROFILE])));
    for a in [vec![],vec![DESK],vec![TABLE,PROFILE],vec![DESK,TABLE],
              vec![DESK,PROFILE,DESK],vec![PROFILE,PROFILE,DESK],
              vec![PROFILE,DESK,("opt/aios.servo",b"1")],
              vec![PROFILE,DESK,("opt/other",b"")],vec![("opt/aios.boot",b"desktop\0"),PROFILE],
              vec![DESK,("opt/meow.workspace",b"workspace-v2")],
              vec![("opt/aios.boot",b"Desktop"),PROFILE],vec![DESK,PROFILE,("",b"")]]{
        assert!(!requested(&mut directory(&a)));
    }
    for i in 0..4{
        let mut p=directory(&[DESK,PROFILE]);p.sig[i]^=1;assert!(!requested(&mut p));
    }
    for i in 0..19{
        let mut p=directory(&[DESK,PROFILE]);if i<7{p.data[0][i]^=1;}else{p.data[1][i-7]^=1;}
        assert!(!requested(&mut p));
    }
}
#[test]
fn malformed_directory(){
    let build=||directory(&[DESK,PROFILE]);
    for i in 0..=76{
        let mut p=build();p.catalog.truncate(i);assert!(!requested(&mut p));
    }
    for n in [0u32,1,3,256,257,u32::MAX]{
        let mut p=build();p.catalog[..4].copy_from_slice(&n.to_be_bytes());assert!(!requested(&mut p));
    }
    for n in [0u16,0x19,0x1f,0x20,0x4000,0xffff]{
        let mut p=build();p.catalog[72..74].copy_from_slice(&n.to_be_bytes());assert!(!requested(&mut p));
    }
    for i in (4..132).filter(|i|!matches!(*i,8|9|72|73)){
        let mut p=build();p.catalog[i]^=1;assert!(!requested(&mut p),"{i}");
    }
    for n in ["contains space","\n","bø","01234567012345670123456701234567012345670123456701234567"]{
        assert!(!requested(&mut directory(&[DESK,(n,b"z"),PROFILE])));
    }
}

const PAD:u32=0x4657_fdfe;
fn mode(format:Format)->Mode{
    Mode{width:1280,height:800,stride:1293,bytes:1293*800*4,identity:0x4200,format}
}
struct Screen{m:Mode,buf:Vec<u32>,writes:usize,short:usize,shift:usize}
impl Output for Screen{
    fn mode(&self)->Option<Mode>{Some(self.m)}
    fn write(&mut self,expect:Mode,x:usize,y:usize,row:&[u32])->usize{
        assert_eq!(expect,self.m);
        assert!(y<self.m.height && x+row.len()<=self.m.width && (1..=W).contains(&row.len()));
        let start=1+y*self.m.stride+x;
        self.writes+=1;
        let n=row.len()-usize::from(self.short==self.writes);
        self.buf[start..start+n].copy_from_slice(&row[..n]);
        if self.writes==self.shift{self.m.identity+=4;}
        n
    }
}
impl Screen{
    fn new(f:Format)->Self{
        let m=mode(f);
        Self{m,buf:vec![PAD;m.stride*m.height+2],writes:0,short:0,shift:0}
    }
    fn check(&self,drawing:Option<&[u32]>){
        assert_eq!((self.buf[0],*self.buf.last().unwrap()),(PAD,PAD));
        for j in 0..800{
            for i in 0..1293{
                let expected=if i>=1280{PAD}
                else if (80..1200).contains(&i) && (50..750).contains(&j){
                    let [a,b,c,d]=drawing.map_or(0,|p|p[(j-50)*1120+i-80]).to_le_bytes();
                    u32::from_le_bytes(if self.m.format==Format::Rgb{[c,b,a,d]}else{[a,b,c,d]})
                }else{0};
                assert_eq!(self.buf[1+1293*j+i],expected,"{i} {j}");
            }
        }
    }
    fn store(&self,tag:&str){
        let profile=if cfg!(debug_assertions){"checked"}else{"optimized"};
        let f=std::path::Path::new(env!("CARGO_TARGET_DIR")).join(format!("path-{tag}-{profile}"));
        let mut w=std::fs::File::options().create_new(true).write(true).open(f).unwrap();
        for j in 0..800{
            let a=j*1293+1;
            let row:Vec<u8>=self.buf[a..a+1280].iter().flat_map(|v|v.to_le_bytes()).collect();
            w.write_all(&row).unwrap();
        }
        w.sync_all().unwrap();
    }
}
#[test]
fn geometry_and_overflow(){
    let m=mode(Format::Bgr);
    assert_eq!(Plane::bind(m).unwrap().origin(),(80,50));
    assert_eq!(Plane::bind(Mode{width:1281,height:799,..m}).unwrap().origin(),(80,49));
    assert_eq!(Plane::bind(Mode{width:W,height:H,stride:W,bytes:4*W*H,..m}).unwrap().origin(),(0,0));
    for bad in [Mode{width:W-1,..m},Mode{height:H-1,..m},Mode{width:4097,stride:4097,bytes:4097*4*800,..m},
        Mode{height:2161,bytes:2161*4*1293,..m},Mode{stride:1279,..m},Mode{stride:usize::MAX,..m},
        Mode{bytes:m.bytes-1,..m},Mode{bytes:usize::MAX,..m},Mode{identity:0,..m},
        Mode{identity:9,..m},Mode{identity:u64::MAX-3,..m}]{
        assert!(Plane::bind(bad).is_none());
    }
}
#[test]
fn exact_both_formats(){
    let drawing:Vec<u32>=(0..W*H).map(|i|(i as u32).wrapping_mul(0x573a_550b)).collect();
    for f in [Format::Bgr,Format::Rgb]{
        let mut s=Screen::new(f);
        let plane=Plane::bind(s.m).unwrap();
        assert_eq!(plane.transfer(&mut s,&drawing[..W*H-1]),0);
        assert_eq!(s.writes,0);
        assert!(plane.clear(&mut s));s.check(None);
        assert_eq!(plane.transfer(&mut s,&drawing),W*H);
        s.check(Some(&drawing));
        assert_eq!(s.writes,2300);
    }
    println!("PLANE words=784000 margin=80x50 stride=1293 formats=2");
}
#[test]
fn refuse_partial_or_moved_output(){
    let src=vec![1;W*H];
    for row in [1,88,700]{
        for shift in [false,true]{
            let mut s=Screen::new(Format::Rgb);
            if shift{s.shift=row;}else{s.short=row;}
            let p=Plane::bind(s.m).unwrap();
            assert_eq!(p.transfer(&mut s,&src),0);
            assert_eq!(s.writes,row);
        }
    }
    let mut s=Screen::new(Format::Bgr);
    let p=Plane::bind(s.m).unwrap();
    s.m.stride+=1;
    assert_eq!(p.transfer(&mut s,&src),0);assert!(!p.clear(&mut s));assert_eq!(s.writes,0);
}

fn drain(q:&InputQueue)->Drain{Drain{feed:Feed::default(),audit:q.audit(),neutral:true}}
struct Desk{p:Path,screen:Screen,q:InputQueue,t:u64}
impl Desk{
    fn start()->Self{
        let q=InputQueue::new();
        let mut screen=Screen::new(Format::Bgr);
        let t=1_000_000;
        let p=Path::begin(drain(&q),&HEAP_PIXELS,1_000_000,t,&mut screen).unwrap();
        assert_eq!((p.frames(),p.focus(),p.state()),(1,None,State::Ready));
        Self{p,screen,q,t}
    }
    fn events(&mut self,events:&[E],neutral:bool)->Result<State,Reason>{
        self.t+=2000;
        for &event in events{self.q.push(event);}
        let b:Vec<_>=std::iter::from_fn(||self.q.pop_for(InputConsumer::Desktop)).collect();
        self.p.poll(self.t,&b,Drain{neutral,..drain(&self.q)},&mut self.screen)
    }
    fn raw(&mut self,bytes:&[u8])->State{
        let mut dec=Decoder::new();
        let ev:Vec<_>=bytes.iter().filter_map(|b|dec.push(*b).map(E::Key)).collect();
        assert_eq!((dec.malformed(),dec.spurious_releases(),dec.prefix_restarts()),(0,0,0));
        self.events(&ev,true).unwrap()
    }
    fn stopped(&mut self,r:Reason){
        let w=self.screen.writes;
        assert_eq!(self.p.stopped(),Some(r));
        assert_eq!(self.events(&[],true),Err(r));
        assert_eq!(self.screen.writes,w);
    }
}
const ACCEPT:&[u8]=&[29,28,156,157];
#[test]
fn open_with_a_real_neutral_boundary(){
    let mut s=Desk::start();s.screen.store("welcome");
    for _ in 0..1000{assert_eq!(s.raw(&[]),State::Ready);}
    assert_eq!(s.p.frames(),1);
    s.raw(&[56,2,130,184]);s.raw(&[19,147]);
    assert_eq!(s.p.focus(),Some(App::Files));
    assert_eq!(s.raw(&[28,156]),State::Question);
    for _ in 0..10{assert_eq!(s.events(&[],false),Ok(State::Question));}
    assert_eq!(s.raw(ACCEPT),State::Question);
    assert_eq!(s.p.focus(),Some(App::Files));
    assert_eq!(s.raw(&[]),State::Question);assert_eq!(s.raw(ACCEPT),State::Ready);
    assert_eq!(s.p.focus(),Some(App::Notes));
    s.screen.store("reading");
    println!("PATH selected=1 neutral=1 incomplete_blocked=1 opened=1 idle=1000 repaints=0");
}
#[test]
fn mouse_and_discard(){
    let mut s=Desk::start();
    let b=|pressed|E::Button{button:MouseButton::Left,pressed};
    s.events(&[E::PointerMove{dx:470,dy:382},b(true)],false).unwrap();
    assert_eq!(s.p.focus(),None);
    s.events(&[b(false)],true).unwrap();
    assert_eq!(s.p.focus(),Some(App::Notes));
    s.raw(&[30,158]);
    assert_eq!(s.raw(&[29,16,144,157,29,28,156,157]),State::Question);
    assert_eq!(s.raw(&[]),State::Question);assert_eq!(s.raw(ACCEPT),State::Exited);
    s.screen.check(None);s.stopped(Reason::Closed);
}
#[test]
fn interrupted_display_fails_closed(){
    let mut s=Desk::start();
    s.screen.short=s.screen.writes+700;
    let v=E::PointerMove{dx:333,dy:152};
    let e=Reason::Session(Stop::Transfer);
    assert_eq!(s.events(&[v],true),Err(e));s.stopped(e);
    let mut s=Desk::start();s.screen.m.identity+=4;
    assert_eq!(s.events(&[],true),Err(Reason::Display));s.stopped(Reason::Display);
    let mut s=Desk::start();s.raw(&[29,16,144,157]);s.raw(&[]);
    s.screen.short=s.screen.writes+1;
    let mut d=Decoder::new();
    let v:Vec<_>=ACCEPT.iter().filter_map(|b|d.push(*b).map(E::Key)).collect();
    assert_eq!(s.events(&v,true),Err(Reason::Display));s.stopped(Reason::Display);
}
#[test]
fn all_feed_channels_are_terminal(){
    for i in 0..8{
        let mut s=Desk::start();let mut d=drain(&s.q);
        let f=&mut d.feed;
        *[&mut f.keyboard_error,&mut f.prefix_restart,&mut f.release_error,&mut f.controller_error,
           &mut f.protocol_error,&mut f.auxiliary_lost,&mut f.mouse_resync,&mut f.mouse_overflow][i]=1;
        assert_eq!(s.p.poll(s.t,&[],d,&mut s.screen),Err(Reason::Loss));s.stopped(Reason::Loss);
    }
}
#[test]
fn lost_ownership(){
    for neutral in [false,true]{
        let mut s=Desk::start();
        s.q.push(E::PointerMove{dx:1,dy:0});
        assert!(s.q.pop_for(InputConsumer::Shell).is_some());
        let err=if neutral{Reason::Session(Stop::Input)}else{Reason::Loss};
        assert_eq!(s.events(&[],neutral),Err(err));s.stopped(err);
    }
    let mut s=Desk::start();let old=drain(&s.q);s.raw(&[30,158]);
    assert_eq!(s.p.poll(s.t,&[],old,&mut s.screen),Err(Reason::Session(Stop::Input)));
    s.stopped(Reason::Session(Stop::Input));
}
#[test]
fn setup_and_clock(){
    let mut o=Screen::new(Format::Bgr);
    let d=drain(&InputQueue::new());
    let begin=|o:&mut Screen,q,hz|Path::begin(q,&HEAP_PIXELS,hz,7,o).err();
    for hz in [0,999_999,20_000_000_001,u64::MAX]{assert_eq!(begin(&mut o,d,hz),Some(Reason::Clock));}
    assert_eq!(begin(&mut o,Drain{neutral:false,..d},1_000_000),Some(Reason::Loss));
    let mut bad=d;bad.feed.release_error=u32::MAX;
    assert_eq!(begin(&mut o,bad,1_000_000),Some(Reason::Loss));assert_eq!(o.writes,0);
    o.short=33;assert_eq!(begin(&mut o,d,1_000_000),Some(Reason::Display));
    assert_eq!(o.writes,33);
    let mut s=Desk::start();
    s.raw(&[]);
    assert_eq!(s.p.poll(s.t-1,&[],d,&mut s.screen),Err(Reason::Clock));s.stopped(Reason::Clock);
}
