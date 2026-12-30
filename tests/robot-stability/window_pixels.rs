//! Independent scalar oracle. A single space in each title isolates geometry
//! and client pixels from the font table. The real WM does all composition.
use super::clients::{Principal, Receipt, Server};
use super::contract::{length, open, setup};
use super::framebuffer::{FramebufferDescriptor,PixelFormat as Device};
use super::surface::{FramebufferSurface,SubRect};
use super::wm::{ComposeReport,Rect};
use aios_text_render::PixelFormat;

const W: usize=193;
const H: usize=135;
const PITCH: usize=W+13;
const SENTINEL:u32=0xdeb0_4dad;
const MODES:[PixelFormat;3]=[PixelFormat::GOP_RGB,PixelFormat::GOP_BGR,PixelFormat::Bgra8888];

fn pixel(mode:PixelFormat,r:u8,g:u8,b:u8)->u32 {
    if mode==PixelFormat::GOP_RGB { u32::from_le_bytes([r,g,b,0]) }
    else { u32::from_le_bytes([b,g,r,if mode==PixelFormat::Bgra8888 {255} else {0}]) }
}

struct Layer {
    left:usize, top:usize, width:usize, height:usize,
    words:Vec<u32>,
}

impl Layer {
    fn new(mode:PixelFormat,r:Rect)->Self {
        let width=r.w as usize-2;
        let height=r.h as usize-22;
        Self { left:r.x as usize,top:r.y as usize,width,height,
            words:vec![pixel(mode,16,18,22);width*height] }
    }
    fn resize(&self,mode:PixelFormat,r:Rect)->Self {
        let mut new=Self::new(mode,r);
        for y in 0..new.height.min(self.height) {
            for x in 0..new.width.min(self.width) {
                new.words[y*new.width+x]=self.words[y*self.width+x];
            }
        }
        new
    }
    fn paint(&self,mode:PixelFormat,focused:bool,canvas:&mut [u32]) {
        let border=if focused {pixel(mode,120,180,250)} else {pixel(mode,90,96,110)};
        let bar=if focused {pixel(mode,36,110,190)} else {pixel(mode,58,62,74)};
        for y in 0..self.height+22 {
            for x in 0..self.width+2 {
                canvas[(y+self.top)*W+x+self.left]=
                    if x==0 || y==0 || x==self.width+1 || y==self.height+21 { border }
                    else if y<=20 { bar }
                    else { self.words[(y-21)*self.width+x-1] };
            }
        }
    }
}

fn fill(s:&mut Server,p:Principal,r:Receipt,mode:PixelFormat,salt:u8)->Vec<u32> {
    let mut expected=Vec::new();
    let mut app=s.endpoint(p).unwrap();
    let mut map=app.map(r.pixels,r.pitch as u64,length(r)).unwrap();
    let stride=r.pitch as usize/4;
    map.words().fill(0x9955_7711);
    for y in 0..r.area.h as usize {
        for x in 0..r.area.w as usize {
            let v=pixel(mode,x as u8 ^ salt,y as u8 ^ salt,(x*19+y*31) as u8);
            map.words()[y*stride+x]=v;
            expected.push(v);
        }
    }
    map.release();
    let mut map=app.map(r.pixels,r.pitch as u64,length(r)).unwrap();
    for y in 0..r.area.h as usize {
        let row=&map.words()[y*stride..(y+1)*stride];
        let w=r.area.w as usize;
        assert_eq!(&row[..w],&expected[y*w..(y+1)*w]);
        assert!(row[w..].iter().all(|v| *v==0x9955_7711));
    }
    expected
}

fn all(s:&mut Server,p:Principal,r:Receipt) {
    s.endpoint(p).unwrap().damage(r.window,[0,0,r.area.w.into(),r.area.h.into()]).unwrap();
}

struct Display {
    words:Vec<u32>,
    mode:PixelFormat,
    frames:usize,
}

impl Display {
    fn new(mode:PixelFormat)->Self {
        Self {words:vec![SENTINEL;PITCH*H+19], mode,frames:0}
    }

    fn verify(&mut self,s:&mut Server,layers:&[&Layer])->ComposeReport {
        let mut expected=vec![pixel(self.mode,0,0,0);W*H];
        for (i,layer) in layers.iter().enumerate() {
            layer.paint(self.mode,i+1==layers.len(),&mut expected);
        }
        let mut report=ComposeReport::EMPTY;
        let ptr=self.words.as_mut_ptr() as *mut u8;
        let format=if self.mode==PixelFormat::GOP_RGB { Device::Rgb } else { Device::Bgr };
        let desc=FramebufferDescriptor::new(W,H,PITCH,format,ptr as usize as u64,PITCH*H*4);
        desc.validate().unwrap();
        let count=s.present(|damage,pixels,screen| {
            assert_eq!((screen.width,screen.height,screen.format),(W,H,self.mode));
            assert!(damage.rects().len()<=32);
            if let Some(i)=pixels.iter().zip(&expected).position(|(a,b)| a!=b) {
                panic!("compose frame={} at ({},{}) got={:08x} expected={:08x}",
                    self.frames,i%W,i/W,pixels[i],expected[i]);
            }
            assert_eq!(pixels.len(),expected.len());
            report=*damage;
            // Aligned host allocation, exact byte extent, retained through the transfer.
            let mut fb=unsafe{FramebufferSurface::new(&desc,ptr)};
            let mut written=0;
            for rect in damage.rects() {
                assert!(rect.x+rect.w<=W && rect.y+rect.h<=H && rect.w>0 && rect.h>0);
                let region=SubRect::new(rect.x,rect.y,rect.w,rect.h);
                written+=fb.blit_subrect(pixels,W,region,rect.x,rect.y);
            }
            written
        });
        assert!(count>0);
        assert_eq!(count,report.pixels);
        for row in 0..H {
            let line=&self.words[row*PITCH..(row+1)*PITCH];
            assert_eq!(&line[..W],&expected[row*W..(row+1)*W],"device row {row}");
            assert!(line[W..].iter().all(|&p|p==SENTINEL));
        }
        assert!(self.words[H*PITCH..].iter().all(|&v|v==SENTINEL));
        self.frames+=1;
        assert_eq!(s.present(|_,_,_|panic!("unexpected damage")),0);
        report
    }
}

#[test]
fn apply_only_released_damage_with_overlap_and_restore() {
    let mut frames=0;
    for mode in MODES {
        let (mut s,p)=setup(mode);
        let q=s.grant(2,true,super::clients::MAX_BYTES).unwrap();
        let mut d=Display::new(mode);
        let rect=Rect::new(0,0,118,103);
        let top=Rect::new(60,26,133,109);
        let a=open(&mut s,p,rect);
        let mut low=Layer::new(mode,rect);
        assert!(d.verify(&mut s,&[&low]).full);
        low.words=fill(&mut s,p,a,mode,17);
        all(&mut s,p,a);
        let first=d.verify(&mut s,&[&low]);
        assert_eq!(first.pixels,low.width*low.height);
        let b=open(&mut s,q,top);
        let mut high=Layer::new(mode,top);
        high.words=fill(&mut s,q,b,mode,98);
        all(&mut s,q,b);
        d.verify(&mut s,&[&low,&high]);
        let stage=fill(&mut s,p,a,mode,200);
        assert_eq!(s.present(|_,_,_|panic!("release leaked staging")),0);
        let clip=s.endpoint(p).unwrap().damage(a.window,[(-7i32) as u32 as u64,7,113,91]).unwrap();
        assert_eq!(clip,Rect::new(0,7,106,74));
        for y in 7..81 {
            for x in 0..106 { low.words[y*low.width+x]=stage[y*low.width+x]; }
        }
        assert_eq!(d.verify(&mut s,&[&low,&high]).pixels,106*74);
        s.endpoint(p).unwrap().activate(a.window).unwrap();
        d.verify(&mut s,&[&high,&low]);
        let grow=Rect::new(26,5,162,119);
        let a2=s.endpoint(p).unwrap().resize(a.window,grow).unwrap();
        low=low.resize(mode,grow);
        d.verify(&mut s,&[&high,&low]);
        s.endpoint(p).unwrap().hide(a2.window).unwrap();
        d.verify(&mut s,&[&high]);
        low.words=fill(&mut s,p,a2,mode,109);
        all(&mut s,p,a2);
        assert_eq!(s.present(|_,_,_|panic!("hidden publication visible")),0);
        s.endpoint(p).unwrap().restore(a2.window).unwrap();
        d.verify(&mut s,&[&high,&low]);
        let shrink=Rect::new(190,112,3,23);
        let a3=s.endpoint(p).unwrap().resize(a2.window,shrink).unwrap();
        low=low.resize(mode,shrink);
        d.verify(&mut s,&[&high,&low]);
        s.endpoint(p).unwrap().destroy(a3.window).unwrap();
        d.verify(&mut s,&[&high]);
        assert_eq!(s.disconnect(q),Ok(1));
        d.verify(&mut s,&[]);
        frames+=d.frames;
    }
    assert_eq!(frames,33);
    println!("CANVAS_REFERENCE formats=3 frames={frames} stride=206 tail=19");
}

#[test]
fn thirty_third_rectangle_repaints_without_copying_scratch() {
    for mode in MODES {
        let (mut s,p)=setup(mode);
        let mut d=Display::new(mode);
        let frame=Rect::new(3,1,190,122);
        let a=open(&mut s,p,frame);
        let mut layer=Layer::new(mode,frame);
        d.verify(&mut s,&[&layer]);
        for n in [32,33,49] {
            let stage=fill(&mut s,p,a,mode,n);
            for k in 0..usize::from(n) {
                let x=(k%13)*13;
                let y=(k/13)*17;
                s.endpoint(p).unwrap().damage(a.window,[x as u64,y as u64,1,1]).unwrap();
                layer.words[y*layer.width+x]=stage[y*layer.width+x];
            }
            let report=d.verify(&mut s,&[&layer]);
            assert_eq!(report.full,n>32);
            assert_eq!(report.pixels,if n>32 { W*H } else {32});
        }
    }
}

#[test]
fn short_transfer_retries_every_pixel_even_with_hidden_writes() {
    for mode in MODES {
        let (mut s,p)=setup(mode);
        let mut d=Display::new(mode);
        let frame=Rect::new(12,4,150,88);
        let a=open(&mut s,p,frame);
        let mut layer=Layer::new(mode,frame);
        d.verify(&mut s,&[&layer]);
        layer.words=fill(&mut s,p,a,mode,219);
        all(&mut s,p,a);
        assert_eq!(s.present(|r,_,_|r.pixels-1),0);
        let _unpublished=fill(&mut s,p,a,mode,5);
        assert!(d.verify(&mut s,&[&layer]).full);
    }
}
