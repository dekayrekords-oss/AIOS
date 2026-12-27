//! A private, experimental host-side veto. Runtime sees only the proposed
//! detection, RGB565 pixels and the frozen, independently pinned bank.
use crate::vision_policy::{limit, CRAWL};
use crate::vision_wire::{Box2, Prediction, Rgb, UNKNOWN, W};

const M: usize = 6;
const HIST: usize = 8 * M * M;
pub const DIM: usize = HIST + 64 + 16 + 4;
pub type Key = [u8; DIM];
pub const CLASSES: usize = 12;
pub const ROWS: usize = (432 + 184) * 2;
pub const ROW: usize = DIM + 2 * CLASSES;
pub const HEAD: usize = 8;
pub const BANK: usize = HEAD + ROW * ROWS;
pub const UNIT: i64 = 1 << 20;
pub const SCALE: i64 = 1024;
pub const WIDTHS:[u32;3] = [650,1900,5300];
pub const MAGIC: &[u8;6] = b"RISK01";

fn root(v:u32) -> u8 {
    let mut n = 0;
    for k in (0..8).rev(){
        let a=n | (1<<k);
        if a*a<=v { n=a; }
    }
    n as u8
}

pub fn describe(img:&Rgb,b:Box2)->Option<Key>{
    if !b.valid() {return None;}
    let (x,y,w,h)=(b.x as usize,b.y as usize,b.w as usize,b.h as usize);
    let area=(w*h) as u32;
    let mut bins=[0u32;80];
    let mut grid=[[0u32;8];M*M];
    let mut count=0;
    for j in 0..h {
        for i in 0..w{
            let p=u32::from(img[(y+j)*W+x+i]);
            let (r,g,b)=((p>>11)*8,((p>>5)&63)*4,(p&31)*8);
            let hi=r.max(g).max(b);
            if hi<64 {continue;}
            let floor=r.min(g).min(b);
            count+=1;
            // Histogram of chromaticity (luminance invariant) and intensity.
            let sum=r+g+b+1;
            bins[(r*8/sum + 8*(g*8/sum)) as usize]+=1;
            bins[64+(hi/16) as usize]+=1;
            let sample=[r,g,b,255,(r+255-g)/2,(b+255-g)/2,hi-floor,hi];
            let (lx,ty)=(i*M,j*M);
            for gy in ty/h..=(ty+M-1)/h{
                let dy=(ty+M).min((gy+1)*h)-ty.max(gy*h);
                for gx in lx/w..=(lx+M-1)/w{
                    let dx=(lx+M).min((gx+1)*w)-lx.max(gx*w);
                    for (d,k) in grid[gy*M+gx].iter_mut().zip(sample) {
                        *d+=k*(dx*dy) as u32;
                    }
                }
            }
        }
    }
    if count<6 {return None;}
    let mut key=[0;DIM];
    for (d,c) in key.iter_mut().zip(grid.into_iter().flatten()){
        *d=((c+area/2)/area) as u8;
    }
    for (d,c) in key[HIST..].iter_mut().zip(bins){
        *d=root(c*65025/count);
    }
    let width=(255*w/w.max(h)) as u8;
    let height=(255*h/w.max(h)) as u8;
    let filled=(255*count/area) as u8;
    key[DIM-4..].copy_from_slice(&[width,height,filled,filled]);
    Some(key)
}
pub fn distance(a:&Key,b:&Key)->u32 {
    a.iter().zip(b).map(|(&r,&s)| (i32::from(r)-i32::from(s)).pow(2) as u32).sum()
}
pub fn kernel(d:u32, width:u32)->i64{
    let w=i64::from(width)*DIM as i64;
    if w==0 {return 0;}
    let y=w*UNIT/(w+i64::from(d));
    (y*y+UNIT/2)/UNIT
}
pub fn score(key:&Key, class:usize, bank:&[u8;BANK])->Option<i64>{
    if !(1..=CLASSES).contains(&class) || &bank[..6]!=MAGIC || !(1..=8).contains(&bank[7]){
        return None;
    }
    let width=*WIDTHS.get(bank[6] as usize)?;
    let idx = DIM + 2*(class-1);
    let mut s=0i64;
    for row in bank[HEAD..].chunks_exact(ROW){
        let a=i16::from_le_bytes([row[idx],row[idx+1]]);
        if a.unsigned_abs()>16384 {return None;}
        if a!=0 {
            s+=i64::from(a)*kernel(distance(key,row[..DIM].try_into().ok()?),width);
        }
    }
    Some(s)
}
pub fn check(image:&Rgb,p:Prediction,bank:&[u8;BANK])->Prediction{
    if limit(p).0!=CRAWL {return p;}
    if describe(image,p.rect).and_then(|key|score(&key,p.label as usize,bank))
        .is_some_and(|z|z*10>=i64::from(bank[7])*UNIT*SCALE){
        return p;
    }
    Prediction{label:UNKNOWN,score:0,rect:p.rect}
}
