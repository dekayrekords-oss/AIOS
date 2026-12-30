//! Fixed 30-minute witness protocol for an isolated test.
//! It neither issues control commands nor schedules a control task.
//! Supply an independent bounded transport and before/after guest times.
#![cfg_attr(not(test),no_std)]

pub const COUNT:usize=31;
pub const EVERY:u32=60_000;
pub const SLOTS:u32=1_800_000;
pub const WIDTH:usize=32;
pub const LIMIT:u64=250_000;
pub const MAX:u64=i64::MAX as u64;
#[derive(Copy,Clone,Debug,Eq,PartialEq)]
pub enum Reject{Tag,Sequence,Lost,Clock,Missing,Retired}
#[derive(Copy,Clone,Debug,Default,Eq,PartialEq)]
pub struct Witness{pub boundary:u32,pub before:u64,pub after:u64}
pub struct Beacon{
    tag:u64,
    next:u32,
    retired:bool,
    log:[Witness;COUNT],
}
fn packet(tag:u64,index:u32,boundary:u32)->[u8;WIDTH]{
    let mut data=[0;WIDTH];
    data[..4].copy_from_slice(b"MW01");
    data[4..12].copy_from_slice(&tag.to_le_bytes());
    data[12..16].copy_from_slice(&index.to_le_bytes());
    data[16..20].copy_from_slice(&(COUNT as u32).to_le_bytes());
    data[20..28].copy_from_slice(&u64::from(boundary).to_le_bytes());
    let mut crc=u32::MAX;
    for &b in &data[..28]{
        crc^=u32::from(b);
        for _ in 0..8{crc=if crc&1==0{crc>>1}else{crc>>1 ^ 0xedb8_8320};}
    }
    data[28..].copy_from_slice(&(!crc).to_le_bytes());
    data
}
impl Beacon{
    pub fn new(tag:u64)->Result<Self,Reject>{
        if tag==0||tag>MAX{return Err(Reject::Tag);}
        Ok(Self{tag,next:0,retired:false,log:[Witness::default();COUNT]})
    }
    /// The first boundary is zero. Submit the number of actual completed
    /// slots, without claiming skipped slots or manufacturing catch-up calls.
    /// No clock or transport access at the 1,799,970 interior non-edges.
    pub fn observe(&mut self,boundary:u32,mut clock:impl FnMut()->u64,
        send:impl FnOnce(&[u8;WIDTH])->usize)->Result<bool,Reject>{
        if self.retired{return Err(Reject::Retired);}
        self.retired=true;
        if self.next!=boundary||boundary>SLOTS{return Err(Reject::Sequence);}
        let edge=boundary%EVERY==0;
        if edge{
            let index=boundary/EVERY;
            let data=packet(self.tag,index,boundary);
            let before=clock();
            if before>MAX||(index!=0&&before<=self.log[index as usize-1].after){return Err(Reject::Clock);}
            let n=send(&data);
            let after=clock();
            if n!=WIDTH{return Err(Reject::Lost);}
            if after>MAX||after<before||after-before>LIMIT{return Err(Reject::Clock);}
            self.log[index as usize]=Witness{boundary,before,after};
        }
        self.next+=1;
        self.retired=false;
        Ok(edge)
    }
    pub fn seal(self)->Result<[Witness;COUNT],Reject>{
        if self.retired{return Err(Reject::Retired);}
        if self.next!=SLOTS+1{return Err(Reject::Missing);}
        Ok(self.log)
    }
}

#[cfg(test)]
mod checks{
    use super::*;
    #[test]
    fn complete_schedule(){
        let mut x=Beacon::new(73821).unwrap();
        let mut wire=Vec::new();let mut calls=0;
        for i in 0..=SLOTS{
            let result=x.observe(i,||{calls+=1;40_000_000_000+u64::from(i)*1_000_000},|p|{
                wire.extend_from_slice(p);p.len()
            });
            assert_eq!(result,Ok(i%60_000==0));
        }
        let log=x.seal().unwrap();
        assert_eq!((calls,wire.len()),(62,992));
        for (i,w) in log.iter().enumerate(){
            assert_eq!(w.boundary,i as u32*60_000);
            assert_eq!(w.before,40_000_000_000+i as u64*60_000_000_000);
            assert_eq!(w.before,w.after);
            println!("MEASURE_BOUNDARY {} {} {}",w.boundary,w.before,w.after);
        }
        let stream:String=wire.iter().map(|b|format!("{b:02x}")).collect();
        println!("MEASURE_WIRE {stream}");
        println!("MEASURE_COUNT slots=1800000 clocks=62 markers=31 interior=1799970 bytes=992");
    }
    #[test]
    fn missing_or_repeated_boundary(){
        for tag in [0,u64::MAX,MAX+1]{assert!(matches!(Beacon::new(tag),Err(Reject::Tag)));}
        assert_eq!(Beacon::new(MAX).unwrap().seal(),Err(Reject::Missing));
        for gap in [0,2,SLOTS,u32::MAX]{
            let mut x=Beacon::new(19).unwrap();assert_eq!(x.observe(0,||0,|p|p.len()),Ok(true));
            assert_eq!(x.observe(gap,||panic!(),|_|panic!()),Err(Reject::Sequence));
            assert_eq!(x.observe(1,||panic!(),|_|panic!()),Err(Reject::Retired));
            assert_eq!(x.seal(),Err(Reject::Retired));
        }
    }
    #[test]
    fn transport_is_single_attempt(){
        for n in (0..WIDTH).chain([WIDTH+1,usize::MAX]){
            let mut b=Beacon::new(1).unwrap();
            let mut sent=0;
            assert_eq!(b.observe(0,||92,|_|{sent+=1;n}),Err(Reject::Lost));
            assert_eq!(sent,1);
            assert_eq!(b.observe(0,||panic!(),|_|panic!()),Err(Reject::Retired));
        }
    }
    #[test]
    fn reject_bad_clock_brackets(){
        for pair in [[4,3],[0,LIMIT+1],[MAX,MAX+1],[MAX+1,MAX+1]]{
            let mut ticks=pair.into_iter();
            let mut x=Beacon::new(32).unwrap();
            assert_eq!(x.observe(0,||ticks.next().unwrap(),|p|p.len()),Err(Reject::Clock));
            assert_eq!(x.seal(),Err(Reject::Retired));
        }
        let mut x=Beacon::new(10).unwrap();let mut clocks=[0,LIMIT].into_iter();
        assert_eq!(x.observe(0,||clocks.next().unwrap(),|p|p.len()),Ok(true));
        for i in 1..EVERY{assert_eq!(x.observe(i,||panic!(),|_|panic!()),Ok(false));}
        assert_eq!(x.observe(EVERY,||LIMIT,|_|panic!()),Err(Reject::Clock));
        assert!(core::mem::size_of::<Beacon>()<=800);
    }
}
