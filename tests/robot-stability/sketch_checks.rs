use aios_vfs::selected::{Grant,Right};
use desktop_apps::{clients::MAX_BYTES,wm::HEAP_PIXELS,
    notes_client::{Home,Issue,Destination,CTRL,SHIFT,LEFT,UP,RIGHT,DOWN}};
use work_shell::{ALT,Desk,Input,App,Effect,Fault,LaunchState,H,W,access::*};
use vault::Vault;
use publication::Loss;
use std::io::Write;

const FILE:&str="path.pbm";
const SAVE:u16=115;
const CLOSE:u16=119;
const SAME:u64=51;
fn begin(v:&mut Vault)->Desk{
    let g=v.approve(Right::List,"").unwrap();
    let mut d=Desk::new(v,g,&HEAP_PIXELS,MAX_BYTES).unwrap();
    d.enable_drawings(v).unwrap();d
}
fn ready()->(Vault,Desk){
    let mut v=Vault::seed(SAME,&[]).unwrap();
    let mut d=begin(&mut v);
    assert_eq!(key(&mut d,&mut v,51,ALT),Effect::Open(App::Canvas));
    (v,d)
}
fn cmd(d:&mut Desk,v:&mut Vault,c:u16,m:u8)->Result<Effect,Fault>{d.input(v,10,Input::Press(c,m))}
fn key(d:&mut Desk,v:&mut Vault,c:u16,m:u8)->Effect{cmd(d,v,c,m).unwrap()}
fn frame(d:&mut Desk,v:&mut Vault)->Vec<u32>{
    let mut words=vec![];
    d.present(v,10,|p|{words.extend_from_slice(p);p.len()}).unwrap();
    d.verify_focus().unwrap();
    assert_eq!(words.len(),W*H);words
}
fn save_file(tag:&str,bytes:&[u8]){
    let mode=if cfg!(debug_assertions){"checked"}else{"optimized"};
    let mut file=std::fs::File::options().write(true).create_new(true)
        .open(std::path::Path::new(env!("CARGO_TARGET_DIR")).join(format!("sketch-{tag}-{mode}"))).unwrap();
    file.write_all(bytes).unwrap();file.sync_all().unwrap();
}
fn pick(d:&mut Desk,v:&mut Vault,name:&str)->Grant{
    assert_eq!(key(d,v,SAVE,CTRL),Effect::Destination(Destination::Create));
    assert!(d.modal());
    let g=v.approve(Right::Create,name).unwrap();
    d.finish(v,Some(g)).unwrap();g
}
fn bytes(v:&mut Vault,name:&str)->Vec<u8>{
    let grant=v.approve(Right::Read,name).unwrap();
    v.read(grant).unwrap().1
}
fn open(d:&mut Desk,v:&mut Vault)->Result<Effect,Fault>{
    key(d,v,49,ALT);
    key(d,v,13,0);
    let Effect::Access(req)=key(d,v,13,0)else{panic!("missing selection")};
    let g=v.selected(req.clone()).unwrap();
    d.open_choice(v,&req,g)
}
fn raster(bits:[u64;32])->Vec<u8>{
    let mut s="P1\n64 32\n".to_owned();
    for n in bits {
        let digits=format!("{:064b}",n.reverse_bits());
        s.push_str(&digits);s.push('\n');
    }
    s.into_bytes()
}
fn tap(d:&mut Desk,v:&mut Vault,x:i32,y:i32,down:bool){
    let r=App::Canvas.client();
    assert_eq!(d.input(v,10,Input::Pointer(r.x+14+8*x,r.y+64+8*y,down)),Ok(Effect::Received(App::Canvas)));
}
#[test]
fn new_name_visible_before_one_write_and_full_portable_readback(){
    let(mut v,mut d)=ready();
    let init=v.image();
    frame(&mut d,&mut v);
    let mut expected=[0u64;32];
    for (x,y) in [(0,0),(63,31),(8,22),(8,9),(17,9),(17,22),(35,22),(35,12),(38,9),(54,9)]{
        tap(&mut d,&mut v,x,y,true);tap(&mut d,&mut v,x,y,false);expected[y as usize]|=1u64<<x;
    }
    for (a,b) in [(8,17),(35,54)]{
        tap(&mut d,&mut v,a,9,true);tap(&mut d,&mut v,b,9,true);tap(&mut d,&mut v,b,9,false);
        for x in a..=b{expected[9]|=1u64<<x;}
    }
    for x in [8,17,35]{
        tap(&mut d,&mut v,x,9,true);tap(&mut d,&mut v,x,22,true);tap(&mut d,&mut v,x,22,false);
        for row in &mut expected[9..=22]{*row|=1u64<<x;}
    }
    assert_eq!(d.marks(),expected);
    assert!(d.tile(App::Canvas).dirty);
    pick(&mut d,&mut v,FILE);
    assert_eq!(cmd(&mut d,&mut v,13,CTRL),Err(Fault::Busy));
    assert_eq!(d.present(&mut v,10,|w|w.len()-1),Err(Fault::Transfer));
    assert_eq!(cmd(&mut d,&mut v,13,CTRL),Err(Fault::Busy));
    assert_eq!(v.image(),init);
    assert_eq!(cmd(&mut d,&mut v,32,0),Err(Fault::Busy));
    assert_eq!(d.marks(),expected);
    assert_eq!(cmd(&mut d,&mut v,50,ALT),Err(Fault::Busy));
    key(&mut d,&mut v,27,0);assert!(!d.modal());assert_eq!(v.image(),init);
    pick(&mut d,&mut v,FILE);
    let page=frame(&mut d,&mut v);
    save_file("confirm",&page.iter().flat_map(|w|w.to_le_bytes()).collect::<Vec<_>>());
    assert_eq!(key(&mut d,&mut v,13,CTRL),Effect::Shell);
    assert_eq!(d.drawing_name(),Some(FILE));assert!(!d.tile(App::Canvas).dirty);
    let image=v.image();assert_ne!(image[0],init[0]);assert_eq!(image[1..],init[1..]);
    let data=bytes(&mut v,FILE);assert_eq!(data,raster(expected));save_file("drawing",&data);
    key(&mut d,&mut v,13,CTRL);assert_eq!(v.image(),image);
    assert_eq!(key(&mut d,&mut v,CLOSE,CTRL),Effect::Closed(App::Canvas));
    let mut cold=Vault::mount(SAME,&image).unwrap();
    let mut desk=begin(&mut cold);
    assert_eq!(open(&mut desk,&mut cold),Ok(Effect::Open(App::Canvas)));
    assert_eq!(desk.marks(),expected);assert!(!desk.tile(App::Canvas).dirty);
    assert_eq!(desk.drawing_name(),Some(FILE));assert_eq!(cold.image(),image);
    let page=frame(&mut desk,&mut cold);
    save_file("opened",&page.iter().flat_map(|w|w.to_le_bytes()).collect::<Vec<_>>());
    println!("DRAW_FILE pixels=2048 bytes={} sibling_changes=0",data.len());
}
#[test]
fn close_always_needs_a_fresh_choice_for_changes(){
    let(mut v,mut d)=ready();
    for k in [UP,LEFT,RIGHT,DOWN,32]{key(&mut d,&mut v,k,0);}
    let marked=d.marks();assert_eq!(marked[12],1<<16);
    assert_eq!(key(&mut d,&mut v,CLOSE,CTRL),Effect::Keep);
    assert_eq!(cmd(&mut d,&mut v,13,CTRL),Err(Fault::Busy));
    frame(&mut d,&mut v);
    assert_eq!(cmd(&mut d,&mut v,13,0),Err(Fault::Busy));
    assert_eq!(cmd(&mut d,&mut v,13,CTRL|SHIFT),Err(Fault::Busy));
    assert_eq!(key(&mut d,&mut v,27,0),Effect::Keep);
    assert_eq!(d.marks(),marked);
    key(&mut d,&mut v,CLOSE,CTRL);
    frame(&mut d,&mut v);
    d.input(&mut v,10,Input::Disconnect).unwrap();
    assert!(!d.modal());assert_eq!(d.marks(),marked);
    key(&mut d,&mut v,CLOSE,CTRL);
    frame(&mut d,&mut v);
    assert_eq!(key(&mut d,&mut v,13,CTRL),Effect::Closed(App::Canvas));
    assert_eq!(d.marks(),[0;32]);assert_eq!(d.resources(),Ok((0,0)));
    key(&mut d,&mut v,51,ALT);
    assert_eq!(d.drawing_name(),None);assert!(!d.tile(App::Canvas).dirty);
    assert_eq!(d.enable_drawings(&v),Err(Fault::Busy));
}
#[test]
fn revoked_expired_busy_and_denied_create_do_not_modify_storage(){
    for case in 0..6{
        let(mut v,mut d)=ready();let init=v.image();
        key(&mut d,&mut v,32,0);let marks=d.marks();
        let g=pick(&mut d,&mut v,FILE);
        frame(&mut d,&mut v);
        match case{
            0=>v.deny(g),
            1=>v.expire(),
            2=>v.read_only(),
            3=>v.space=0,
            4=>{
                d.input(&mut v,10,Input::Disconnect).unwrap();
                assert!(!d.modal());
            }
            _=>{
                let mut another=Vault::seed(99,&[]).unwrap();
                assert!(cmd(&mut d,&mut another,13,CTRL).is_err());
                assert!(!d.modal());
            }
        }
        let answer=cmd(&mut d,&mut v,13,CTRL);
        if case<4{assert!(answer.is_err());}
        assert_eq!(v.image(),init);
        assert_eq!(d.marks(),marks);assert!(d.tile(App::Canvas).dirty);
        assert!(!d.modal());assert_eq!(d.drawing_name(),None);
    }
}

#[test]
fn earlier_approval_cannot_replace_a_racing_create(){
    let(mut v,mut d)=ready();
    key(&mut d,&mut v,32,0);
    pick(&mut d,&mut v,FILE);
    frame(&mut d,&mut v);
    let other=v.approve(Right::Create,FILE).unwrap();
    v.store(other,Destination::Create,"belongs to the other writer").unwrap();
    let actual=v.image();
    assert!(cmd(&mut d,&mut v,13,CTRL).is_err());
    assert_eq!(v.image(),actual);assert!(d.tile(App::Canvas).dirty);
    assert_eq!(bytes(&mut v,FILE),b"belongs to the other writer");
    for g in [v.approve(Right::Read,FILE).unwrap(),v.approve(Right::Replace,FILE).unwrap()]{
        key(&mut d,&mut v,SAVE,CTRL);
        assert!(d.finish(&mut v,Some(g)).is_err());
        assert!(!d.modal());assert_eq!(v.image(),actual);
    }
    for name in ["notes.txt","two dots.pbm","hidden.pbm.pbm",".pbm","short.PBM","this_filename_is_too_long.pbm"]{
        let g=v.approve(Right::Create,name).unwrap();
        key(&mut d,&mut v,SAVE,CTRL);
        assert_eq!(d.finish(&mut v,Some(g)),Err(Fault::Service(Issue::Text)));
        assert!(!d.modal());assert_eq!(v.image(),actual);
    }
    key(&mut d,&mut v,SAVE,CTRL);
    assert_eq!(d.finish(&mut v,None),Err(Fault::Service(Issue::Cancelled)));
    assert_eq!(v.image(),actual);
}
#[test]
fn external_pbm_reads_every_bit_preserving_notes_and_refuses_bad_input(){
    let mut bits=[0u64;32];
    for(i,t)in bits.iter_mut().enumerate(){
        *t=(i as u64+1).wrapping_mul(0x9e37_79b9_7f4a_7c15).rotate_left(i as u32);
    }
    let pbm=raster(bits);
    let mut v=Vault::seed(SAME,&[(FILE,&pbm),("z.txt",b"Z")]).unwrap();
    let mut d=begin(&mut v);
    key(&mut d,&mut v,50,ALT);key(&mut d,&mut v,75,0);
    let before=v.image();
    assert_eq!(open(&mut d,&mut v),Ok(Effect::Open(App::Canvas)));
    assert_eq!(d.marks(),bits);assert_eq!(d.editor().unwrap().text(),"K");
    key(&mut d,&mut v,32,0);let active=d.marks();
    assert_ne!(active,bits);assert!(d.tile(App::Canvas).dirty);
    key(&mut d,&mut v,49,ALT);
    let Effect::Access(item)=key(&mut d,&mut v,13,0)else{panic!("no request")};
    let g=v.selected(item.clone()).unwrap();
    assert_eq!(d.open_choice(&mut v,&item,g),Err(Fault::Busy));
    assert_eq!(d.marks(),active);assert_eq!(v.image(),before);
    assert_eq!(d.editor().unwrap().text(),"K");
    for case in 0..6{
        let mut bad=pbm.clone();
        match case{
            0=>bad[1]=b'4',1=>bad[4]=b'3',2=>bad[9]=b'2',3=>bad[73]=b'1',
            4=>bad.push(b'0'),_=>{bad.pop();}
        }
        let mut v=Vault::seed(SAME,&[(FILE,&bad)]).unwrap();
        let mut d=begin(&mut v);let init=v.image();
        assert_eq!(open(&mut d,&mut v),Err(Fault::Service(Issue::Text)));
        assert_eq!(d.focus(),Some(App::Files));
        assert_eq!(d.tile(App::Canvas).state,LaunchState::Closed);
        assert_eq!(v.image(),init);
    }
}
#[test]
fn no_receipt_for_any_interrupted_block_operation(){
    let(mut v,mut d)=ready();key(&mut d,&mut v,32,0);
    let expected=raster(d.marks());
    pick(&mut d,&mut v,FILE);
    frame(&mut d,&mut v);
    key(&mut d,&mut v,13,CTRL);
    let n=v.count(0);assert!((12..=64).contains(&n));
    let(mut old,mut new)=(0,0);
    for i in 0..n{for loss in [Loss::Before,Loss::After,Loss::Prefix(127)]{
        let(mut v,mut d)=ready();key(&mut d,&mut v,32,0);
        let init=v.image();
        pick(&mut d,&mut v,FILE);
        frame(&mut d,&mut v);
        v.arm(0,i,loss);
        assert_eq!(cmd(&mut d,&mut v,13,CTRL),Err(Fault::Service(Issue::Uncertain)));
        assert!(!v.live());assert_eq!(d.drawing_name(),None);assert!(d.tile(App::Canvas).dirty);
        let image=v.image();assert_eq!(image[1..],init[1..]);
        let mut cold=Vault::mount(SAME,&image).unwrap();
        if let Ok(g)=cold.approve(Right::Read,FILE) {
            assert_eq!(cold.read(g).unwrap().1,expected);new+=1;
        }else{
            let g=cold.approve(Right::Create,FILE).unwrap();
            cold.store(g,Destination::Create,"fresh").unwrap();
            assert_eq!(bytes(&mut cold,FILE),b"fresh");old+=1;
        }
    }}
    assert!(old>0 && new>0);assert_eq!(old+new,3*n);
    println!("DRAW_CUT steps={n} absent={old} intact={new} acknowledged=0");
}
#[test]
fn keyboard_view_shows_exact_export_and_requires_current_ticket(){
    let(mut v,mut d)=ready();key(&mut d,&mut v,32,0);
    let size=Size::new(360,320,Scale::Double).unwrap();
    let show=|r:&mut Reader<'_>,v:&mut Vault| r.show(v,10,size,|b|b.len()).unwrap();
    {
        let mut r=d.reader(&v).unwrap();
        let f=show(&mut r,&mut v);
        assert!(f.tree.actions.iter().any(|a|a.shortcut=="Ctrl S"));
        assert_eq!(r.input(&mut v,10,&f.ticket,Request::Key(115,CTRL)),Ok(Effect::Destination(Destination::Create)));
        let pending=show(&mut r,&mut v);
        assert_eq!(pending.tree.name,"Save drawing");
        assert!(!pending.tree.actions.iter().any(|a|a.requires_chord));
    }
    let name="abcdefgh-123456789012345.pbm";
    assert_eq!(name.len(),28);
    let g=v.approve(Right::Create,name).unwrap();d.finish(&mut v,Some(g)).unwrap();
    let init=v.image();
    {
        let mut r=d.reader(&v).unwrap();
        let shown=show(&mut r,&mut v);
        assert_eq!(shown.tree.role,Role::Dialog);assert_eq!(shown.tree.value,name);
        assert_eq!(shown.tree.pages,1);assert!(shown.tree.modal);
        assert!(shown.tree.actions.iter().any(|a|a.requires_chord));
        let _new=show(&mut r,&mut v);
        assert_eq!(r.input(&mut v,10,&shown.ticket,Request::Key(13,CTRL)),Err(Fault::Conflict));
        assert_eq!(v.image(),init);
        let last=show(&mut r,&mut v);
        assert_eq!(r.input(&mut v,10,&last.ticket,Request::Key(13,CTRL)),Ok(Effect::Shell));
    }
    assert_eq!(bytes(&mut v,name),raster(d.marks()));
}
#[test]
fn held_press_and_background_shortcuts_never_submit(){
    let(mut v,mut d)=ready();
    let init=v.image();
    frame(&mut d,&mut v);
    tap(&mut d,&mut v,1,1,true);
    assert_eq!(cmd(&mut d,&mut v,SAVE,CTRL),Err(Fault::Busy));
    tap(&mut d,&mut v,1,1,false);
    pick(&mut d,&mut v,FILE);frame(&mut d,&mut v);
    d.input(&mut v,10,Input::Pointer(269,22,true)).unwrap();
    assert_eq!(cmd(&mut d,&mut v,13,CTRL),Err(Fault::Busy));
    d.input(&mut v,10,Input::Pointer(269,22,false)).unwrap();
    assert_eq!(d.focus(),Some(App::Canvas));
    key(&mut d,&mut v,27,0);
    key(&mut d,&mut v,52,ALT);
    key(&mut d,&mut v,SAVE,CTRL);
    assert!(!d.modal());assert_eq!(v.image(),init);
}
