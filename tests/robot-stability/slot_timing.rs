//! Fixed-storage audit of a single 1 kHz guest trace. Run after capture.
//! This does not schedule work, estimate physical frequency or issue commands.
#![cfg_attr(not(test),no_std)]

pub const NS:u64=1_000_000;
pub const LONG:u64=1_100_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Event {
    /// One-based delivery ordinal. A skipped period does not consume an ordinal.
    pub ordinal:u64,
    pub wake:u64,
    pub sample:u64,
    pub sent:u64,
    pub done:u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error { Window, Sequence, Order, Slot, Truncated, Retired }

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Totals {
    pub delivered:u64,
    pub missed:u64,
    pub late:u64,
    /// All observed intervals, including those across a skipped period.
    pub max_gap:u64,
    /// Adjacent slots only. Slot indices are zero based.
    pub max_adjacent:u64,
    pub max_at:Option<u64>,
    pub slow:u64,
    pub slow_streak:u64,
    /// Long adjacent gaps, classified by largest phase of the second event.
    /// Wake, input, sample-to-sent, finish. Earlier phase wins ties.
    pub buckets:[u64;4],
    /// Maximum uniform integer delay on completions alone that still finishes
    /// strictly before every deadline. Undefined for late or missing samples.
    pub spare:Option<u64>,
}

pub struct Audit {
    start:u64, end:u64, slots:u64,
    next:u64, last:Option<u64>, streak:u64,
    spare:u64, retired:bool, totals:Totals,
}
impl Audit {
    pub fn new(start:u64,slots:u64)->Result<Self,Error>{
        let end=slots.checked_mul(NS).and_then(|s|start.checked_add(s))
            .filter(|&s|s>start).ok_or(Error::Window)?;
        Ok(Self{start,end,slots,next:0,last:None,streak:0,spare:NS-1,
                retired:false,totals:Totals::default()})
    }
    pub fn observe(&mut self,e:Event)->Result<(),Error>{
        if self.retired{return Err(Error::Retired)}
        self.retired=true;
        let t=&mut self.totals;
        // slots <= u64::MAX / NS and each accepted sample advances next.
        if e.ordinal!=t.delivered+1{return Err(Error::Sequence)}
        let due=self.start+self.next*NS;
        if e.wake<due || e.wake<self.last.unwrap_or(self.start)
            || e.sample<e.wake || e.sent<e.sample || e.done<e.sent{
            return Err(Error::Order)
        }
        if e.sample>=self.end{return Err(Error::Slot)}
        let slot=(e.sample-self.start)/NS;
        let deadline=self.start+(slot+1)*NS;
        let skipped=slot-self.next;
        t.missed+=skipped;
        t.delivered+=1;
        if e.done>=deadline{t.late+=1}
        else{self.spare=self.spare.min(deadline-e.done-1)}
        let mut long=false;
        if let Some(previous)=self.last {
            let gap=e.done-previous;
            t.max_gap=t.max_gap.max(gap);
            if skipped==0 {
                if t.max_at.is_none() || gap>t.max_adjacent{
                    t.max_at=Some(slot);
                    t.max_adjacent=gap;
                }
                if gap>LONG{
                    long=true;
                    let phases=[e.wake-due,e.sample-e.wake,e.sent-e.sample,e.done-e.sent];
                    let mut major=0;
                    for i in 1..4{if phases[i]>phases[major]{major=i}}
                    t.buckets[major]+=1;
                    t.slow+=1;
                }
            }
        }
        self.streak=if long{self.streak+1}else{0};
        t.slow_streak=t.slow_streak.max(self.streak);
        self.next=slot+1;
        self.last=Some(e.done);
        self.retired=false;
        Ok(())
    }
    /// Call only after the validated end-of-stream marker. An early end
    /// cannot certify a tail. A completed empty interval is all misses.
    pub fn finish(mut self,through:u64)->Result<Totals,Error>{
        if self.retired{return Err(Error::Retired)}
        if through<self.end || self.last.is_some_and(|last|through<last){
            return Err(Error::Truncated)
        }
        self.totals.missed+=self.slots-self.next;
        if self.totals.missed==0 && self.totals.late==0{
            self.totals.spare=Some(self.spare);
        }
        Ok(self.totals)
    }
}

#[cfg(test)]
mod checks {
    use super::*;
    fn visit(n:u64, at:u64, done:u64)->Event{
        Event{ordinal:n,wake:at,sample:at,sent:at,done}
    }
    #[test]
    fn sparse_and_empty(){
        let empty=Audit::new(42,10).unwrap().finish(42+10*NS).unwrap();
        assert_eq!(empty,Totals{missed:10,..Totals::default()});
        let mut a=Audit::new(5,11).unwrap();
        for (i,slot) in [3,4,6,7].into_iter().enumerate(){
            let at=5+slot*NS;
            a.observe(visit(i as u64+1,at,at+20)).unwrap();
        }
        let t=a.finish(5+11*NS).unwrap();
        assert_eq!(t,Totals{delivered:4,missed:7,max_gap:2*NS,max_adjacent:NS,max_at:Some(4),..Totals::default()});
        // A receive operation crossed a boundary. The sample defines the slot.
        let mut a=Audit::new(3,3).unwrap();
        a.observe(Event{ordinal:1,wake:5,sample:NS+3,sent:NS+4,done:NS+6}).unwrap();
        a.observe(visit(2,2*NS+3,2*NS+4)).unwrap();
        let t=a.finish(3*NS+3).unwrap();
        assert_eq!((t.delivered,t.missed,t.late,t.max_at,t.spare),(2,1,0,Some(2),None));
    }
    #[test]
    fn equality_and_next_nanosecond(){
        let mut yes=0;
        for delay in [0,500_000,559_934,559_935,559_936,600_000]{
            let mut a=Audit::new(9,1).unwrap();
            let offset=440_065+delay;
            a.observe(visit(1,9,9+offset)).unwrap();
            let t=a.finish(9+NS.max(offset)).unwrap();
            if delay<=559_934{
                assert_eq!((t.spare,t.late),(Some(559_934-delay),0));
                yes+=1;
            }else{assert_eq!((t.spare,t.late),(None,1))}
        }
        assert_eq!(yes,3);
        let mut a=Audit::new(0,2).unwrap();
        a.observe(visit(1,0,NS)).unwrap();
        a.observe(visit(2,NS,NS)).unwrap();
        let t=a.finish(2*NS).unwrap();
        assert_eq!((t.max_at,t.max_gap,t.late,t.missed),(Some(1),0,1,0));
    }
    #[test]
    fn poison_on_duplicate_or_bad_time(){
        let base=Event{ordinal:2,wake:NS+10,sample:NS+20,sent:NS+30,done:NS+40};
        for v in [Event{ordinal:1,..base},Event{ordinal:3,..base},
                  visit(2,50,51),visit(2,2*NS,2*NS),
                  Event{wake:NS+21,..base},Event{sample:NS+31,..base},Event{sent:NS+41,..base}]{
            let mut a=Audit::new(0,2).unwrap();
            a.observe(visit(1,0,10)).unwrap();
            assert!(a.observe(v).is_err());
            assert_eq!(a.observe(base),Err(Error::Retired));
            assert_eq!(a.finish(2*NS),Err(Error::Retired));
        }
        let mut a=Audit::new(0,2).unwrap();
        a.observe(visit(1,0,NS+11)).unwrap();
        assert_eq!(a.observe(base),Err(Error::Order));
    }
    #[test]
    fn bounds_and_seal(){
        assert!(Audit::new(0,0).is_err());
        assert!(Audit::new(0,u64::MAX/NS+1).is_err());
        assert!(Audit::new(u64::MAX-NS+1,1).is_err());
        assert_eq!(Audit::new(0,1).unwrap().finish(NS-1),Err(Error::Truncated));
        let mut a=Audit::new(u64::MAX-NS,1).unwrap();
        a.observe(visit(1,u64::MAX-1,u64::MAX-1)).unwrap();
        assert_eq!(a.finish(u64::MAX).unwrap().spare,Some(0));
        let mut a=Audit::new(0,1).unwrap();
        a.observe(visit(1,0,u64::MAX)).unwrap();
        assert_eq!(a.finish(u64::MAX-1),Err(Error::Truncated));
        assert!(core::mem::size_of::<Audit>()<=256);
    }
    #[test]
    fn boundaries_streak_and_attribution(){
        for prev in [0,1,2]{
            let mut a=Audit::new(0,2).unwrap();
            a.observe(visit(1,0,prev)).unwrap();
            a.observe(visit(2,NS,NS+100_001)).unwrap();
            let t=a.finish(2*NS).unwrap();
            assert_eq!(t.slow,u64::from(prev==0));
            assert_eq!(t.buckets,[0,0,0,t.slow]);
        }
        let mut a=Audit::new(0,7).unwrap();
        for (i,s) in [0,1,2,4,5,6].into_iter().enumerate(){
            let n=s*NS;let d=n+(s%4)*110_000;
            a.observe(visit(i as u64+1,d,d)).unwrap();
        }
        let t=a.finish(7*NS).unwrap();
        assert_eq!((t.max_gap,t.slow,t.slow_streak,t.missed),(1_780_000,4,2,1));
        let mut a=Audit::new(0,2).unwrap();
        a.observe(visit(1,0,0)).unwrap();
        a.observe(Event{ordinal:2,wake:NS+30_000,sample:NS+60_000,sent:NS+90_000,done:NS+120_000}).unwrap();
        assert_eq!(a.finish(2*NS).unwrap().buckets,[1,0,0,0]);
    }
    #[test]
    fn short_schedule_oracle(){
        // A dense independent occupancy array distinguishes elapsed visits
        // from slots covered. Comparison includes one ns either side of cutoffs.
        for code in 0..8usize.pow(5){
            let mut a=Audit::new(500,5).unwrap();
            let mut calendar=[None;5];
            let mut order=0;
            for (i,spot) in calendar.iter_mut().enumerate(){
                let j=code/8usize.pow(i as u32)%8;
                if j==0{continue}
                let delta=[0,0,99_999,100_000,100_001,500_000,999_999,NS][j];
                order+=1;
                let n=500+i as u64*NS;
                a.observe(visit(order,n,n+delta)).unwrap();
                *spot=Some(n+delta);
            }
            let mut expected=Totals::default();
            let mut trail=Vec::new();
            let mut max_delay=0;
            let mut run=0;
            for (i,x) in calendar.into_iter().enumerate(){
                match x {
                    None=>{expected.missed+=1;run=0;}
                    Some(v)=>{
                        expected.delivered+=1;
                        let phase=(v-500)-i as u64*NS;
                        max_delay=max_delay.max(phase);
                        if phase==NS{expected.late+=1}
                        trail.push(v);
                        if i>0{
                            if let Some(old)=calendar[i-1]{
                                if v-old>expected.max_adjacent || expected.max_at.is_none(){
                                    expected.max_adjacent=v-old;
                                    expected.max_at=Some(i as u64);
                                }
                                if phase>100_000+old-(500+(i as u64-1)*NS){
                                    expected.slow+=1;run+=1;
                                    expected.slow_streak=expected.slow_streak.max(run);
                                }else{run=0}
                            }
                        }
                    }
                }
            }
            expected.max_gap=trail.windows(2).map(|w|w[1]-w[0]).max().unwrap_or(0);
            expected.buckets[3]=expected.slow;
            if expected.late+expected.missed==0{expected.spare=Some(999_999-max_delay)}
            assert_eq!(a.finish(500+5*NS).unwrap(),expected,"{code}");
        }
    }
    // Only these phase offsets were measured. The rest of this regression
    // is synthetic. It cannot be cited as another completed duration test.
    const ROWS:[[u64;5];27]=[
        [1,531,1804,7054,8106],
        [2,1114,125859,209797,210929],
        [58,1243,2385,107363,108755],
        [59,163,1636,3629,120409],
        [67,138,1270,3174,4216],
        [68,150,1292,133241,134633],
        [281,5964,7266,9380,10402],
        [282,114,125370,128586,129779],
        [394,5161,6383,8387,9419],
        [395,73,1165,248922,250555],
        [14223,73,1606,24760,25912],
        [14224,189091,190634,192918,193970],
        [142236,1036,2278,4483,5545],
        [142237,998,2250,192398,193650],
        [254068,839,3264,13883,15416],
        [254069,285998,288843,293201,294524],
        [404472,93599,97497,104480,106464],
        [530294,1301,2473,4617,5639],
        [530295,188435,190048,192503,193595],
        [1004467,48,2382,101819,104154],
        [1374069,463,1806,4491,5593],
        [1374070,415086,419264,425225,426658],
        [1414076,1127,2580,5405,6728],
        [1414077,425027,428613,433703,440065],
        [1490358,226,1448,3733,4855],
        [1490359,408,1671,144309,145561],
        [1490360,541,2204,257855,259127],
    ];
    #[test]
    fn synthetic_tail(){
        const N:u64=1_800_000;
        let mut a=Audit::new(0,N).unwrap();
        let mut pick=0;
        let mut peak=[0;4];
        let mut hot=0;
        for i in 0..N{
            let [s,w,m,p,f]=if pick<ROWS.len() && ROWS[pick][0]==i{
                let row=ROWS[pick];pick+=1;row
            }else{[i,800,2000,5000,20_000]};
            let at=i*NS;
            assert_eq!(s,i);
            if f>=100_000{hot+=1}
            for (mx,c) in peak.iter_mut().zip([w,m-w,p-m,f-p]){*mx=(*mx).max(c)}
            a.observe(Event{ordinal:i+1,wake:at+w,sample:at+m,sent:at+p,done:at+f}).unwrap();
        }
        assert_eq!((pick,hot),(27,16));
        let t=a.finish(N*NS).unwrap();
        assert_eq!(t,Totals{delivered:N,missed:0,late:0,max_gap:1_433_337,max_adjacent:1_433_337,
            max_at:Some(1_414_077),slow:12,slow_streak:2,buckets:[5,2,5,0],spare:Some(559_934)});
        assert_eq!(peak,[425_027,125_256,255_651,116_780]);
        println!("TAIL_SYNTH visits={} measured={} hot={} gaps={} streak={} max={} at={} spare={} buckets={:?}",
            t.delivered,pick,hot,t.slow,t.slow_streak,t.max_gap,t.max_at.unwrap(),t.spare.unwrap(),t.buckets);
    }
}
