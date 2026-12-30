//! Compile once as a no_std library, then as the integration test crate.
#![cfg_attr(not(test), no_std)]
extern crate alloc;
#[path = "../../kernel/src/desktop/wm.rs"]
pub mod wm;
#[path = "../../kernel/src/desktop/client_windows.rs"]
pub mod clients;
#[path = "../../kernel/src/graphics/framebuffer.rs"]
pub mod framebuffer;
#[path = "../../kernel/src/graphics/surface.rs"]
pub mod surface;
#[cfg(test)]
mod window_pixels;

#[cfg(test)]
mod contract {
    use super::clients::*;
    use super::wm::{self, Rect, ScreenInfo};
    use aios_text_render::PixelFormat;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::*};

    const BASE: u64 = 0x10000;
    pub(super) fn setup(format: PixelFormat) -> (Server, Principal) {
        let mut s = Server::new(ScreenInfo::new(193,135,format), &wm::HEAP_PIXELS).unwrap();
        let who = s.grant(1,true,MAX_BYTES).unwrap();
        (s,who)
    }

    fn pair() -> (Server, Principal) { setup(PixelFormat::GOP_BGR) }

    fn memory(rect: Rect, title: &str) -> [u8; 192] {
        let mut b = [0;192];
        b[..2].copy_from_slice(&1u16.to_le_bytes());
        b[2..4].copy_from_slice(&48u16.to_le_bytes());
        b[8..12].copy_from_slice(&rect.x.to_le_bytes());
        b[12..16].copy_from_slice(&rect.y.to_le_bytes());
        b[16..20].copy_from_slice(&rect.w.to_le_bytes());
        b[20..24].copy_from_slice(&rect.h.to_le_bytes());
        b[24..32].copy_from_slice(&(BASE+48).to_le_bytes());
        b[32..36].copy_from_slice(&(title.len() as u32).to_le_bytes());
        b[40..48].copy_from_slice(&(BASE+112).to_le_bytes());
        b[48..48+title.len()].copy_from_slice(title.as_bytes());
        b[112..].fill(0xa5);
        b
    }

    fn long(b:&[u8], at:usize) -> u64 { u64::from_le_bytes(b[at..at+8].try_into().unwrap()) }
    fn short(b:&[u8], at:usize) -> u16 { u16::from_le_bytes(b[at..at+2].try_into().unwrap()) }
    fn int(b:&[u8], at:usize) -> u32 { u32::from_le_bytes(b[at..at+4].try_into().unwrap()) }

    pub(super) fn open(s: &mut Server, who: Principal, frame: Rect) -> Receipt {
        let mut b = memory(frame, " ");
        let prev = b;
        let r = s.endpoint(who).unwrap().create(&mut b,BASE,BASE,48).unwrap();
        assert_eq!(b[..112], prev[..112]);
        assert_eq!(b[156..160],[0;4]);
        assert_eq!(b[160..],prev[160..]);
        assert_eq!(long(&b,112),r.window);
        assert_eq!((int(&b,120),int(&b,124)),(frame.x as u32+1,frame.y as u32+21));
        assert_eq!((int(&b,128),int(&b,132)),(frame.w-2,frame.h-22));
        assert_eq!((long(&b,136),long(&b,144),int(&b,152)),(r.pixels,r.input,r.pitch));
        assert_eq!(r.pitch, ((frame.w-2+15)&!15)*4);
        assert_eq!(r.area,Rect::new(frame.x+1,frame.y+21,frame.w-2,frame.h-22));
        for id in [r.window,r.pixels,r.input] {
            assert_ne!(id>>32,0);
            assert_eq!(id & 0xffff_0000,0);
        }
        r
    }

    pub(super) fn length(r: Receipt) -> u64 { r.pitch as u64 * r.area.h as u64 }
    fn small(s: &mut Server, who: Principal) -> Receipt { open(s,who,Rect::new(9,8,37,38)) }
    fn page(s: &mut Server, who: Principal, r: Receipt) -> [u8;PAGE] {
        s.endpoint(who).unwrap().snapshot(r.input).unwrap()
    }

    #[test]
    fn ranges_permissions_and_wide_registers() {
        let (mut s,p) = pair();
        assert_eq!(s.grant(2,false,MAX_BYTES),Err(Error::Denied));
        assert_eq!(s.grant(1,true,MAX_BYTES),Err(Error::Denied));
        assert_eq!(s.grant(3,true,usize::MAX),Err(Error::Invalid));
        let rect = Rect::new(0,0,40,40);
        let good = memory(rect,"ü");
        let mut cases = vec![];
        for i in [0,1,2,3,4,5,6,7,36,37,38,39] {
            let mut b=good; b[i]^=1; cases.push(b);
        }
        for i in [24,40] {
            for ptr in [0,BASE-1,BASE,BASE+1,BASE+40,BASE+191,BASE+192,u64::MAX] {
                let mut b=good; b[i..i+8].copy_from_slice(&ptr.to_le_bytes()); cases.push(b);
            }
        }
        for ptr in [BASE+48,BASE+49,BASE+111,BASE+145] {
            let mut b=good; b[40..48].copy_from_slice(&ptr.to_le_bytes()); cases.push(b);
        }
        for size in [0u32,1,65,u32::MAX] {
            let mut b=good; b[32..36].copy_from_slice(&size.to_le_bytes()); cases.push(b);
        }
        for r in [
            Rect::new(i32::MIN,0,40,40), Rect::new(1,i32::MAX,40,40),
            Rect::new(1,-1,40,40),Rect::new(0,0,0,40),Rect::new(1,1,2,40),
            Rect::new(0,0,40,22), Rect::new(0,0,u32::MAX,40),Rect::new(0,0,40,u32::MAX),
            Rect::new(154,0,40,40),Rect::new(0,96,40,40),
        ] { cases.push(memory(r,"x")); }
        cases.push(memory(rect,"a\0b"));
        for mut b in cases {
            let prior=b;
            assert!(s.endpoint(p).unwrap().create(&mut b,BASE,BASE,48).is_err());
            assert_eq!(b,prior); assert_eq!(s.used(p).unwrap(),0);
        }
        for (base,ptr,len) in [(BASE,BASE,47),(BASE,BASE,49),(BASE,BASE,48+(1u64<<32)),
            (0,0,48),(BASE,BASE+1,48),(BASE,u64::MAX-7,48),(u64::MAX-7,u64::MAX-7,48),
            (0x8000_0000_0000,0x8000_0000_0000,48)] {
            let mut b=good;
            assert!(s.endpoint(p).unwrap().create(&mut b,base,ptr,len).is_err());
            assert_eq!(b,good);
        }
        let mut longest=memory(rect,&"ü".repeat(32));
        s.endpoint(p).unwrap().create(&mut longest,BASE,BASE,48).unwrap();
        open(&mut s,p,Rect::new(190,112,3,23));
    }

    #[test]
    fn domain_process_and_surface_revocation() {
        let (mut s,p) = pair();
        let q=s.grant(2,true,MAX_BYTES).unwrap();
        let (mut foreign,other) = pair();
        assert!(foreign.endpoint(p).is_err());
        let f = small(&mut foreign,other);
        let a=small(&mut s,p);
        let b=small(&mut s,q);
        assert_ne!(f.window,a.window);
        for forged in [a.input,a.pixels,a.window|(1<<21),a.window&0xffff,0,u64::MAX,f.window] {
            assert!(s.endpoint(p).unwrap().destroy(forged).is_err());
        }
        for (i,j) in [(a,q),(b,p)] {
            let mut c=s.endpoint(j).unwrap();
            assert!(c.damage(i.window,[0,0,1,1]).is_err());
            assert!(c.map(i.pixels,i.pitch.into(),length(i)).is_err());
            assert!(c.snapshot(i.input).is_err());
            assert!(c.hide(i.window).is_err());
            assert!(c.destroy(i.window).is_err());
        }
        assert_eq!(s.disconnect(p),Ok(1));
        assert!(s.endpoint(p).is_err());
        assert_eq!(s.disconnect(p),Err(Error::Stale));
        let p2=s.grant(1,true,MAX_BYTES).unwrap();
        assert_ne!(p,p2);
        let c=small(&mut s,p2);
        assert_ne!(a.window,c.window);
        assert_eq!(a.window&0xffff,c.window&0xffff);
        let mut app=s.endpoint(p2).unwrap();
        assert!(app.snapshot(a.input).is_err());
        assert!(app.map(a.pixels,a.pitch.into(),length(a)).is_err());
        assert!(app.destroy(a.window).is_err());
        assert_eq!(app.destroy(c.window),Ok(()));
        assert!(app.destroy(c.window).is_err());
        assert_eq!(s.used(p2),Ok(0));
        assert_eq!(short(&page(&mut s,q,b),4),1);
    }

    #[test]
    fn pitch_exact_byte_length_and_damage_intersection() {
        let (mut s,p)=pair();
        let r=small(&mut s,p);
        let mut app=s.endpoint(p).unwrap();
        for pitch in [0,1,4*r.area.w as u64,r.pitch as u64+4,(1u64<<32)+r.pitch as u64] {
            assert!(app.map(r.pixels,pitch,length(r)).is_err());
        }
        for size in [0,length(r)-1,length(r)+1,u64::MAX] {
            assert!(app.map(r.pixels,r.pitch.into(),size).is_err());
        }
        app.map(r.pixels,r.pitch.into(),length(r)).unwrap().release();
        let mut cases=0;
        for x in [i32::MIN,-40,-1,0,1,34,35,i32::MAX] {
            for y in [i32::MIN,-8,0,15,16,i32::MAX] {
                for w in [0u32,1,4,35,u32::MAX] {
                    for h in [0u32,1,16,u32::MAX] {
                        let expected_x: Vec<_> = (0..35).filter(|&i| (i as i128)>=x as i128 && (i as i128)<x as i128+w as i128).collect();
                        let expected_y: Vec<_> = (0..16).filter(|&i| (i as i128)>=y as i128 && (i as i128)<y as i128+h as i128).collect();
                        let result=app.damage(r.window,[x as u32 as u64,y as u32 as u64,w.into(),h.into()]);
                        if expected_x.is_empty() || expected_y.is_empty() { assert_eq!(result,Err(Error::Invalid)); }
                        else { assert_eq!(result.unwrap(),Rect::new(expected_x[0],expected_y[0],expected_x.len() as u32,expected_y.len() as u32)); }
                        cases+=1;
                    }
                }
            }
        }
        assert_eq!(cases,960);
        for i in 0..4 {
            let mut bad=[0,0,1,1]; bad[i]+=1<<32;
            assert_eq!(app.damage(r.window,bad),Err(Error::Invalid));
        }
        println!("CLIENT_CLIP independent=960 high_bits=4");
    }

    fn arm(s:&mut Server,p:Principal,r:Receipt) -> Ticket {
        let epoch = long(&page(s,p,r),8);
        let Wait::Armed(t) = s.endpoint(p).unwrap().arm(r.input,epoch).unwrap() else { panic!() };
        t
    }

    #[test]
    fn versioned_input_overflow_ack_and_focus() {
        let (mut s,p)=pair();
        let r=small(&mut s,p);
        let snapshot=page(&mut s,p,r);
        assert_eq!((short(&snapshot,0),short(&snapshot,2),short(&snapshot,4)),(1,32,1));
        assert!(snapshot[32..].iter().all(|b| *b==0));
        assert_eq!(s.pointer(r.window,35,0,0),Err(Error::Invalid));
        assert_eq!(s.pointer(r.window,0,16,0),Err(Error::Invalid));
        assert_eq!(s.pointer(r.window,1,1,8),Err(Error::Invalid));
        assert_eq!(s.key(0,false,0),Err(Error::Invalid));
        assert_eq!(snapshot,page(&mut s,p,r));
        for i in 0..40 { s.key(0x100+i, i%2==0, i as u8).unwrap(); }
        let full=page(&mut s,p,r);
        assert_eq!((short(&full,6),long(&full,16),long(&full,24)),(32,9,8));
        for i in 0..32 {
            let start=32+8*i;
            assert_eq!(full[start..start+8],[1,(i%2==0) as u8,8+i as u8,0,8+i as u8,1,0,0]);
        }
        assert!(full[288..].iter().all(|b| *b==0));
        let mut c=s.endpoint(p).unwrap();
        assert_eq!(c.acknowledge(r.input,1,1),Err(Error::Stale));
        assert_eq!(c.acknowledge(r.input,9,33),Err(Error::Invalid));
        assert_eq!(c.acknowledge(r.input,9,0),Err(Error::Invalid));
        assert_eq!(c.snapshot(r.input).unwrap(),full);
        c.acknowledge(r.input,9,17).unwrap();
        assert!(c.acknowledge(r.input,9,17).is_err());
        s.pointer(r.window,34,15,3).unwrap();
        let part=page(&mut s,p,r);
        assert_eq!(long(&part,16),26);
        assert_eq!(&part[32..152],&full[168..288]);
        assert_eq!(part[152..160],[2,3,0,0,34,0,15,0]);
        assert!(part[160..].iter().all(|b| *b==0));
        let other = small(&mut s,p);
        let before=page(&mut s,p,r);
        assert_eq!(short(&before,4),0);
        assert_eq!(s.pointer(r.window,0,0,1),Err(Error::Stale));
        s.key(2,true,0).unwrap();
        assert_eq!(page(&mut s,p,r),before);
        assert_eq!(short(&page(&mut s,p,other),6),1);
        s.endpoint(p).unwrap().hide(other.window).unwrap();
        assert_eq!(short(&page(&mut s,p,other),4),4);
        assert_eq!(short(&page(&mut s,p,r),4),1);
    }

    #[test]
    fn producer_before_or_after_arm_never_loses_wake() {
        let mut traces=0;
        for before in [false,true] {
            for event in 0..5 {
                let (mut s,p)=pair();
                let r=small(&mut s,p);
                let epoch=long(&page(&mut s,p,r),8);
                let produce = |s:&mut Server| match event {
                    0 => s.key(1,true,0).unwrap(),
                    1 => s.pointer(r.window,2,1,0).unwrap(),
                    2 => s.request_close(r.window).unwrap(),
                    3 => { small(s,p); },
                    _ => s.endpoint(p).unwrap().hide(r.window).unwrap(),
                };
                if before { produce(&mut s); }
                let wait = s.endpoint(p).unwrap().arm(r.input,epoch).unwrap();
                if before {
                    assert_eq!(wait,Wait::Changed);
                } else {
                    let Wait::Armed(ticket)=wait else { panic!() };
                    let mut app=s.endpoint(p).unwrap();
                    assert_eq!(app.poll(ticket),Ok(false));
                    assert!(app.arm(r.input,epoch).is_err());
                    produce(&mut s);
                    let mut app=s.endpoint(p).unwrap();
                    assert_eq!(app.poll(ticket),Ok(true));
                    assert_eq!(app.poll(ticket),Err(Error::Stale));
                }
                let now=long(&page(&mut s,p,r),8);
                assert!(now > epoch);
                if event<3 { assert_eq!(s.endpoint(p).unwrap().arm(r.input,now), Ok(Wait::Changed)); }
                traces+=1;
            }
        }
        println!("INPUT_ORDER cases={traces} lost=0 duplicate=0");
    }

    #[test]
    fn canceled_closed_and_killed_waiters_never_revive() {
        let (mut s,p)=pair();
        for i in 0..400 {
            let r=small(&mut s,p);
            let old=arm(&mut s,p,r);
            s.endpoint(p).unwrap().cancel(old).unwrap();
            let t=arm(&mut s,p,r);
            assert_ne!(old,t);
            assert!(s.endpoint(p).unwrap().poll(old).is_err());
            if i%2==0 { s.key(33,true,0).unwrap(); }
            s.endpoint(p).unwrap().destroy(r.window).unwrap();
            assert!(s.endpoint(p).unwrap().poll(t).is_err());
            assert_eq!(s.used(p),Ok(0));
        }
        let r=small(&mut s,p);
        let t=arm(&mut s,p,r);
        assert_eq!(s.disconnect(p),Ok(1));
        let p2=s.grant(1,true,MAX_BYTES).unwrap();
        let new=small(&mut s,p2);
        let current=arm(&mut s,p2,new);
        assert!(s.endpoint(p2).unwrap().poll(t).is_err());
        assert_eq!(s.endpoint(p2).unwrap().poll(current),Ok(false));
        s.request_close(new.window).unwrap();
        assert_eq!(s.endpoint(p2).unwrap().poll(current),Ok(true));
    }

    #[test]
    fn sixteenth_window_and_resize_reservation_fail_closed() {
        let (mut s,p)=pair();
        let mut rows=vec![];
        for _ in 0..16 { rows.push(small(&mut s,p)); }
        let used = s.used(p).unwrap();
        let last = rows[15];
        let prior=page(&mut s,p,last);
        let mut b=memory(Rect::new(0,0,30,30),"x");
        let prev=b;
        let mut c=s.endpoint(p).unwrap();
        assert_eq!(c.create(&mut b,BASE,BASE,48),Err(Error::Exhausted));
        assert_eq!(b,prev);
        assert_eq!(c.resize(last.window,Rect::new(0,0,35,35)),Err(Error::Exhausted));
        assert_eq!(page(&mut s,p,last),prior);
        assert_eq!(s.used(p),Ok(used));
        s.endpoint(p).unwrap().hide(rows[0].window).unwrap();
        let replacement = s.endpoint(p).unwrap().resize(last.window,Rect::new(1,1,43,60)).unwrap();
        assert_eq!((replacement.window,replacement.input),(last.window,last.input));
        assert_ne!(replacement.pixels,last.pixels);
        assert!(s.endpoint(p).unwrap().map(last.pixels,last.pitch.into(),length(last)).is_err());
        assert_eq!(s.disconnect(p),Ok(16));
        assert!(s.key(1,true,0).is_err());
    }

    struct Track { fail: AtomicBool, live: AtomicUsize }
    impl wm::PixelAllocator for Track {
        fn alloc(&self, words:usize) -> Option<wm::PixelBuf> {
            if self.fail.load(SeqCst) { return None; }
            let out=wm::PixelAllocator::alloc(&wm::HEAP_PIXELS, words)?;
            self.live.fetch_add(1,SeqCst);
            Some(out)
        }
        unsafe fn free(&self, buf:wm::PixelBuf) {
            assert!(self.live.fetch_sub(1,SeqCst)>0);
            unsafe { wm::PixelAllocator::free(&wm::HEAP_PIXELS, buf) };
        }
    }

    #[test]
    fn quota_allocator_and_death_cleanup() {
        static TRACK: Track=Track {fail:AtomicBool::new(false),live:AtomicUsize::new(0)};
        let mut s=Server::new(ScreenInfo::new(1280,800,PixelFormat::GOP_BGR),&TRACK).unwrap();
        let p=s.grant(1,true,MAX_BYTES).unwrap();
        let q=s.grant(2,true,PAGE).unwrap();
        let mut b=memory(Rect::new(0,0,3,23),"x");
        assert_eq!(s.endpoint(q).unwrap().create(&mut b,BASE,BASE,48),Err(Error::Exhausted));
        let mut b=memory(Rect::new(0,0,1280,800),"x");
        assert_eq!(s.endpoint(p).unwrap().create(&mut b,BASE,BASE,48),Err(Error::Exhausted));
        let one=open(&mut s,p,Rect::new(0,0,1026,790));
        let two=open(&mut s,p,Rect::new(0,0,1026,790));
        let mut b=memory(Rect::new(0,0,1026,790),"x");
        let third=s.grant(3,true,MAX_BYTES).unwrap();
        assert_eq!(s.endpoint(third).unwrap().create(&mut b,BASE,BASE,48),Err(Error::Exhausted));
        s.endpoint(p).unwrap().hide(two.window).unwrap();
        assert_eq!(TRACK.live.load(SeqCst),2);
        let used=s.used(p).unwrap();
        TRACK.fail.store(true,SeqCst);
        let before=page(&mut s,p,one);
        let mut tiny=memory(Rect::new(0,0,3,23),"c");
        let prev=tiny;
        assert!(s.endpoint(third).unwrap().create(&mut tiny,BASE,BASE,48).is_err());
        assert_eq!(tiny,prev);
        assert!(s.endpoint(p).unwrap().restore(two.window).is_err());
        assert!(s.endpoint(p).unwrap().resize(one.window,Rect::new(0,0,5,24)).is_err());
        assert_eq!(s.used(p),Ok(used));
        assert_eq!(page(&mut s,p,one),before);
        assert_eq!(TRACK.live.load(SeqCst),2);
        assert_eq!(s.disconnect(p),Ok(2));
        assert_eq!(TRACK.live.load(SeqCst),1);
        TRACK.fail.store(false,SeqCst);
        small(&mut s,third);
        drop(s);
        assert_eq!(TRACK.live.load(SeqCst),0);
    }
}
