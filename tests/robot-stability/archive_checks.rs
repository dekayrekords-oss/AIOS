use archive_reader::{Archive,Viewer,Focus,Fault,Report};
use std::{path::Path,io::Write};
use aios_text_render::PixelFormat;
use aios_vfs::selected::{Right,Grant};
use desktop_apps::{clients::{Server,Principal,MAX_BYTES,EVENTS},
    files_client::Files,wm::{HEAP_PIXELS,Rect,ScreenInfo},
    notes_client::{CTRL,LEFT,RIGHT,UP,DOWN,HOME,END}};
use vault::Vault;
const NAME:&str="Project.zip";
const W:usize=920;
const H:usize=542;
const MODE:PixelFormat=PixelFormat::GOP_BGR;
fn input(name:&str)->Vec<u8>{std::fs::read(Path::new(env!("CARGO_TARGET_DIR")).join(name)).unwrap()}
fn project()->Vec<u8>{input("project.zip")}
fn area()->Rect{Rect::new(0,0,W as u32,H as u32)}
fn rejected(b:&[u8])->Fault{Archive::inspect(b).err().expect("accepted bad input")}

#[test]
fn writer_corpus_has_exact_file_names_sizes_and_refusals(){
    let raw=input("vectors");
    let mut rest=&raw[..];
    for i in 0..144 {
        let n=u16::from_le_bytes(rest[..2].try_into().unwrap()) as usize;
        let b=&rest[2..2+n];
        rest=&rest[2+n..];
        if i<128{
            let a=Archive::inspect(b).unwrap();
            assert_eq!(a.members().len(),i%13);
            for (j,m)in a.members().iter().enumerate(){
                assert_eq!(m.name(),format!("x{j}/note-{i}.txt"));
                assert_eq!(m.size(),2*((i+j*3)%42));
            }
        }else{
            let wanted=match i{128..=130=>Fault::Duplicate,143=>Fault::Limit,_=>Fault::Name};
            assert_eq!(rejected(b),wanted);
        }
    }
    assert!(rest.is_empty());
    println!("ZIP_WRITER accepted=128 refused=16");
}
#[test]
fn every_prefix_and_full_limit(){
    let good=project();
    for n in 0..good.len(){rejected(&good[..n]);}
    let mut extra=good.clone();extra.push(0);rejected(&extra);
    assert_eq!(Archive::inspect(&good).unwrap().members().len(),5);
    let mut edge=input("edge.zip");
    assert_eq!(edge.len(),3584);
    assert_eq!(Archive::inspect(&edge).unwrap().members()[0].size(),3484);
    edge.push(1);
    assert_eq!(rejected(&edge),Fault::Limit);
    assert!(Archive::inspect(&input("empty.zip")).unwrap().members().is_empty());
    println!("ZIP_END short={} limit=3584",good.len());
}
#[test]
fn single_byte_disagreement_in_any_record_refuses(){
    let b=project();
    for i in 0..b.len(){
        let mut m=b.clone();m[i]^=1;
        rejected(&m);
    }
    let mut changed=b.clone();
    changed[39]^=1;
    assert_eq!(rejected(&changed),Fault::Checksum);
    println!("ZIP_CHANGE rejected={}",b.len());
}
#[test]
fn even_matching_headers_cannot_enable_other_profiles(){
    let b=project();
    let base=b.len()-22;
    let c=u32::from_le_bytes(b[base+16..base+20].try_into().unwrap()) as usize;
    let mut count=0;
    for (ix,val) in [(4,45),(6,1),(6,8),(7,8),(8,8),(18,255),(22,255),(26,255)]{
        let mut t=b.clone();
        t[ix]=val;t[c+ix+2]=val;
        rejected(&t);count+=1;
    }
    let mut link=b.clone();
    link[c+38..c+42].copy_from_slice(&0xa1ff_0000u32.to_le_bytes());
    assert_eq!(rejected(&link),Fault::Profile);
    for at in [c+42,c+46+9+42,base+16,base+12]{
        let mut t=b.clone();t[at..at+4].fill(255);rejected(&t);
    }
    let mut over=b.clone();
    for at in [18,22,c+20,c+24]{over[at..at+4].fill(255);}
    assert_eq!(rejected(&over),Fault::Shape);
    // Both names changed. The payload and header checksums still agree.
    let mut t=b.clone();
    for at in [30,c+46] {t[at..at+9].copy_from_slice(b"../bad.rs");}
    assert_eq!(rejected(&t),Fault::Name);
    assert_eq!(count,8);
}
fn server()->(Server,Principal){
    let mut s=Server::new(ScreenInfo::new(W,H,MODE),&HEAP_PIXELS).unwrap();
    let p=s.grant(77,true,MAX_BYTES).unwrap();
    (s,p)
}
fn documents(bytes:&[u8])->Vault{
    Vault::seed(77,&[(NAME,bytes),("Sibling.txt",b"unrelated")]).unwrap()
}
fn choose(s:&mut Server,p:Principal,v:&mut Vault)->Grant{
    let list=v.approve(Right::List,"").unwrap();
    let mut picker=Files::open(&mut s.endpoint(p).unwrap(),area(),MODE).unwrap();
    s.key(13,true,0).unwrap();
    v.step(&mut picker,&mut s.endpoint(p).unwrap(),list).unwrap();
    assert_eq!(picker.selected().unwrap().name,NAME);
    s.key(13,true,0).unwrap();
    let intent=v.step(&mut picker,&mut s.endpoint(p).unwrap(),list).unwrap();
    let g=v.selected(intent).unwrap();
    picker.close(&mut s.endpoint(p).unwrap()).unwrap();g
}
struct Session{v:Vault,s:Server,p:Principal,g:Grant,r:Viewer}
impl Session{
    fn from(bytes:&[u8])->Self{
        let(mut s,p)=server();
        let mut v=documents(bytes);
        let g=choose(&mut s,p,&mut v);
        let r=Viewer::open(&mut s.endpoint(p).unwrap(),&mut v,g,area(),MODE).unwrap();
        Self{v,s,p,g,r}
    }
    fn event(&mut self,key:u16)->Result<Option<Report>,Fault>{
        if key!=0{self.s.key(key,true,0).unwrap();}
        self.r.step(&mut self.s.endpoint(self.p).unwrap(),&mut self.v)
    }
    fn show(&mut self,key:u16)->Report{self.event(key).unwrap().unwrap()}
    fn display(&mut self)->Vec<u32>{
        let mut screen=vec![];
        assert!(self.s.present(|r,pixels,_|{screen.extend_from_slice(pixels);r.pixels})>0);
        assert_eq!(screen.len(),W*H);screen
    }
}
#[test]
fn picker_to_read_only_source_and_back(){
    let mut x=Session::from(&project());
    let original=documents(&project()).image();
    assert_eq!(x.v.image(),original);
    let first=x.show(0);
    assert_eq!(first.active,Focus::Tree);
    assert_eq!(first.names,["README.md","src/lib.rs","src/units.rs","assets/route.dat","Cargo.toml"]);
    assert_eq!(first.excerpt.as_deref(),Some("Trail markers"));
    let cover=x.display();
    assert_eq!(x.show(DOWN).functions,[4,8,12]);
    assert_eq!(x.show(13).active,Focus::Code);
    let r=x.show(b'n'.into());
    assert_eq!(r.line,4);
    assert_eq!(r.excerpt.as_deref(),Some("pub fn next(at: usize, end: usize) -> usize {"));
    let screen=x.display();
    assert!(screen.iter().zip(&cover).filter(|(a,b)|a!=b).count()>5000);
    let mode=if cfg!(debug_assertions){"checked"}else{"optimized"};
    let path=Path::new(env!("CARGO_TARGET_DIR")).join(format!("archive-{mode}"));
    let mut file=std::fs::File::options().write(true).create_new(true).open(path).unwrap();
    let raw:Vec<u8>=screen.into_iter().flat_map(u32::to_le_bytes).collect();
    file.write_all(&raw).unwrap();file.sync_all().unwrap();
    for (k,no)in [(110,8),(110,12),(110,4),(112,12),(UP,11),(DOWN,12),(HOME,1),(END,15)]{
        assert_eq!(x.show(k).line,no);
    }
    assert_eq!(x.show(9).active,Focus::Tree);
    assert_eq!(x.show(END).index,4);
    assert_eq!(x.show(UP).excerpt,None);
    assert_eq!(x.show(13).active,Focus::Tree);
    assert_eq!(x.show(HOME),first);
    assert_eq!(x.display(),cover);
    assert_eq!(x.event(27),Ok(None));assert_eq!(x.event(0),Ok(None));
    assert_eq!(x.s.used(x.p),Ok(0));
    assert_eq!(x.v.image(),original);
    println!("ZIP_DESK files=5 functions=3 changes=0");
}
#[test]
fn limits_wrapping_and_binary_fallback(){
    let mut x=Session::from(&input("opaque.zip"));
    for i in 0..4{
        let denied=x.show(13);
        assert_eq!(denied.index,i);
        assert_eq!(denied.active,Focus::Tree);
        assert_eq!(denied.excerpt,None);x.show(DOWN);
    }
    assert_eq!(x.show(13).excerpt.as_deref(),Some(""));
    assert_eq!(x.event(27),Ok(None));
    let mut x=Session::from(&input("empty.zip"));
    for k in[0,13,9,UP,DOWN,END,RIGHT,110]{
        let r=x.show(k);assert!(r.names.is_empty());assert_eq!(r.line,0);
    }
    assert_eq!(x.event(27),Ok(None));
    let mut x=Session::from(&input("long.zip"));
    assert_eq!(x.show(13).functions,[1,153]);
    let long=x.show(DOWN);assert_eq!(long.excerpt.as_ref().unwrap().len(),203);
    let start=x.display();
    for _ in 0..30 {assert_eq!(x.show(RIGHT),long);}
    let end=x.display();
    assert_ne!(start,end);
    for _ in 0..30 {x.show(LEFT);}
    assert_eq!(x.display(),start);
    assert_eq!(x.show(110).line,153);
    assert_eq!(x.show(110).line,1);
    assert_eq!(x.event(27),Ok(None));
}
#[test]
fn denied_access_and_corrupt_file_never_allocate_a_surface(){
    let (mut s,p)=server();
    for bytes in [project(),project()[..200].to_vec()]{
        let mut v=documents(&bytes);let old=v.image();
        for right in [Right::List,Right::Replace,Right::Read]{
            let g=v.approve(right,if right==Right::List{""}else{NAME}).unwrap();
            if right==Right::Read && bytes.len()>200 { v.deny(g); }
            let result=Viewer::open(&mut s.endpoint(p).unwrap(),&mut v,g,area(),MODE);
            if right!=Right::Read || bytes.len()>200 {assert!(matches!(result,Err(Fault::Access)));}
            else {assert!(matches!(result,Err(Fault::Shape|Fault::Limit)));}
            assert_eq!(s.used(p),Ok(0));
            assert_eq!(v.image(),old);
        }
    }
    let mut v=Vault::seed(77,&[("look.txt",&project())]).unwrap();
    let g=v.approve(Right::Read,"look.txt").unwrap();
    assert!(matches!(Viewer::open(&mut s.endpoint(p).unwrap(),&mut v,g,area(),MODE),Err(Fault::Profile)));
    assert_eq!(s.used(p),Ok(0));
}
#[test]
fn access_withdrawal_closes_surface_at_the_next_pump(){
    for expiry in [false,true]{
        let mut x=Session::from(&project());
        let b=x.v.image();
        x.show(DOWN);x.show(13);
        let active=x.display();
        assert!(x.s.used(x.p).unwrap()>0);
        if expiry{x.v.expire();}else{x.v.deny(x.g);}
        assert_eq!(x.event(0),Err(Fault::Access));
        assert_eq!(x.event(0),Ok(None));
        assert_eq!(x.s.used(x.p),Ok(0));
        assert_ne!(active,x.display());
        assert_eq!(x.v.image(),b);
    }
}
#[test]
fn modified_input_loss_and_retry(){
    let mut x=Session::from(&project());
    let held=x.show(0);
    for k in [DOWN,13,27,9]{
        x.s.key(k,true,CTRL).unwrap();assert_eq!(x.show(0),held);
        x.s.key(k,false,0).unwrap();assert_eq!(x.show(0),held);
    }
    for _ in 0..=EVENTS{x.s.key(DOWN,true,0).unwrap();}
    let lost=x.show(0);
    assert!(lost.gap);assert_eq!(lost.index,0);
    assert_eq!(x.show(0),held);
    assert_eq!(x.show(DOWN).index,1);
    assert_eq!(x.event(27),Ok(None));
}

#[test]
fn rendered_header_keeps_three_disjoint_labels(){
    use desktop_apps::app_surface::{brand,band,text,SIDE,SOFT,INK,MINT};
    use aios_text_render::Surface;
    let mut compared=0;
    for (width,height)in [(482usize,202usize),(W,H),(1280,720)]{
        let mut s=Server::new(ScreenInfo::new(width,height,MODE),&HEAP_PIXELS).unwrap();
        let p=s.grant(77,true,MAX_BYTES).unwrap();
        let mut v=documents(&project());
        let g=v.approve(Right::Read,NAME).unwrap();
        let mut rect=Rect::new(0,0,width as u32,height as u32);
        if width==1280{
            let max=desktop_apps::wm::MAX_WINDOW_PIXELS;
            assert_eq!(max,1024*768);
            assert!((width-2)*(height-22)>max);
            assert!(matches!(Viewer::open(&mut s.endpoint(p).unwrap(),&mut v,g,rect,MODE),Err(Fault::Surface)));
            assert_eq!(s.used(p),Ok(0));
            rect.h=637;
            assert!((width-2)*(rect.h as usize-22)<=max);
            println!("ZIP_ALLOCATION oversized_refused=1 height=615");
        }
        let mut r=Viewer::open(&mut s.endpoint(p).unwrap(),&mut v,g,rect,MODE).unwrap();
        assert!(r.step(&mut s.endpoint(p).unwrap(),&mut v).unwrap().is_some());
        let w=width-2;
        let mut ref_pixels=vec![0u32;44*w];
        {
            let mut m=Surface::new(&mut ref_pixels,w,44,w,MODE).unwrap();
            band(&mut m,0,0,w,44,SIDE);
            brand(&mut m,16,12);
            band(&mut m,112,13,1,14,SOFT);
            text(&mut m,128,16,112,"PROJECT READER",INK);
            text(&mut m,w-166,16,152,"ZIP   /   READ ONLY",MINT);
        }
        assert!(s.present(|stats,words,_|{
            for y in 0..44 {
                let start=(21+y)*width+1;
                let got=&words[start..start+w];
                let wanted=&ref_pixels[y*w..y*w+w];
                assert!(got==wanted,"header width={w} row={y}");
                compared+=w;
            }
            stats.pixels
        })>0);
        r.close(&mut s.endpoint(p).unwrap()).unwrap();
        assert_eq!(s.used(p),Ok(0));
    }
    assert_eq!(compared,44*(480+918+1278));
    println!("ZIP_HEADER layouts=3 pixels={compared}");
}
