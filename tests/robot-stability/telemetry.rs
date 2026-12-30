//! Compile the product wire, sample history and extracted readiness predicate.
#[path = "revision-f/source/kernel/src/desktop/onboard_wire.rs"]
pub mod onboard_wire;
#[path = "revision-f/source/kernel/src/desktop/robot_packet.rs"]
pub mod robot_packet;
#[path = "revision-f/source/user/shared/slide_cdr.rs"]
pub mod slide_cdr;
#[path = "revision-f/source/user/shared/slide_page.rs"]
pub mod slide_page;

#[test]
fn readiness_stays_in_the_original_loading_budget() {
    let bound=7_000*MS;
    let mut count=0;
    for lab in [0,1] { for servo in [false,true] { for camera in [false,true] {
        for (deadline,now,ok) in [
            (bound,0,false),(bound,4_000*MS,false),(bound,6_000*MS-1,false),
            (bound,6_000*MS,true),(bound,bound-1,true),(bound,bound,false),
            (bound,bound+1,false),(bound,u64::MAX,false),(0,1,false),
            (3_000*MS-1,2_500*MS,false),(u64::MAX,u64::MAX-1,true),
            (u64::MAX,u64::MAX-1_000*MS-1,false),
        ] {
            assert_eq!(stage_open(lab,servo,camera,deadline,now),lab==0 || !servo || !camera || ok);
            count+=1;
        }
    }}}
    assert_eq!(count,96);
    println!("STAGE_CLOCK cases={count}");
}

#[test]
fn desktop_ready_turns_use_the_same_deadline() {
    let bound=7_000*MS;
    let first=bound-1_000*MS;
    let second=first+MS;
    let mut other=0;
    for lab in [0,1,2] { for servo in [false,true] { for camera in [false,true] {
        if lab==1 && servo && camera { continue; }
        let mut turns=[0;2];
        assert_eq!(desk_turn(lab,servo,camera,0,0,&mut turns),Some(true));
        assert_eq!(turns,[0;2]);
        other+=1;
    }}}
    assert_eq!(other,11);
    for end in [3_000*MS,bound,u64::MAX] {
        let mut turns=[0;2];
        for (now,expected) in [(end-1_000*MS,false),(end-2,false),(end-1,true)] {
            assert_eq!(desk_turn(1,true,true,end,now,&mut turns),Some(expected));
        }
        assert_eq!(turns,[end-1_000*MS,end-2]);
    }
    let mut refused=0;
    for (deadline,now,initial) in [
        (bound,0,[0,0]), (bound,first-1,[0,0]), (bound,bound,[0,0]),
        (bound,first,[first,0]), (bound,first,[second,0]), (bound,bound,[first,0]),
        (bound,second,[0,first]), (bound,second,[first-1,0]),
        (bound,second+1,[second,first]), (bound,second+1,[first,first]),
        (bound,second,[first,second]), (bound,first,[first,second]),
        (bound,bound,[first,second]), (bound,u64::MAX,[first,second]),
        (bound,second+1,[first-1,first]), (3_000*MS-1,2_999*MS,[0,0]),
        (u64::MAX,u64::MAX,[u64::MAX-2,u64::MAX-1]),
    ] {
        let mut turns=initial;
        assert_eq!(desk_turn(1,true,true,deadline,now,&mut turns),None);
        assert_eq!(turns,initial);
        refused+=1;
    }
    assert_eq!(refused,17);
    println!("DESK_TURNS modes={other} sequences=3 rejected={refused}");
}

#[test]
fn admission_does_not_seed_or_reuse_recorded_outputs() {
    use slide_page::{ServoLog,PollLog,SERVO_PAGES,SERVO_COUNT,READ_PEAKS,POLL_PEAKS};
    #[derive(Clone)]
    #[repr(C,align(4096))]
    struct Aligned([u8;4096]);
    let mut storage=vec![Aligned([0;4096]);SERVO_PAGES as usize];
    storage[0].0.fill(0x53);
    let length=storage.len()*4096;
    let check=|v:&mut [Aligned]| {
        let base=v.as_mut_ptr() as usize;
        // Borrow disjoint initialized regions only for this call.
        let first=unsafe {ServoLog::mapped(base,length)}.unwrap();
        let tail=unsafe {PollLog::mapped(base,length)}.unwrap();
        first.virgin(tail)
    };
    assert!(check(&mut storage));
    let reads=4096+SERVO_COUNT*64;
    let suffix=4096+core::mem::size_of::<ServoLog>();
    assert_eq!(suffix,reads+(READ_PEAKS+1)*64);
    assert_eq!(length,suffix+POLL_PEAKS*128+64);
    for (i,off) in [4096,reads-64,reads,reads+READ_PEAKS*64,
                   suffix,suffix+(POLL_PEAKS-1)*128,suffix+POLL_PEAKS*128].into_iter().enumerate() {
        storage[off/4096].0[off%4096]=1+(i%2) as u8;
        assert!(!check(&mut storage));
        storage[off/4096].0[off%4096]=0;
        assert!(check(&mut storage));
    }
    assert!(storage[0].0.iter().all(|v| *v==0x53));
    assert!(storage[1..].iter().all(|s|s.0.iter().all(|v|*v==0)));
    println!("VIRGIN_BANK pages=938 rows=60000 branches=7");
}

use slide_page::MS;
include!(env!("AFFINITY_SOURCE"));

#[path = "revision-f/source/kernel/src/desktop/scanout.rs"]
pub mod boot_pages;

// Compare the actual two walkers against the same fresh, aligned backing.
// This module stands in only for the PMM. All four levels are compared,
// including directory flags and bytes in untouched holes after refusal.
pub mod mm {
    use std::cell::Cell;
    pub const PAGES: usize = 24;
    #[repr(C,align(4096))]
    pub struct Slot(pub [u64;512]);
    pub struct Frame { pub start:u64 }
    thread_local! {
        static BATCH:Cell<(bool,usize,usize,usize)> = const { Cell::new((true,0,0,0)) };
        static SPAN:Cell<(usize,usize,usize)> = const { Cell::new((0,0,0)) };
    }
    pub fn reset(p:&mut [Slot], limit:usize) {
        assert!(limit<=p.len() && limit>=1);
        for x in p.iter_mut() { x.0.fill(0); }
        SPAN.set((p.as_mut_ptr() as usize,1,limit));
    }
    pub fn alloc_frame() -> Option<Frame> {
        let (start,i,limit)=SPAN.get();
        if start==0 || i>=limit {return None;}
        SPAN.set((start,i+1,limit));
        Some(Frame{start:(start+i*4096) as u64})
    }
    // The fake allocator can reject runs while single pages remain
    // available, and records both failed and successful requests.
    pub fn alloc_frame_range(pages:u64) -> Option<Frame> {
        assert!((2..=16).contains(&pages));
        let n=pages as usize;
        let (start,i,limit)=SPAN.get();
        let (allow,attempts,runs,pages)=BATCH.get();
        BATCH.set((allow,attempts+1,runs,pages));
        if !allow || start==0 || i+n>limit { return None; }
        SPAN.set((start,i+n,limit));
        BATCH.set((allow,attempts+1,runs+1,pages+n));
        Some(Frame{start:(start+i*4096) as u64})
    }
    pub fn allow_runs(allow:bool) { BATCH.set((allow,0,0,0)); }
    pub fn counts() -> (usize,usize,usize) {
        let (_,attempts,runs,pages)=BATCH.get();
        (attempts,runs,pages)
    }
    pub fn finish() -> usize { SPAN.replace((0,0,0)).1 }
}

#[test]
fn fresh_supervisor_mirrors_match_original_per_page_and_refuse_in_place() {
    use mirror_pages::{PAGE_SIZE as P,flags::{PRESENT as R,WRITABLE as W,NXE as N,USER}};
    let mut pool:Vec<_>=(0..mm::PAGES).map(|_|mm::Slot([0;512])).collect();
    assert_eq!(core::mem::size_of::<mm::Slot>(),4096);
    let root=pool.as_mut_ptr() as u64;
    assert_eq!(mirror_pages::entry_addr(root),root);
    let run=|pool:&mut [mm::Slot],s:u64,n:u64,limit:usize,batched:bool| {
        mm::reset(pool,limit);
        let root=pool.as_mut_ptr() as u64;
        let mut done=0;
        let mut result=Ok(());
        // Same supervisor passes, a sparse extent and a remapped subset.
        for (base,count,a) in [(s,n,R|W),(s+(n+2)*P,2,R|W),(s,n,R|W|N),
            (s,1,R),(s+(n-1)*P,1,R|N),(s+(n+2)*P,2,R|W|N)] {
            result=if batched {
                // SAFETY: private aligned mock frames. No concurrent aliases.
                unsafe{mirror_pages::map_unpublished_mirror(root,base,count,a)}
            } else {
                (0..count).try_for_each(|i| {
                    let v=base+i*P;
                    mirror_pages::map_page(root,v,v,a & !USER)
                })
            };
            if result.is_err() {break;}
            done+=1;
        }
        let used=mm::finish();
        let bytes:Vec<_>=pool.iter().flat_map(|slot|slot.0.iter().copied()).collect();
        (result,done,used,bytes)
    };
    let (mut good,mut denied)=(0,0);
    for bound in [1u64<<21,1<<30,1<<39] {
        for offset in [0,1,2,33,510,511] {
            let base=bound-offset*P;
            for n in [1,2,5,511,512,513,1025] {
                let want=run(&mut pool,base,n,mm::PAGES,false);
                assert_eq!(want.0,Ok(()));assert_eq!(want.1,6);
                let got=run(&mut pool,base,n,mm::PAGES,true);
                assert!(got==want,"extent {base} {n}");
                good+=1;
                for limit in 1..want.2 {
                    let x=run(&mut pool,base,n,limit,false);
                    let y=run(&mut pool,base,n,limit,true);
                    assert!(x==y && x.0.is_err() && x.2==limit);
                    denied+=1;
                }
            }
        }
    }
    assert_eq!(good,126);assert!(denied>=378);
    let bad=[(0,0,1,R),(root+1,0,1,R),(root,1,1,R),(root,0,0,R),
        (root,0,1,W),(root,0,1,R|USER),(root,0,1,R|128),(root,0,u64::MAX,R),
        (root,u64::MAX-P+1,1,R),(root,(1u64<<47)-P,2,R)];
    for (ptr,s,n,a) in bad {
        mm::reset(&mut pool,mm::PAGES);
        assert!(unsafe{mirror_pages::map_unpublished_mirror(ptr,s,n,a)}.is_err());
        assert_eq!(mm::finish(),1);
        assert!(pool.iter().all(|z|z.0.iter().all(|&v|v==0)));
    }
    println!("MIRROR sparse={good} refused=10 allocation_failures={denied}");
}

#[test]
fn pace_span_is_conservative_on_stalls_and_integer_boundaries() {
    let mut bounds=0;
    for hz in [0u64,99_999_999,100_000_000,1_000_000_003,10_000_000_000,10_000_000_001,u64::MAX] {
        let valid=(100_000_000..=10_000_000_000).contains(&hz);
        for ns in [0u64,1,15_999,16_000,16_001,127_999,128_000,128_001,255_999,256_000,256_001,u64::MAX] {
            let expected=if valid { (hz as u128)*u128::from(ns.min(256_000))/1_000_000_000 } else { 0 };
            assert_eq!(u128::from(hint_runway(hz,ns)),expected);
            assert!(hint_runway(hz,ns)>=servo_wait_cycles(hz,ns));
        }
        for far in [false,true] {
            let width=if far {16u64} else {4};
            for n in [0u64,1,3,15,63,112,124,127,128,u64::MAX] {
                for step in [0u64,1,2,3,4,8,16,17,u64::MAX] {
                    let base=n.saturating_add(step);
                    for hi in [0u64,1,25,3_000,10_000,u64::MAX] {
                        let cal=(hz as u128*16).div_ceil(1_000_000) as u64;
                        let soft=hi.saturating_mul(width*2);
                        let weak=hi.saturating_mul(base.saturating_sub(n)).saturating_mul(2);
                        for left in [0u64,1,cal.saturating_sub(1),cal,cal+1,
                            soft.saturating_sub(1),soft,soft.saturating_add(1),
                            weak,weak.saturating_add(1),u64::MAX] {
                            let single=((n as u128)+1).min(128);
                            let mut expected=single;
                            if valid && n<128 && base>n && base<=128 && step<=width && hi!=0
                                && left>cal {
                                for span in [step,width] {
                                    if (left as u128)>2*(hi as u128)*(span as u128) {
                                        expected=((n as u128)+(span as u128)).min(128);
                                    }
                                }
                            }
                            let chosen=paced_probe(far,n,base,left,hi,hz);
                            assert_eq!(chosen as u128,expected);
                            if n<128 { assert!(n<chosen && chosen<=128 && chosen-n<=width); }
                            bounds+=1;
                        }
                    }
                }
            }
        }
    }
    assert_eq!(bounds,83160);
    for width in 0..=17u64 {
        for (old,x,y) in [(0,1,1),(9,3,2),(0,0,u64::MAX),(321,3,4),(3,100,131),(u64::MAX,1,9)] {
            let want=if x>=y || width==0 || width>16 {u64::MAX}
                else { old.max(((y as u128-x as u128+u128::from(width)-1)/u128::from(width)) as u64) };
            assert_eq!(hint_group_cost(old,x,y,width),want);
        }
    }
    // A flat observation sticks even when the following one advances.
    assert_eq!(hint_group_cost(hint_group_cost(10,20,20,4),20,40,4),u64::MAX);
    println!("PACE_EDGE cases={bounds} rates=7 runway=84 cost=109");
}

#[test]
fn pace_span_never_publishes_or_skips_a_lease_observation() {
    // The counter is an interval hint. Only a new clock probe can release.
    fn wait(ns:u64,revoked:u64,abnormal:u64) -> (u64,u64,u64) {
        let hz=1_000_000_000;
        let cycles=servo_wait_cycles(hz,ns);
        let far=distant_hint(ns,hz);
        let mut probe=next_hint_group(far,0,cycles,hz);
        let (mut calls,mut reads,mut last,mut pos,mut hi)=(0,0,0,0,0);
        for n in 1..=128 {
            for _ in 0..16 {
                calls+=1;
                if calls==revoked {return (calls,reads,0);}
            }
            if n<probe {continue;}
            let count=match abnormal {1=>5,2 if reads!=0=>3,3=>u64::MAX,_=>n*900};
            reads+=1;
            if !poll_again(5,count,cycles,n) {return (calls,reads,1);}
            hi=hint_group_cost(hi,5+last,count,n-pos);
            pos=n;
            last=count-5;
            let base=next_hint_group(far,n,cycles-last,hz);
            probe=paced_probe(far,n,base,hint_runway(hz,ns).saturating_sub(last),hi,hz);
            if abnormal==1 {assert_eq!(probe,n+1);}
            assert!(n<probe && probe<=n+if far {16} else {4});
        }
        unreachable!()
    }
    for ns in [256_000,128_000] {
        for revoked in 1..=2048 {
            let (actual,_,expiry)=wait(ns,revoked,0);
            assert_eq!((actual,expiry),(revoked,0));
        }
        let (calls,reads,expiry)=wait(ns,2049,0);
        assert_eq!((calls,expiry),(2048,1));
        if ns==256_000 {assert_eq!(reads,8);} else {assert!(reads>=32 && reads<64);}
        assert_eq!(wait(ns,2049,1).0,2048);
        assert_eq!(wait(ns,2049,2).1,2);
        assert_eq!(wait(ns,2049,3).1,1);
    }
    println!("PACE_RUN revocations=4096 capped=2 anomalies=6");
}

#[test]
fn idle_queue_preserves_supervision_and_all_wake_requests() {
    // Every possible first tick transition, including the final read.
    for n in 1u64..=14_336 {
        let (mut reads,mut clocks,mut checks)=(0u64,0u64,0u64);
        let got=lab_queue_probe(9,80,20,
            ||{reads+=1; if reads==n {10} else {9}},
            ||{clocks+=1;99},||{checks+=1;true});
        let block=(n-1)/2048+1;
        let guard=(n-1)/32+1;
        assert_eq!((reads,clocks,checks),(n,block,guard));
        assert_eq!(got,[block,block,n,guard,0,0,1,0]);
    }
    // A revocation or pending request must not be lost at any check.
    for n in 1u64..=448 {
        let (mut checks,mut reads)=(0u64,0u64);
        let row=lab_queue_probe(1,9,20,||{reads+=1;1},||9,||{
            checks+=1;
            lab_queue_clear(1,LAB_WORKERS,2,7,true,checks==n)
        });
        let block=(n-1)/64+1;
        assert_eq!(row,[block,block,32*(n-1),n,0,1,0,0]);
        assert_eq!((reads,checks),(32*(n-1),n));
    }
    for n in 1u64..=7 {
        for stop in [79u64,100,u64::MAX] {
            let mut calls=0u64;
            let row=lab_queue_probe(1,80,20,||1,||{
                calls+=1;
                if calls==n {stop} else {99}
            },||true);
            assert_eq!(row,[n,n-1,2048*(n-1),64*(n-1),1,0,0,0]);
        }
    }
    assert_eq!(lab_queue_probe(0,0,0,||panic!(),||0,||panic!()),[1,0,0,0,1,0,0,0]);
    assert_eq!(lab_queue_probe(0,1,9,||0,||2,||true),[7,7,14336,448,0,0,0,1]);
    let mut valid=0;
    for active in [0,1,2] { for mask in [0,4,8,12] { for rt in [0,1,2,3] {
        for owner in [0,1,65534,65535,u32::MAX] { for timer in [false,true] { for pending in [false,true] {
            let expected=(active,mask,rt,timer,pending)==(1,12,2,true,false) && matches!(owner,1|65534);
            assert_eq!(lab_queue_clear(active,mask,rt,owner,timer,pending),expected);
            valid+=u64::from(expected);
        }}}
    }}}
    assert_eq!(valid,2);
    println!("QUEUE_SCAN ticks=14336 pending=448 clocks=21 guards=960 cap=7");
}

#[test]
fn desktop_probe_intervals_are_half_open_and_read_only() {
    let arm=6_309_380_657u64;
    let mut checked=0;
    for hz in [100_000_000u64,2_596_284_881,10_000_000_000] {
        let first_cycle=|ns:u64| ((ns as u128 * hz as u128).div_ceil(1_000_000_000)) as u64;
        for edge in 0..=20_000u64 {
            let exact=first_cycle(arm+edge*500_000);
            for (sample,bin) in [(exact-1,edge.checked_sub(1)),(exact,(edge<20_000).then_some(edge))] {
                let expected=bin.map(|i|((i/64)as usize,1u64<<(i%64)));
                assert_eq!(lab_bsp_bin(sample,hz,arm),expected);
                checked+=1;
            }
        }
    }
    assert_eq!(checked,120006);
    for hz in [0,99_999_999,10_000_000_001,u64::MAX] {
        assert_eq!(lab_bsp_bin(0,hz,arm),None);
    }
    assert_eq!(lab_bsp_bin(u64::MAX,100_000_000,arm),None);
    assert_eq!(lab_bsp_bin(0,1_000_000_000,0),None);
    let mut trials=0;
    for changed in [0,1,255,256,257,1000,2047,2048] {
        for start in [0u64,1,u64::MAX-2] {
            for budget in [0u64,1,2,8,99] {
                let run=|observe:bool| {
                    let (mut reads,mut calls)=(0u64,0u64);
                    let (mut counts,mut stops)=([0;3],[0;4]);
                    let read=||{reads+=1;u64::from(reads>changed)};
                    let clock=||{let c=start.wrapping_add(calls);calls+=1;c};
                    let (quiet,first)=if observe {
                        lab_bsp_sample(budget,0,read,clock,&mut counts,&mut stops)
                    } else {
                        (lab_bsp_coast(budget,0,read,clock,&mut counts,&mut stops),(budget!=0).then_some(start))
                    };
                    (quiet,first,reads,calls,counts,stops)
                };
                assert_eq!(run(true),run(false));
                trials+=1;
            }
        }
    }
    assert_eq!(trials,120);
    println!("BSP_PROBE edges={checked} transcripts={trials} invalid=6");
}

#[test]
fn desktop_timer_probes_stop_at_any_tick_or_eight_blocks() {
    let (mut probes,mut stops)=([0;3],[0;4]);
    assert!(!lab_bsp_coast(0,0,||panic!(),||panic!(),&mut probes,&mut stops));
    assert_eq!((probes,stops),([0;3],[0;4]));
    let mut cases=0;
    for tick in [0u64,u64::MAX] {
        for delta in [0u64,1,2,3,19,20,21,999,1000,1001] {
            for change in 1u64..=2049 {
                let (mut reads,mut clocks)=(0u64,0u64);
                let mut counts=[0;3];
                let mut out=[0;4];
                assert!(lab_bsp_coast(20,tick,||{
                    reads+=1;
                    if reads==change {tick.wrapping_add(1)} else {tick}
                },||{
                    let x=(u64::MAX-5).wrapping_add(clocks*delta);
                    clocks+=1;
                    x
                },&mut counts,&mut out));
                // Independent per-load model. A change on any boundary
                // wins over the optional timestamp at that boundary.
                let mut n=0u64;
                let mut used=0u64;
                let mut by_tick=false;
                while n<2048 && used<20 {
                    n+=1;
                    if n==change {by_tick=true;break;}
                    if n%256==0 {used+=delta;}
                }
                let by_time=used>=20;
                let groups=n.div_ceil(256);
                let changed=u64::from(by_tick);
                assert_eq!((reads,clocks),(n,1+groups-changed));
                assert_eq!(counts,[groups,n,changed]);
                assert_eq!(out,[u64::from(by_time),u64::from(!by_time && !by_tick),
                    u64::from(used>=1000),used]);
                cases+=1;
            }
        }
    }
    assert_eq!(cases,40980);
    println!("BSP_COAST cases={cases} max_groups=8 max_reads=2048 probes=9");
}

#[test]
fn desktop_window_never_stretches_the_local_read_limit() {
    let (mut probes,mut stops)=([0;3],[0;4]);
    assert!(!lab_bsp_window(0,0,||panic!(),||panic!(),&mut probes,&mut stops));
    assert_eq!((probes,stops),([0;3],[0;4]));
    let mut cases=0;
    // Both the tick and counter cross zero. A change on the last
    // possible read still takes precedence over the next clock check.
    for tick in [0u64,u64::MAX] {
        for delta in [0u64,1,3,19,20,21,999,1000,1001] {
            for at in 1u64..=2049 {
                let mut n=0u64;
                let mut stamps=0u64;
                let mut reads=[0;3];
                let mut stats=[0;4];
                assert!(lab_bsp_window(20,tick,||{
                    n+=1;
                    if n==at {tick.wrapping_add(1)} else {tick}
                },||{
                    let x=(u64::MAX-5).wrapping_add(stamps*delta);
                    stamps+=1;
                    x
                },&mut reads,&mut stats));
                let cap=if delta==0 {2048} else {20u64.div_ceil(delta).min(64)*32};
                let want=at.min(cap);
                let groups=want.div_ceil(32);
                let changed=u64::from(at<=cap);
                let elapsed=(groups-changed)*delta;
                let expired=u64::from(elapsed>=20);
                assert_eq!((n,stamps),(want,1+groups-changed));
                assert_eq!(reads,[groups,want,changed]);
                assert_eq!(stats,[expired,1-changed-expired,u64::from(elapsed>=1000),elapsed]);
                cases+=1;
            }
        }
    }
    assert_eq!(cases,36882);
    println!("BSP_WINDOW cases={cases} max_groups=64 max_reads=2048 probes=65");
}

#[test]
fn controller_core_never_enters_desktop_tick_burst() {
    assert_eq!(lab_bsp_budget(1,12,2,1,42,2_700_000_000),0);
    let mut cases=0;
    // For each possible tick-change point, use a real counter budget
    // through wrap and compare against a separate integer bound.
    for start in [0u64,u64::MAX] {
        for stop in [0u64,1,2,7,16,255,256,257,1024] {
            for at in 1u64..=2049 {
                let mut count=[0u64;3];
                let (mut ticks,mut probes)=(0u64,0u64);
                let served=lab_bsp_poll(stop,start,256,
                    ||lab_bsp_tick(start,8,||{
                        ticks+=1;
                        if ticks==at {start.wrapping_add(1)} else {start}
                    },&mut count),
                    ||{let r=u64::MAX.wrapping_sub(3).wrapping_add(probes);probes+=1;r});
                assert_eq!(served,stop>0);
                let cap=stop.min(256)*8;
                let seen=at.min(cap);
                let changed=u64::from(at<=cap);
                let groups=seen.div_ceil(8);
                assert_eq!(count,[groups,seen,changed]);
                assert_eq!(ticks,seen);
                assert_eq!(probes,u64::from(served)+groups-changed);
                cases+=1;
            }
        }
    }
    assert_eq!(cases,36882);
    println!("BSP_TICK cases={cases} max_groups=256 max_reads=2048");
}

#[test]
fn private_mirror_batches_only_absent_required_tables_and_falls_back() {
    use mirror_pages::{PAGE_SIZE as P,flags::{PRESENT as R,WRITABLE as W,NXE as N}};
    let mut pool:Vec<_>=(0..520).map(|_|mm::Slot([0;512])).collect();
    let run=|pool:&mut [mm::Slot],base:u64,n:u64,limit:usize,seed:bool,fast:bool,allow:bool| {
        mm::reset(pool,limit);
        mm::allow_runs(allow);
        // Physical memory need not initially contain zeroes. Do not
        // touch an unallocated frame, even on a partial allocation.
        for x in &mut pool[1..] { x.0.fill(0xeeee_eeee_eeee_eeee); }
        let root=pool.as_mut_ptr() as u64;
        let mut result=Ok(());
        let mut done=0;
        for (start,pages,attrs) in [(base+P*(n/2),u64::from(seed),R|N),
                                     (base,n,R|W),(base,n,R|W|N),(base,1,R),
                                     (base+(n-1)*P,1,R|N)] {
            if pages==0 {continue}
            result=if fast {
                // SAFETY: private, freshly reset mock root. Each allocated
                // slot belongs only to this invocation until mm::finish.
                unsafe{mirror_pages::map_unpublished_mirror(root,start,pages,attrs)}
            } else {
                (0..pages).try_for_each(|i|{
                    let va=start+i*P;
                    mirror_pages::map_page(root,va,va,attrs)
                })
            };
            if result.is_err(){break}
            done+=1;
        }
        let used=mm::finish();
        let bytes:Vec<_>=pool[..limit].iter().flat_map(|s|s.0.iter().copied()).collect();
        assert!(pool[limit..].iter().all(|s|s.0.iter().all(|x|*x==0xeeee_eeee_eeee_eeee)));
        ((result,done,used,bytes),mm::counts())
    };
    let mut checks=0;
    let mut refusals=0;
    for start in [0,511*P,(1<<30)-P,(1<<30)-8*512*P,(1<<39)-514*P,(1<<39)+P] {
        for n in [1,2,513,3*512+1,16*512,33*512+1] {
            for seed in [false,true] {
                let (want,_)=run(&mut pool[..48],start,n,48,seed,false,false);
                assert!(want.0.is_ok());
                for allow in [false,true] {
                    let (got,(attempts,runs,pages))=run(&mut pool[..48],start,n,48,seed,true,allow);
                    assert!(got==want,"base {start} count {n} seed {seed} mode {allow}");
                    if allow { assert_eq!(attempts,runs); assert!(pages<=want.2-1); }
                    else { assert!(attempts<=1);assert_eq!((runs,pages),(0,0)); }
                    checks+=1;
                }
                for limit in [1,3,5,9,17,19,21,34,want.2-1] {
                    if limit>=want.2 {continue}
                    let (expected,_)=run(&mut pool[..48],start,n,limit,seed,false,false);
                    let (got,_)=run(&mut pool[..48],start,n,limit,seed,true,true);
                    assert!(expected.0.is_err() && got==expected,"limit {limit} at {start}");
                    refusals+=1;
                }
            }
        }
    }
    let (want,_)=run(&mut pool,0,1<<18,520,false,false,false);
    let (full,stats)=run(&mut pool,0,1<<18,520,false,true,true);
    assert!(full==want && full.0.is_ok() && full.2==515);
    assert_eq!(stats,(32,32,512));
    let (fragmented,stats)=run(&mut pool,0,1<<18,520,false,true,false);
    assert!(fragmented==want);
    assert_eq!(stats,(1,0,0));
    assert_eq!(checks,144);
    assert!(refusals>200);
    println!("PRIVATE_PT cases={checks} pages=512 runs=32 fragmented=1 refusals={refusals}");
}

#[test]
fn sampled_bytes_are_the_identical_stream_and_only_the_first_is_bracketed() {
    use std::cell::Cell;
    let buf: Vec<u8> = (0..8192usize).map(|i| (i.wrapping_mul(37) ^ (i >> 3)) as u8).collect();
    let mut received = Vec::with_capacity(buf.len());
    let batch = TraceBatch::reserve().unwrap();
    assert_eq!((batch.arm_stamp, batch.image_stamp), ([0; 2], [0; 2]));
    for n in 0..=buf.len() {
        received.clear();
        let count = Cell::new(0usize);
        let sampled = Cell::new(0usize);
        let marks = stamp_first(&buf[..n], || {
            let i = sampled.get();
            assert!(i < 2);
            assert_eq!(count.get(), i);
            sampled.set(i + 1);
            [17, 19][i]
        }, |part| {
            assert!(!part.is_empty());
            if count.get() == 0 {
                assert_eq!((part.len(), sampled.get()), (1, 1));
            } else {
                assert_eq!((count.get(), sampled.get()), (1, 2));
            }
            received.extend_from_slice(part);
            count.set(count.get() + part.len());
        });
        assert_eq!(&received[..], &buf[..n]);
        assert_eq!(marks, if n == 0 { [0; 2] } else { [17, 19] });
        assert_eq!(sampled.get(), if n == 0 { 0 } else { 2 });
    }
    let mut bad = [u64::MAX, 0].into_iter();
    assert_eq!(stamp_first(b"x", || bad.next().unwrap(), |_| {}), [u64::MAX, 0]);
    println!("EDGE_CLOCK lengths=8193 first=1 loss=0 malformed=raw");
}

#[test]
fn pit_pacing_cannot_stall_or_complete_the_timer() {
    for (hz, step, expected) in [
        (1_000_000u64,1u64,2u64), (2_600_000_000,100,27),
        (2_600_000_000,101,27), (u64::MAX,1000,101),
        (u64::MAX,1,129), (0,1,2),
    ] {
        let mut reads = 0;
        assert!(lab_poll_gap(hz, || { reads += 1; reads * step }));
        assert_eq!(reads,expected);
    }
    let mut n = 0;
    assert!(!lab_poll_gap(2_600_000_000, || { n+=1; 22 }));
    assert_eq!(n,129);
    for at in 2..=129 {
        let mut call = 0;
        assert!(!lab_poll_gap(u64::MAX, || {
            call += 1;
            if call==at { 0 } else { call }
        }));
        assert_eq!(call,at);
    }
    use lab_original_pit::{wait_for_pit,Refusal::*};
    for (edge, status, result) in [
        (1,0xb0,Ok(())), (1,0,Err(PitZero)), (2,0xa0,Err(PitBadStatus)),
        (200_000,0xb0,Ok(())), (200_001,0xb0,Err(PitTimeout)),
    ] {
        let mut probes = 0;
        let mut time = 0u64;
        let actual = wait_for_pit(|| {
            probes += 1;
            assert!(lab_poll_gap(2_600_000_000, || { time+=2600; time }));
            if probes == edge { status } else { 0x30 }
        },200_000);
        assert_eq!(actual,(edge.min(200_000),result));
        assert_eq!(probes,actual.0);
    }
    let mut wrap = [u64::MAX,0].into_iter();
    assert!(!lab_poll_gap(2_600_000_000, || wrap.next().unwrap()));
}

#[test]
fn paired_clock_keeps_a_measured_pair_and_rejects_inconsistent_clocks() {
    let cold = (1_000_000_000, 2_000_000_000);
    let middle = (999_000_000, 2_001_000_000);
    let high = (1_001_000_000, 2_002_000_000);
    let three = [cold, middle, high];
    for a in 0..3 {
        for b in 0..3 {
            if b == a { continue; }
            let p = [three[a], three[b], three[3-a-b]];
            let i = lab_choose_clock(p).unwrap();
            assert_eq!(p[i], middle);
        }
    }
    assert_eq!(lab_choose_clock([cold; 3]), Some(1));
    assert_eq!(lab_choose_clock([cold, high, cold]), Some(2));
    for x in [(1_000,1_000_000), (100_000_000_000,100_000_000_000)] {
        assert_eq!(lab_choose_clock([x; 3]), Some(1));
    }
    for x in [(0,0), (999,1_000_000), (1_000,999_999),
              (100_000_000_001,2_000_000), (1_000_000,100_000_000_001),
              (u64::MAX,u64::MAX)] {
        assert_eq!(lab_choose_clock([x; 3]), None);
    }
    for db in [0, 1, 4_999_999, 5_000_000, 5_000_001] {
        for dt in [0, 1, 9_999_999, 10_000_000, 10_000_001] {
            let y = (cold.0 + db, cold.1 + dt);
            // Moving both rates up within tolerance bounds their ratio too.
            let ok = db <= 5_000_000 && dt <= 10_000_000;
            assert_eq!(lab_choose_clock([cold,cold,y]).is_some(), ok);
            let a = (cold.0 + db, cold.1);
            let b = (cold.0, cold.1 + dt);
            let ratio_ok = (a.0 as u128 * b.1 as u128) * 200
                         <= (cold.0 as u128 * cold.1 as u128) * 201;
            for p in [[a,cold,b],[b,cold,a],[cold,b,a]] {
                assert_eq!(lab_choose_clock(p).is_some(), ratio_ok);
            }
        }
    }
}

#[test]
fn deferred_ack_requires_a_real_sole_owner_switch() {
    use sched_model::SchedClass::{Normal,Rt};
    let mut accepted=0;
    for mask in 0..(1u32<<18) {
        let bad=|n:u32| mask&(1u32<<n)!=0;
        let tid=if bad(0){sched_model::IDLE_TID}else{12};
        let solo=lab_irq_admit(tid,!bad(1),if bad(2){Normal}else{Rt},if bad(3){6}else{2},
            if bad(4){0}else{1},if bad(5){u16::MAX}else{1},bad(6),
            if bad(7){1}else{u16::MAX},bad(8)||bad(9));
        let mut calls=0;
        let yes=lab_deferred_ack(tid,if bad(10){13}else{12},if bad(11){2}else{1},
            if bad(12){6}else{2},solo,!bad(13),if bad(14){0}else{1},
            if bad(15){0}else{12},if bad(16){u32::MAX}else{12},
            || {calls+=1; !bad(17)});
        assert_eq!(calls,if mask&0x1ffff==0 {1}else{0});
        assert_eq!(yes,mask==0);
        accepted+=usize::from(yes);
    }
    assert_eq!(accepted,1);
    // Model the exact linearization point. A fresh request immediately
    // after the exchange must survive the return to the scheduler.
    use std::sync::atomic::{AtomicBool,Ordering::SeqCst};
    let flag=AtomicBool::new(true);
    let take=||flag.swap(false,SeqCst);
    let ack=||lab_deferred_ack(12,12,1,2,true,true,1,12,12,take);
    assert!(lab_deferred_ack(12,12,1,2,true,true,1,12,12,|| {
        let old=take(); flag.store(true,SeqCst); old
    }));
    assert!(flag.load(SeqCst));
    assert!(ack());
    assert!(!flag.load(SeqCst));
    assert!(!ack());
    for owner in [0,13,u32::MAX] {
        flag.store(true,SeqCst);
        assert!(!lab_deferred_ack(12,12,1,2,true,true,1,12,owner,take));
        assert!(flag.load(SeqCst));
    }
    println!("DEFER_ACK states=262144 eligible=1 new_request=kept absent=0");
}

#[test]
fn solo_controller_finishes_the_original_slice_without_renewal() {
    use sched_model::SchedClass::{Normal,Rt};
    let mut eligible=0;
    for mask in 0..(1u32<<18) {
        let bad=|n:u32| mask&(1u32<<n)!=0;
        let tid=if bad(0){sched_model::IDLE_TID}else{12};
        let solo=lab_irq_admit(tid,!bad(1),if bad(2){Normal}else{Rt},if bad(3){6}else{2},
            if bad(4){0}else{1},if bad(5){u16::MAX}else{1},bad(6),
            if bad(7){1}else{u16::MAX},bad(8)||bad(9));
        let age=lab_continue_slice(tid,if bad(10){2}else{1},if bad(11){6}else{2},solo,
            100,if bad(12){150}else{149},bad(13),if bad(14){0}else{1},
            if bad(15){4}else{12},if bad(16){u32::MAX}else if bad(17){0}else{12});
        assert_eq!(age,(mask==0).then_some(49));
        eligible+=usize::from(age.is_some());
    }
    assert_eq!(eligible,1);
    for age in 0..=51u64 {
        let end=100+age;
        let early=lab_keep_running(1,2,2,1,1,true,false,false,
            sched_model::slice_expired(100,end),100,end);
        let mid=lab_continue_slice(12,1,2,true,100,end,false,1,12,12);
        let renewed=lab_renewable(12,1,2,true,100,end,false,1,12,12);
        assert_eq!(early,age<8);
        assert_eq!(mid,(8..50).contains(&age).then_some(age));
        assert_eq!(renewed,age>=50);
        assert_eq!(u8::from(early)+u8::from(mid.is_some())+u8::from(renewed),1);
        assert_eq!(lab_continue_slice(12,1,2,true,100,end,true,1,12,12),None);
    }
    let top=u64::MAX;
    for (a,b,v) in [(top,0,None),(100,99,None),(top-7,top,None),
        (top-8,top,Some(8)),(top-49,top,Some(49)),(top-50,top,None),(0,top,None)] {
        assert_eq!(lab_continue_slice(12,1,2,true,a,b,false,1,12,12),v);
    }
    println!("MID_SLICE states=262144 eligible={eligible} ages=52 extremes=7");
}

#[test]
fn full_quantum_requires_the_only_eligible_controller_and_no_request() {
    use sched_model::SchedClass::{Normal,Rt};
    let mut eligible=0;
    for mask in 0..(1u32<<18) {
        let bad=|n:u32| mask&(1u32<<n)!=0;
        let tid=if bad(0) {sched_model::IDLE_TID} else {12};
        let solo=lab_irq_admit(tid,!bad(1),if bad(2){Normal}else{Rt},if bad(3){6}else{2},
            if bad(4){0}else{1},if bad(5){u16::MAX}else{1},bad(6),
            if bad(7){1}else{u16::MAX},bad(8)||bad(9));
        let ok=lab_renewable(tid,if bad(10){2}else{1},if bad(11){6}else{2},solo,
            100,if bad(12){149}else{150},bad(13),if bad(14){0}else{1},
            if bad(15){4}else{12},if bad(16){u32::MAX}else if bad(17){0}else{12});
        assert_eq!(ok,mask==0);
        eligible+=usize::from(ok);
    }
    assert_eq!(eligible,1);
    let top=u64::MAX;
    for (a,b,yes) in [(0,0,false),(0,49,false),(0,50,true),(0,51,true),(1,50,false),
        (1,51,true),(top-49,top,false),(top-50,top,true),(top,0,false),(100,5,false),(0,top,true)] {
        assert_eq!(lab_renewable(3,1,2,true,a,b,false,1,12,3),yes);
    }
    println!("RESELECT states=262144 eligible={eligible} boundaries=11");
}

#[test]
fn only_an_active_servo_camera_defers_the_receipt() {
    let mut count=0;
    for lab in [0,1,2,u64::MAX] {
        for flags in 0..8u8 {
            assert_eq!(defer_arm_log(lab,flags&1!=0,flags&2!=0,flags&4!=0),lab==1 && flags==7);
            count+=1;
        }
    }
    println!("ARM_REPORT modes={count} deferred=1");
}

#[test]
fn preseed_is_atomic_and_later_frames_keep_real_damage() {
    use boot_pages::{Chain,Device,Rect,WIDTH as W,HEIGHT as H};
    const N:usize=W*H;
    const FULL:Rect=Rect(0,0,W,H);
    struct Display {
        screen:usize, scene:Vec<u32>, pages:Vec<Vec<u32>>, order:Vec<usize>,
        seed:bool, short:usize, foreign:usize, calls:usize, flips:usize, pixels:usize,
    }
    impl Display {
        fn new(seed:bool)->Self {
            Self {screen:0,scene:(0..N as u32).collect(),pages:vec![vec![u32::MAX;N];4],
                  order:Vec::new(),seed,short:0,foreign:0,calls:0,flips:0,pixels:0}
        }
    }
    impl Device for Display {
        fn seed_on_boot(&mut self)->bool { self.seed }
        fn visible_y(&mut self)->u16 {
            self.calls+=1;
            if self.calls==self.foreign { self.screen=3; }
            (self.screen*H) as u16
        }
        fn copy(&mut self,p:usize,Rect(x,y,w,h):Rect)->usize {
            assert!((1..=3).contains(&p) && p!=self.screen && w>0 && h>0 && x+w<=W && y+h<=H);
            self.order.push(p);
            if self.short==self.order.len() {
                self.pages[p][0]=self.scene[0];
                return w*h-1;
            }
            for yy in y..y+h {
                let lo=yy*W+x;
                self.pages[p][lo..lo+w].copy_from_slice(&self.scene[lo..lo+w]);
            }
            self.pixels+=w*h;
            w*h
        }
        fn select_y(&mut self,y:u16) {
            assert_eq!(y as usize%H,0);
            self.screen=y as usize/H;
            assert_eq!(self.pages[self.screen],self.scene);
            self.flips+=1;
        }
    }
    for short in 1..=3 {
        let (mut chain,mut v)=(Chain::new(),Display::new(true));
        v.short=short;
        assert_eq!(chain.submit([FULL].into_iter(),N,&mut v),None);
        assert_eq!(v.flips,0);
        assert_eq!(v.screen,0);
        v.order.clear();
        v.short=0;
        v.scene[777]=0xbaad;
        assert_eq!(chain.submit([Rect(777,0,1,1)].into_iter(),1,&mut v),Some(1));
        assert_eq!(v.order,[2,3,1]);
        assert!(v.pages[1..].iter().all(|pixels|pixels==&v.scene));
    }
    for fault in 1..=6 {
        let (mut chain,mut v)=(Chain::new(),Display::new(true));
        v.foreign=fault;
        assert_eq!(chain.submit([FULL].into_iter(),N,&mut v),None);
        let at=(v.order.len(),v.flips);
        assert_eq!(v.calls,fault);
        assert_eq!(chain.submit([FULL].into_iter(),N,&mut v),None);
        assert_eq!((v.order.len(),v.flips),at);
        assert_eq!(v.calls,fault);
    }
    for seed in [true,false] {
        let (mut chain,mut v)=(Chain::new(),Display::new(seed));
        assert_eq!(chain.submit([FULL].into_iter(),N-1,&mut v),None);
        assert_eq!(v.calls,0);
        assert_eq!(chain.submit([FULL].into_iter(),N,&mut v),Some(1));
        assert_eq!(v.order,if seed {vec![2,3,1]} else {vec![1]});
        for turn in 1..=96 {
            let pos=turn*51709%N;
            v.scene[pos]^=turn as u32;
            v.pixels=0;
            let result=chain.submit([Rect(pos%W,pos/W,1,1)].into_iter(),1,&mut v);
            assert_eq!(result,Some(turn%3+1));
            if seed || turn>2 { assert!(v.pixels<=3*20*16); }
            else { assert_eq!(v.pixels,N); }
        }
        assert!(v.pages[0].iter().all(|x|*x==u32::MAX));
        assert_eq!(v.flips,97);
    }
    println!("SEED comparison=192 short=3 foreign=6 modes=2");
}

#[test]
fn preannouncing_the_actual_arm_is_idempotent_and_never_rebinds_a_run() {
    let mut checks=0;
    for start in [0,1,200_000_000,u64::MAX] {
        for second in [0,1,200_000_000,u64::MAX] {
            let mut key=0;
            assert_eq!(first_arm(&mut key,start),start!=0);
            assert_eq!(key,start);
            assert_eq!(first_arm(&mut key,second),start==0 && second!=0);
            assert_eq!(key,if start==0 {second} else {start});
            assert!(!first_arm(&mut key,second));
            checks+=1;
        }
    }
    println!("CAMERA_ARM sequences={checks}");
}

#[test]
fn preceding_irq_return_is_scoped_to_one_interrupted_frame() {
    let hz=1_000_000;
    let bank=TimerBank::<3>::new();
    assert_eq!(bank.prior_return(0),None);
    bank.note(hz,1000,1020,1600,true);
    assert_eq!(bank.prior_return(0),Some(0)); // first row has no predecessor
    bank.returned(1600,1650);
    bank.note(hz,1670,1680,1690,true); // too short to store
    bank.note(hz,2300,2320,2340,false); // prior IRQ switched away
    assert_eq!(bank.prior_return(1),Some(0));
    bank.returned(2340,2600);
    bank.note(hz,2980,3080,3090,true);
    assert_eq!(bank.prior_return(2),Some(2600));
    assert_eq!(bank.row(2),Some([4,2340,2980,3080,3090,1]));
    bank.returned(3090,3100);
    bank.note(hz,3800,3810,3820,false);
    assert_eq!(bank.prior_return(3),None);
    assert_eq!(bank.prior_return(usize::MAX),None);
    assert_eq!(bank.prior_return(2),Some(2600));
    assert_eq!(bank.invalid.load(Ordering::Acquire),0);
    for (done,stamp,twice) in [(0,0,false),(8,10,false),(9,8,false),(9,10,true),(9,501,false)] {
        let test=TimerBank::<1>::new();
        test.note(hz,7,8,9,true);
        if twice {test.returned(9,9);}
        test.returned(done,stamp);
        test.note(hz,500,508,509,true);
        assert_eq!(test.invalid.load(Ordering::Acquire),1);
    }
    for delta in 0..=1000 {
        let test=TimerBank::<1>::new();
        test.note(hz,1,2,3,true);
        test.returned(3,3+delta);
        test.note(hz,1003,1004,1005,false);
        assert_eq!(test.prior_return(0),Some(3+delta));
        assert_eq!(test.invalid.load(Ordering::Acquire),0);
    }
    println!("IRQ_TAIL endpoints=1001 bad=5 retained=3 missing=2");
}

#[test]
fn retained_timer_intervals_match_independent_stable_sort_after_retirement() {
    let mut cases=0;
    for seed in 0..7u64 {
        let trace=TimerBank::<2048>::new();
        let mut prev=100;
        trace.note(1_000_000,prev,prev,prev,true);
        let mut costs=Vec::new();
        for j in 0..2200u64 {
            let span=500+match seed {
                0=>0, 1=>j, 2=>2200-j, 3=>if j==2047 { 1_000_000 } else { 0 },
                _=>(j*239+seed*13+j*j*33)%(seed*4),
            };
            let end=prev+span;
            trace.note(1_000_000,prev+4,prev+5,end,true);
            if j<2048 { costs.push((j as usize,span)); }
            prev=end;
            if [0,1,31,62,63,64,68,122,1023,2046,2047,2048,2199].contains(&j) {
                let mut sorted=costs.clone();
                sorted.sort_by_key(|&(_,cost)|std::cmp::Reverse(cost));
                let mut wanted:Vec<_>=sorted.iter().take(64).map(|v|v.0).collect();
                wanted.sort();
                let (ids,n)=trace.longest(j+1);
                assert_eq!(&ids[..n],wanted.as_slice());
                assert_eq!(n,64.min(costs.len()));
                assert_eq!(trace.longest(0).1,0);
                cases+=1;
            }
        }
        assert!(trace.row(2048).is_none());
        assert_eq!(trace.slow.load(Relaxed),2200);
        assert_eq!(trace.invalid.load(Relaxed),0);
    }
    assert_eq!(cases,91);
    println!("IRQ_RETAIN cases={cases} capacity=2048 report=64");
}

#[test]
fn released_camera_has_one_real_closing_interval() {
    use slide_page::SERVO_NS;
    let arm=4_000_000_000;
    let end=arm+SERVO_NS;
    let outside=arm+1801*PERIOD;
    assert_eq!(arm+1800*PERIOD,end-600);
    let mut cases=0;
    for mask in 0..64 {
        let b=|bit:u32|mask & (1i32<<bit)==0;
        let input=[if b(0) {arm} else {0}, if b(1) {end} else {end-1}, u64::from(b(2)),u64::from(b(3))];
        for good in [true,false] {
            for stamp in [0,arm,end-601,end-600,end-599,end-301,end-300,end-101,end-100,end-1,end,end+1,outside-1,outside,u64::MAX] {
                assert_eq!(closing_capture(input,stamp,b(4),b(5),good),
                    mask==0 && good && (end..outside).contains(&stamp));
                cases+=1;
            }
        }
    }
    assert_eq!(cases,1920);
    assert!(!closing_capture([1,0,1,1],1,true,true,true));
    assert!(!closing_capture([u64::MAX-10,u64::MAX,1,1],5,true,true,true));
    assert!(closing_capture([u64::MAX-SERVO_NS,u64::MAX,1,1],u64::MAX,true,true,true));
    println!("REAL_CLOSE gates={cases} limits=3");
}

#[test]
fn bounded_ai_poll_stops_on_notification_or_revocation() {
    for n in 1..=4097 {
        let (mut probes,mut leases)=(0,0);
        let groups=wait_notification(||{probes+=1; probes==n},||{leases+=1;true});
        assert_eq!(probes,n.min(4096));
        assert_eq!(groups,(probes+511)/512);
        assert_eq!(leases,(n-1)/512);
    }
    for stop in 1..=8 {
        let (mut probes,mut leases)=(0,0);
        let groups=wait_notification(||{probes+=1;false},||{leases+=1;leases!=stop});
        assert_eq!((groups,probes,leases),(stop,stop*512,stop));
    }
    println!("AI_IDLE notifications=4097 revocations=8");
}

#[test]
fn irq_trace_preserves_first_rows_over_capacity_and_rejects_backwards_time() {
    let trace=TimerTrace::new();
    let hz=2_000_000_001;
    let mut prev=1;
    trace.note(hz,1,1,prev,false);
    trace.note(hz,2,3,1_000_001,false);
    prev=1_000_001;
    assert_eq!(trace.row(0),None);
    let mut wanted=Vec::new();
    for n in 0..129u64 {
        let start=prev+20;
        let eoi=start+n;
        let end=prev+1_000_001+n;
        trace.note(hz,start,eoi,end,n%2==1);
        wanted.push([n+3,prev,start,eoi,end,n%2]);
        prev=end;
        for (i,&row) in wanted.iter().take(64).enumerate() {
            assert_eq!(trace.row(i),Some(row));
        }
        assert!(trace.row(wanted.len()).is_none());
    }
    assert_eq!(trace.count.load(Relaxed),131);
    assert_eq!(trace.slow.load(Relaxed),129);
    assert_eq!(trace.invalid.load(Relaxed),0);
    assert_eq!(trace.row(usize::MAX),None);
    for (rate,a,b,c) in [(hz,0,1,2),(hz,prev-1,prev,prev),(hz,prev+4,prev+2,prev+3),
                          (hz,prev,prev+2,prev+1),(0,prev,prev,prev)] {
        trace.invalid.store(0,Relaxed);
        trace.note(rate,a,b,c,true);
        assert_eq!(trace.invalid.load(Relaxed),1);
        assert_eq!(trace.count.load(Relaxed),131);
        assert_eq!(trace.slow.load(Relaxed),129);
    }
    let first=TimerTrace::new();
    first.note(1_000_000,9,509,509,false);
    assert_eq!(first.row(0),Some([1,9,9,509,509,0]));
    println!("IRQ_PHASE rows=64 observed=129 rejected=5");
}

#[test]
fn wait_only_after_a_successful_exposure_and_away_from_the_next_boundary() {
    let arm = 230_301_010;
    assert_eq!(PERIOD, 33_333_333);
    let mut cases = 0;
    for seq in 1..=2130 {
        let start = arm + (seq - 1) * PERIOD;
        let next = start + PERIOD;
        for at in [start, start + PERIOD/2, next-10_000_001, next-10_000_000, next-1] {
            for observed in [seq-1, seq, seq+1] {
                for published in [0, seq, seq+1] {
                    for lab in [false, true] {
                        let should_rest = lab && observed == seq && published == seq && at+10_000_000 < next;
                        let actual = camera_wait_ticks(lab, arm, at, observed, published);
                        assert_eq!(actual, if should_rest { 8 } else { 1 });
                        cases += 1;
                    }
                }
            }
        }
    }
    assert_eq!(cases, 191_700);
    assert_eq!(camera_wait_ticks(true, 0, 0, 1, 1), 1);
    assert_eq!(camera_wait_ticks(true, 7, 6, 1, 1), 1);
    assert_eq!(camera_wait_ticks(true, 1, u64::MAX, u64::MAX, u64::MAX), 1);
    assert_eq!(camera_wait_ticks(true, u64::MAX, u64::MAX, 0, 0), 1);
    println!("WIRE_EXPOSURE windows=2130 cases={cases}");
}

#[test]
fn read_only_supervisor_budget_is_exclusive_and_bounded() {
    let mut total=0;
    for cpu in [0usize,1,2,3,4,usize::MAX] {
        for workers in [0u32,4,12,u32::MAX] {
            for rt in [0u32,1,2,u32::MAX] {
                for arm in [0u32,1,2] {
                    for owner in [0u32,1,8,u32::MAX] {
                        for hz in [0u64,99_999_999,100_000_000,1_000_000_000,2_666_666_667,
                                   10_000_000_000,10_000_000_001,u64::MAX] {
                            let ok=(cpu,workers,rt,arm)==(0,12,2,1) && owner<u32::MAX
                                && hz>=100_000_000 && hz<=10_000_000_000;
                            let expected=if ok { (hz as u128*20/1_000_000) as u64 } else { 0 };
                            assert_eq!(lab_bsp_budget(cpu,workers,rt,arm,owner,hz),expected);
                            total+=1;
                        }
                    }
                }
            }
        }
    }
    assert_eq!(total,9216);
    assert!(!lab_bsp_poll(0,9,256,|| panic!(),|| panic!()));
    for (tick_at,delta,want_ticks,want_reads) in [
        (1,0u64,1,1), (4,0,4,4), (257,0,256,257), (257,20,1,2),
        (257,19,2,3), (257,1,20,21), (257,u64::MAX,1,2), (20,1,20,20),
    ] {
        let (mut n,mut m)=(0,0);
        assert!(lab_bsp_poll(20,9,256,|| { n+=1; if n>=tick_at {10} else {9} },|| {
            let t=400u64.wrapping_add(delta.wrapping_mul(m));
            m+=1;
            t
        }));
        assert_eq!((n,m),(want_ticks,want_reads));
    }
    println!("BSP_READ gates={} budgets=9",total);
}

#[test]
fn idle_is_exclusive_to_supervised_live_worker_aps() {
    let mut checks = 0;
    for cpu in [0usize, 1, 2, 3, 4, usize::MAX] {
        for flags in [0x2, 0x202] {
            for mask in 0..16 {
                for rt in 0..16 {
                    for scheduling in [false, true] {
                        for timer in [false, true] {
                            for ticks in [0, 1] {
                                let want = (2..=3).contains(&cpu) && flags == 2
                                    && (mask, rt) == (12, 2) && scheduling && timer && ticks == 1;
                                assert_eq!(lab_idle_allowed(cpu, flags, mask, rt, scheduling, timer, ticks), want);
                                checks += 1;
                            }
                        }
                    }
                }
            }
        }
    }
    assert_eq!(checks, 24_576);
    assert!(!lab_idle_allowed(2, 0, 12 | (1 << 31), 2, true, true, 1));
    for a in 8..=12 {
        for b in 13..=17 {
            assert_eq!(lab_ticks_advanced([10, 15], [a, b]), a >= 11 && b >= 16);
        }
    }
    assert!(!lab_ticks_advanced([u64::MAX, 12], [0, 13]));
    println!("WIRE_IDLE checks={checks} supervision=26");
}

#[test]
fn first_dispatch_is_charged_to_its_own_worker() {
    let group = 27 * MS;
    let cutoff = group + 3_000 * MS;
    let mut avoided = 0;
    for lane in 0..3 {
        let want = 2_u32 << lane;
        for load_ms in [0, 25, 250, 999, 1000, 1001, 1490, 2200, 2999] {
            let born = group + load_ms * MS;
            for wait_ns in [0, 1, 5 * MS, 999 * MS, 1000 * MS, 1000 * MS + 1, 2200 * MS] {
                let now = born + wait_ns;
                // Earlier logic took one second from the start of all loads.
                let old_fault = now > cutoff.saturating_sub(2_000 * MS);
                let revised = affinity_fault(0, want, false, born, now);
                assert_eq!(revised, wait_ns > 1_000 * MS);
                if old_fault && !revised && now < cutoff {
                    avoided += 1;
                }
                for mask in 0..16 {
                    for armed in [false, true] {
                        let reject = affinity_fault(mask, want, armed, born, now);
                        let should_wait = !armed && mask == 0 && wait_ns <= 1000 * MS;
                        assert_eq!(reject, mask != want && !should_wait);
                    }
                }
            }
        }
        assert!(affinity_fault(0, want, false, 0, 0));
        assert!(affinity_fault(0, want, false, group, group - 1));
        assert!(!affinity_fault(0, want, false, u64::MAX-1, u64::MAX));
        assert!(affinity_fault(u32::MAX, want, false, group, group));
    }
    assert!(avoided > 0);
    println!("WIRE_AFFINITY checks=6048 early_revocations_prevented={avoided}");
}

#[path = "revision-f/source/user/shared/vision_policy.rs"]
pub mod vision_policy;
#[path = "revision-f/source/user/shared/vision_wire.rs"]
pub mod vision_wire;

use std::sync::atomic::{fence, AtomicU64, Ordering::{Relaxed, Release}};
use vision_policy::{Gate, INVALID, OPEN};
use vision_wire::{Camera, Prediction, Reading, ResultPage, PERIOD, PIXELS};

const ARM: u64 = 1_000_000_000;

#[repr(C, align(4096))]
struct Ram([AtomicU64; 2048]);

impl Ram {
    fn zeroed() -> Self {
        Self(core::array::from_fn(|_| AtomicU64::new(0)))
    }

    fn camera(&self) -> &Camera {
        // Aligned atomic RAM, initialized to zero with one camera writer.
        unsafe { Camera::mapped(self.0.as_ptr() as usize, core::mem::size_of::<Self>()).unwrap() }
    }

    fn result(&self) -> &ResultPage {
        // The camera and result are always in separate allocations.
        unsafe { ResultPage::mapped(self.0.as_ptr() as usize, 4096).unwrap() }
    }
}

fn expose(camera: &Camera, seq: u64) -> [u64; 12] {
    let ns = ARM + PERIOD * seq;
    let reading = Reading {
        id: camera.publish(seq, ns, &[0; PIXELS]).unwrap(),
        start: ns + 1,
        end: ns + 2,
        pred: Prediction { score: 100, ..Prediction::default() },
    };
    let mut words = [0; 12];
    words[..8].copy_from_slice(&reading.words());
    words[8] = seq;
    words
}

#[test]
fn interrupted_single_slot_is_rejected_without_moving() {
    // Force a reader between the writer's odd stamp and its commit at
    // every word boundary. This is the old Page<12> layout, including
    // the exact reader, vision policy and journal reason.
    let mut holds = 0;
    for cut in 0..=12 {
        let image = Ram::zeroed();
        let memory = Ram::zeroed();
        let camera = image.camera();
        // The unmodified single-slot type is the retained negative control.
        let page = unsafe {
            slide_page::Page::<12>::mapped(memory.0.as_ptr() as usize, 4096).unwrap()
        };
        let mut gate = Gate::new(ARM);
        for seq in 1..=3 {
            let words = expose(camera, seq);
            page.publish(&words);
            assert!(gate.check(page.read(), camera, words[4]));
        }
        assert_eq!(gate.cap, OPEN);
        let next = expose(camera, 4);
        assert_eq!(memory.0[0].load(Relaxed), 6);
        memory.0[0].store(7, Relaxed);
        fence(Release);
        for i in 0..cut {
            memory.0[i+1].store(next[i], Relaxed);
        }
        let during = page.read();
        assert!(during.is_none());
        assert!(gate.check(during, camera, next[4]+1));
        assert_eq!((gate.cap, gate.reason, gate.frames), (0, INVALID, 3));
        holds += 1;
        for i in cut..12 {
            memory.0[i+1].store(next[i], Relaxed);
        }
        memory.0[0].store(8, Release);
        assert_eq!(page.read(), Some(next));
    }
    assert_eq!(holds, 13);
    println!("WIRE_LEGACY interrupted={holds} invalid={holds} unsafe_releases=0");
}

#[test]
fn either_bank_can_stop_at_every_word_without_tearing_the_committed_result() {
    use vision_policy::LOST;
    use vision_wire::{BLIND, TTL};
    assert_eq!(core::mem::size_of::<ResultPage>(), 320);
    let mut cuts = 0;
    for seq in [3, 4] {
        for cut in 0..=12 {
            let image = Ram::zeroed();
            let memory = Ram::zeroed();
            let camera = image.camera();
            let page = memory.result();
            let mut gate = Gate::new(ARM);
            let mut expiry = Gate::new(ARM);
            assert_eq!(page.read(), None);
            for n in 1..=seq {
                let w = expose(camera, n);
                page.publish(&w);
                assert!(gate.check(page.read(), camera, w[4]));
                assert!(expiry.check(page.read(), camera, w[4]));
                for _ in 0..8 {
                    assert!(!gate.check(page.read(), camera, w[4]+1));
                }
                assert_eq!(gate.cap, if n < 3 { 0 } else { OPEN });
            }
            let last = page.read().unwrap();
            let mut w = expose(camera, seq + 1);
            w[5] = BLIND;
            w[7] = 0;
            // Repr(C): the publication occupies the first cache line.
            // Each Page<12> has one revision, 12 words and alignment padding.
            let index = 8 + (1 - (seq as usize & 1)) * 16;
            let bank = &memory.0[index..index+13];
            let rev = bank[0].load(Relaxed);
            assert_eq!(memory.0[0].load(Relaxed), seq);
            assert_eq!(rev & 1, 0);
            assert_eq!(bank[1].load(Relaxed), seq-1);
            bank[0].store(rev + 1, Relaxed);
            fence(Release);
            for i in 0..cut {
                bank[i+1].store(w[i], Relaxed);
            }
            assert_eq!(page.read(), Some(last));
            assert!(!gate.check(page.read(), camera, w[4]));
            assert_eq!((gate.frames, gate.cap), (seq, OPEN));
            // A stopped producer cannot extend the last exposure by even
            // one nanosecond, including when the next bank is fully written.
            assert!(!expiry.check(page.read(), camera, last[1] + TTL - 1));
            assert!(expiry.check(page.read(), camera, last[1] + TTL));
            assert_eq!((expiry.cap, expiry.reason), (0, vision_policy::STALE));
            for i in cut..12 {
                bank[i+1].store(w[i], Relaxed);
            }
            bank[0].store(rev+2, Release);
            assert_eq!(page.read(), Some(last));
            memory.0[0].store(seq+1, Release);
            assert_eq!(page.read(), Some(w));
            assert!(gate.check(page.read(), camera, w[4]+1));
            assert_eq!((gate.cap, gate.reason), (0, LOST));
            cuts += 1;
        }
    }
    assert_eq!(cuts, 26);
    println!("WIRE_BANK interruptions={cuts} premature_reads=0 expiry_holds={cuts} blind_holds={cuts}");
}

#[test]
fn no_fallback_from_bad_commits_and_no_renewal_at_wrap() {
    let image = Ram::zeroed();
    let memory = Ram::zeroed();
    let camera = image.camera();
    let page = memory.result();
    let mut gate = Gate::new(ARM);
    let p = memory.0.as_ptr() as usize;
    // No dereference for these rejected views of the test allocation.
    unsafe {
        assert!(ResultPage::mapped(0,4096).is_none());
        assert!(ResultPage::mapped(p+1,4096).is_none());
        assert!(ResultPage::mapped(p,319).is_none());
        assert!(ResultPage::mapped(p,usize::MAX).is_none());
    }
    for n in 1..=3 {
        let w = expose(camera,n);
        page.publish(&w);
        assert!(gate.check(page.read(),camera,w[4]));
    }
    assert_eq!(gate.cap,OPEN);
    let old = page.read().unwrap();
    let mut bad = expose(camera,4);
    bad[5] = u64::MAX;
    page.publish(&bad);
    assert_eq!(page.read(),Some(bad));
    assert!(gate.check(page.read(),camera,bad[4]));
    assert_eq!((gate.cap,gate.reason),(0,INVALID));
    memory.0[8].store(11,Release);
    assert_eq!(page.read(),None);
    memory.0[0].store(u64::MAX,Release);
    page.publish(&bad);
    assert_eq!(memory.0[0].load(Relaxed),u64::MAX);
    assert_eq!(page.read(),Some(old));
    assert!(!gate.check(page.read(),camera,bad[4]+1));
    assert_eq!(gate.cap,0);
    println!("WIRE_BAD refused_mappings=4 corrupt_hold=1 unreadable=1 exhaustion=1");
}

#[test]
fn new_result_is_coherent_under_three_independent_readers() {
    fn pattern(i: u64) -> [u64; 12] {
        core::array::from_fn(|k| i.rotate_left(k as u32 * 3) ^ (k as u64 * 12345))
    }
    let mem = Ram::zeroed();
    let bus = mem.result();
    let barrier = std::sync::Barrier::new(4);
    bus.publish(&pattern(1));
    std::thread::scope(|scope| {
        for _ in 0..3 {
            scope.spawn(|| {
                let mut last = 1;
                let mut good = true;
                for group in 0..=1 {
                    barrier.wait();
                    for _ in 0..30_000 {
                        if let Some(row) = bus.read() {
                            good &= row[0] >= last && row == pattern(row[0]);
                            last = row[0];
                        }
                    }
                    barrier.wait();
                    let target = (group+1)*30_000+1;
                    good &= bus.read() == Some(pattern(target));
                    barrier.wait();
                }
                assert!(good);
            });
        }
        for group in 0..=1 {
            barrier.wait();
            for n in 2..=30_001 {
                bus.publish(&pattern(n+group*30_000));
            }
            barrier.wait();
            barrier.wait();
        }
    });
    assert_eq!(bus.read(),Some(pattern(60_001)));
    println!("WIRE_SHARED writers=1 readers=3 updates=60000 probes=180000 torn=0");
}

#[test]
fn wait_rank_retains_the_sixteen_longest_even_with_ties() {
    let mut slots = [0u64; 16];
    let mut reference = vec![0u64; 16];
    for i in 0u64..1024 {
        let dt = (i * 263) % 239;
        if let Some(j) = lab_wait_rank(&slots, dt) { slots[j] = dt; }
        reference.push(dt);
        reference.sort_unstable_by(|a, b| b.cmp(a));
        reference.truncate(16);
        let mut snap = slots;
        snap.sort_unstable_by(|a, b| b.cmp(a));
        assert_eq!(&snap[..], reference.as_slice());
    }
    assert_eq!(lab_wait_rank(&[u64::MAX; 16], u64::MAX), None);
    println!("WIRE_RANK cases=1024");
}

#[test]
fn both_loading_workers_must_make_forward_progress() {
    let values = [0u32, 1, 2, 1<<30, 1<<31, u32::MAX - 1, u32::MAX];
    let mut cases = 0;
    for a in values {
        for b in values {
            for c in values {
                for d in values {
                    let diff = |old: u32, new: u32| (new as i64 - old as i64).rem_euclid(1i64 << 32);
                    let x = diff(a, c);
                    let y = diff(b, d);
                    let expected = ((1..1i64<<31).contains(&x) && (1..1i64<<31).contains(&y))
                        .then_some([x as u32, y as u32]);
                    assert_eq!(lab_loaded([a, b], [c, d]), expected);
                    cases += 1;
                }
            }
        }
    }
    println!("WIRE_LOAD cases={cases}");
}

#[test]
fn only_a_lone_early_controller_may_keep_running() {
    let mut cases = 0;
    let mut kept = 0;
    for mask in 0..512 {
        for (start, now, fresh) in [(0,0,true), (10,17,true), (10,18,false), (10,59,false),
                (10,60,false), (u64::MAX, 0, false), (10,9,false), (u64::MAX-1,u64::MAX,true)] {
            let flip = |bit: u32| (mask as u32 & (1u32 << bit)) != 0;
            let keep = lab_keep_running(if flip(0) { 2 } else { 1 },
                if flip(1) { 0 } else { 2 }, if flip(2) { 3 } else { 2 },
                if flip(3) { 0 } else { 1 }, if flip(4) { u16::MAX } else { 1 },
                !flip(5),flip(6),flip(7),flip(8),start,now);
            assert_eq!(keep, mask == 0 && fresh);
            cases += 1;
            kept += usize::from(keep);
        }
    }
    assert_eq!((cases, kept), (4096, 3));
    println!("WIRE_RETURN cases={cases} kept={kept}");
}

#[test]
fn phase_record_is_independent_of_every_camera_receipt() {
    use vision_wire::{Journal, RECEIPTS, WIDTH};
    let mem = Ram::zeroed();
    let at = mem.0.as_ptr() as usize;
    let size = core::mem::size_of::<Journal>();
    assert_eq!(size, 3200);
    assert_eq!(RECEIPTS, 16);
    // Fresh, aligned atomic RAM and only this test publishes.
    let journal = unsafe { Journal::mapped(at, 4096) }.unwrap();
    assert!(unsafe { Journal::mapped(at, size-1) }.is_none());
    assert!(unsafe { Journal::mapped(at+1, 4096) }.is_none());
    assert_eq!(journal.peak_delay(), None);
    for seq in 1u64..=2048 {
        journal.push(&[seq; WIDTH]);
        let prev = journal.peak_delay();
        if seq>1 { assert_eq!(prev, Some([seq-1; 7])); }
        journal.note_delay(&[seq; 7]);
        assert_eq!(journal.peak_delay(), Some([seq; 7]));
        assert_eq!(journal.total(), seq);
        for old in seq.saturating_sub(15).max(1)..=seq {
            assert_eq!(journal.get(old), Some([old; WIDTH]));
        }
        if seq>16 { assert_eq!(journal.get(seq - 16), None); }
    }
    assert!(mem.0[size/8..].iter().all(|w| w.load(core::sync::atomic::Ordering::Relaxed) == 0));
    println!("WIRE_PHASE journal=16 writes=2048 bytes={size}");
}

#[test]
fn post_transfer_only_continues_one_partial_vision_reply() {
    use onboard_wire::{PresentFeed, PresentTail, MAX_FRAME};
    let mut packet: [u8; MAX_FRAME + 16] = core::array::from_fn(|i| i as u8);
    packet[..4].copy_from_slice(b"A24!");
    let mut cases = 0;
    let mut blocked = 0;
    for n in (112..=MAX_FRAME).step_by(16) {
        for pos in (16..n).step_by(16) {
            for allowance in 0..=4 {
                let mut tail = PresentTail::new();
                let mut marks = PresentFeed::new();
                marks.activate(true, 1);
                marks.presented(15, 10, 11, 2);
                let mut off = pos;
                let mut seen = Vec::from(&packet[..pos]);
                let mut calls = 0;
                let done = tail.drain(true, &packet[..n], &mut off, |block| {
                    calls += 1;
                    assert_eq!(block.len(), 16);
                    if calls > allowance {
                        return false;
                    }
                    seen.extend_from_slice(block);
                    true
                });
                let left = (n - pos) / 16;
                let sent = left.min(allowance);
                let busy = allowance < left.min(4);
                assert_eq!(calls, sent + usize::from(busy));
                assert_eq!(off, pos + sent * 16);
                assert_eq!(seen, packet[..off]);
                assert_eq!(done, off == n);
                assert_eq!((tail.turns, tail.blocks, tail.completions, tail.busy),
                           (1, sent as u32, done as u32, busy as u32));
                assert_eq!(marks.counts(), [0, 0, 1]);
                let mut deliveries = usize::from(done);
                for _ in 0..4 {
                    deliveries += usize::from(marks.flush(16, &packet[..n], &mut off, |b| {
                        seen.extend_from_slice(b); true
                    }));
                }
                assert_eq!(deliveries, 1);
                assert_eq!(off, n);
                assert_eq!(&seen[..n], &packet[..n]);
                assert_eq!(&seen[n..n+4], b"P19!");
                assert_eq!(seen.len(), n + 16);
                assert_eq!(marks.counts(), [1, 0, 0]);
                assert!(!tail.drain(true, &packet[..n], &mut off, |_| panic!("repeat")));
                cases += 1;
                blocked += usize::from(busy);
            }
        }
    }
    let mut refused = 0;
    let mut inactive = PresentTail::new();
    for enabled in [false, true] {
        for prefix in [b"A18!", b"P19!", b"A24!"] {
            packet[..4].copy_from_slice(prefix);
            for n in 0..=packet.len() {
                for pos in [0, 15, 16, 17, 32, n, n+1, usize::MAX] {
                    if enabled && prefix == b"A24!" && (112..=208).contains(&n)
                        && n % 16 == 0 && (pos == 16 || pos == 32)
                    { continue; }
                    let mut off = pos;
                    assert!(!inactive.drain(enabled, &packet[..n], &mut off, |_| panic!("unauthorized")));
                    assert_eq!(off, pos);
                    refused += 1;
                }
            }
        }
    }
    assert_eq!(inactive.turns, 0);
    assert_eq!((cases, blocked, refused), (315, 210, 10786));
    println!("WIRE_DRAIN cases={cases} busy={blocked} refused={refused}");
}

#[test]
fn model_idle_saves_turns_only_inside_the_consumed_grid_window() {
    assert_eq!(slide_page::PERIOD, 4_000_000);
    assert_eq!(core::mem::size_of::<slide_page::ModelStats>(), 256);
    let mut cases = 0;
    for arm in [1u64, 6_007_123_456, u64::MAX - 16_000_000] {
        for slot in 0..3 {
            let base = arm + slot * 4_000_000;
            for from in 0..=40 {
                for to in 0..=41 {
                    let seen = base + from * 100_000;
                    let now = base + to * 100_000;
                    for lab in [false, true] {
                        let mut expected = 1;
                        let next = arm as u128 + (1 + (seen as u128 - arm as u128) / 4_000_000) * 4_000_000;
                        if lab && seen <= now {
                            for steps in 2..=6 {
                                if now as u128 + steps * 200_000 + 2_000_000 <= next {
                                    expected = steps as u64;
                                }
                            }
                        }
                        assert_eq!(model_wait_ticks(lab, arm, seen, now), expected);
                        cases += 1;
                    }
                }
            }
        }
    }
    assert_eq!(model_wait_ticks(true, 0, 0, 0), 1);
    assert_eq!(model_wait_ticks(true, 99, 98, 99), 1);
    assert_eq!(model_wait_ticks(true, 99, 99, 98), 1);
    assert_eq!(model_wait_ticks(true, u64::MAX - 1, u64::MAX - 1, u64::MAX), 1);
    assert_eq!(model_wait_ticks(true, 1, 1, 1_600_001), 2);
    assert_eq!(model_wait_ticks(true, 1, 1, 1_600_002), 1);
    assert_eq!(model_wait_ticks(true, 1, 1, 4_000_001), 1);
    assert_eq!(model_wait_ticks(true, 1, 1, 1), 6);
    assert_eq!(cases, 30_996);
    println!("WIRE_MODEL_WAIT cases={cases} boundaries=8");
}

#[test]
fn counter_hint_only_postpones_probes_with_room_and_an_iteration_limit() {
    let mut rates = 0;
    for stamp in [0u64, 1, 7, 20_000, 999_999_999, 1_000_000_000, 4_545_008_765,
                  72_000_000_000, u64::MAX - 1, u64::MAX] {
        for raw in [0u64, 1, 99_999_999, 100_000_000, 2_000_000_000, 10_000_000_000,
                    182_750_002_316, u64::MAX] {
            let freq = poll_ratio(raw, stamp);
            let ticks = u128::from(raw) * 1_000_000_000;
            let interval = u128::from(stamp) + 1;
            if stamp == 0 || ticks < 100_000_000 * interval || ticks >= 10_000_000_001 * interval {
                assert_eq!(freq, 0);
            } else {
                assert!(u128::from(freq) * interval <= ticks);
                assert!(ticks < u128::from(freq + 1) * interval);
            }
            rates += 1;
        }
    }
    let mut windows = 0;
    let mut probes = 0;
    for hz in [0u64, 1, 99_999_999, 100_000_000, 1_999_999_993, 2_403_778_889,
               10_000_000_000, 10_000_000_001, u64::MAX] {
        for left in [0u64, 59_999, 60_000, 60_001, 80_000, 187_999, 188_000, 188_001,
                     4_000_000, u64::MAX] {
            let cycles = poll_wait_cycles(hz, left);
            let room = if hz < 100_000_000 || hz > 10_000_000_000 || left <= 60_000 {
                0
            } else if left > 188_000 { 128_000 } else { left - 60_000 };
            let raw = room as u128 * hz as u128;
            assert!(cycles as u128 * 1_000_000_000 <= raw);
            assert!(raw < (cycles as u128 + 1) * 1_000_000_000);
            windows += 1;
            for start in [0, 700u64, u64::MAX - 1, u64::MAX] {
                for count in [1, 127, 128, u64::MAX] {
                    for now in [start, start.wrapping_sub(1), start.wrapping_add(cycles.saturating_sub(1)),
                                start.wrapping_add(cycles), start.wrapping_add(cycles + 1)] {
                        let delta = now as i128 - start as i128;
                        assert_eq!(poll_again(start, now, cycles, count),
                                   (0..cycles as i128).contains(&delta) && count <= 127);
                        probes += 1;
                    }
                }
            }
        }
    }
    assert_eq!((rates, windows, probes), (80, 90, 7200));
    let mem = Ram::zeroed();
    // A fresh page, no other writers and no alias with a live report.
    let j = unsafe { vision_wire::Journal::mapped(mem.0.as_ptr() as usize, 4096) }.unwrap();
    assert_eq!(j.poll_snapshot(), None);
    for seq in 1u64..=2048 {
        let counters = [2_000_000_000, seq * 3, seq * 2, seq * 5, seq / 16];
        j.push_observed(&[seq; vision_wire::WIDTH], counters);
        assert_eq!(j.poll_snapshot().unwrap()[1..], counters);
        assert_eq!(j.total(), seq);
        assert_eq!(j.get(seq), Some([seq; vision_wire::WIDTH]));
        if seq > 16 { assert_eq!(j.get(seq - 16), None); }
    }
    println!("WIRE_BUDGET rates=80 windows=90 probes=7200 snapshots=2048");
}

#[test]
fn resident_wait_is_only_for_a_calibrated_virtual_camera_lease() {
    let mut cases = 0;
    let mut resident = 0;
    let mut preserved = 0;
    for flags in 0..16 {
        let vision = flags & 1 != 0;
        let lab = flags & 2 != 0;
        let retry = flags & 4 != 0;
        let slack = flags & 8 != 0;
        for (hz, usable) in [
            (0u64, false), (99_999_999, false), (100_000_000, true),
            (2_500_000_000, true), (10_000_000_000, true),
            (10_000_000_001, false), (u64::MAX, false),
        ] {
            let park = controller_can_sleep(vision, lab, hz, retry, slack);
            if (flags & 3) == 3 && usable {
                assert!(!park);
                resident += 1;
            } else {
                assert_eq!(park, (flags & 12) == 12);
                preserved += 1;
            }
            cases += 1;
        }
    }
    assert_eq!((cases, preserved, resident), (112, 100, 12));
    println!("WIRE_RESIDENT cases=112 preserved=100 active=12");
}

#[path = "revision-f/source/kernel/src/sched_model.rs"]
pub mod sched_model;

#[test]
fn isolated_irq_result_matches_full_scheduler() {
    use sched_model::{SchedClass::*,ThreadState::Running,PreemptBlock::SliceLeft};
    let mut admitted=0;
    for class in [BestEffort,Normal,Rt] {
        for mask in 0u32..256 {
            let b=|bit:u32| mask & (1u32<<bit)!=0;
            let ok=lab_irq_admit(if b(0){0}else{3}, !b(1), class,
                if b(2){3}else{2}, if b(3){0}else{1}, if b(4){2}else{1},
                b(5), if b(6){1}else{u16::MAX},b(7));
            assert_eq!(ok,mask==0 && class==Rt);
            admitted+=usize::from(ok);
        }
    }
    let mut skips=0;
    for mask in 0u32..256 {
        let b=|bit:u32| mask & (1u32<<bit)!=0;
        let ok=lab_irq_skip(if b(0){1}else{3},if b(1){0}else{3},if b(2){3}else{1},
            !b(3),b(4),if b(5){0}else{1},if b(6){8}else{12},if b(7){0}else{2});
        assert_eq!(ok,mask==0);
        skips+=usize::from(ok);
    }
    assert!(!lab_irq_skip(0,0,1,true,false,1,12,2));
    assert!(!lab_irq_skip(u32::MAX,u16::MAX,1,true,false,1,12,2));
    assert_eq!((admitted,skips),(1,1));
    let mut cases=0;
    for start in [0,17,u64::MAX-32,u64::MAX] {
        for age in 0..=255 {
            let now=start.wrapping_add(age);
            for other in [None,Some(Normal),Some(BestEffort)] {
                let urgent=sched_model::class_preempt_needed(Rt,other);
                let decision=sched_model::preemption_decision_with_class(
                    false,true,3,Some(Running),start,now,urgent);
                assert!(!urgent);
                match decision {
                    Err(SliceLeft)=>assert!(age<sched_model::SLICE_TICKS),
                    Ok(())=>{
                        assert!(age>=sched_model::SLICE_TICKS);
                        assert!(!sched_model::switch_worthwhile_for_class(Rt,other,false));
                        assert!(sched_model::switch_worthwhile_for_class(Rt,other,true));
                        assert!(sched_model::switch_worthwhile_for_class(Rt,Some(Rt),false));
                    }
                    _=>panic!("unexpected ordinary scheduler state"),
                }
                cases+=1;
            }
        }
    }
    assert_eq!(cases,3072);
    println!("WIRE_SOLO admission=768 context=258 scheduler={cases}");
}

#[test]
fn invalidation_is_idempotent_and_cannot_rearm() {
    use core::sync::atomic::Ordering::SeqCst;
    for old in [0,1,7,65535,u32::MAX] {
        LAB_IRQ_OWNER.store(old,SeqCst);
        lab_irq_revoke();
        lab_irq_revoke();
        assert_eq!(LAB_IRQ_OWNER.load(SeqCst),if old==u32::MAX{u32::MAX}else{0});
    }
    // In-flight renewals and revocations both lose to teardown.
    for old in [0,3] {
        LAB_IRQ_OWNER.store(old,SeqCst);
        LAB_IRQ_OWNER.swap(u32::MAX,SeqCst);
        let new=if old==0{3}else{0};
        assert_eq!(LAB_IRQ_OWNER.compare_exchange(old,new,SeqCst,SeqCst),Err(u32::MAX));
    }
    println!("WIRE_SOLO_REVOKE states=5 teardown=2");
}

// This module uses the unmodified production encoder and backlog. Construct
// expected packets byte by byte in their own buffer and compare the whole log.
#[test]
fn trace_batch_is_lossless_and_never_grows() {
    let mut b=TraceBatch::reserve().unwrap();
    let address=b.storage.as_ptr();
    let capacity=b.storage.capacity();
    let mut oracle=Vec::new();
    let mut signal=Vec::new();
    for seq in 1..=901u64 {
        for (kind,len) in [(b'C',5usize),(b'R',23),(b'P',5)] {
            let mut row:Vec<u64>=(0..len).map(|i|seq.wrapping_mul(!0u64).rotate_left(i as u32)).collect();
            row[0]=seq;
            row[1]=seq*33_333_333;
            if let Some(marker)=b.push(kind,&row) { signal.push((kind,marker)); }
            let mut one=b"EYE1".to_vec();
            one.extend([kind,len as u8]);
            for item in row { one.extend(item.to_le_bytes()); }
            one.extend(robot_packet::crc(&one).to_le_bytes());
            oracle.extend(one);
            if seq == 301 && kind == b'P' {
                assert_eq!(&b.summary()[..4], &[903,86688,0,120]);
            }
        }
    }
    assert_eq!(signal,vec![(b'C',[120,120*33_333_333])]);
    assert_eq!(b.bytes(),oracle);
    assert_eq!(b.storage.as_ptr(),address);
    assert_eq!(b.storage.capacity(),capacity);
    let mut sum=0u64;
    for octet in &oracle {
        let rotated=(sum<<7)|(sum>>57);
        sum=((rotated as u128)*257+u128::from(*octet)) as u64;
    }
    assert_eq!(b.summary(),[2703,259488,0,120,sum]);
    println!("WIRE_BATCH rows=2703 bytes=259488 marker=120");
}

#[test]
fn trace_batch_refuses_damage_without_partial_writes() {
    for (tag,n) in [(b'X',1),(b'R',24),(b'P',0),(b'C',4),(b'R',22),(b'P',6)] {
        let mut b=TraceBatch::reserve().unwrap();
        assert!(b.push(b'C', &[119;5]).is_none());
        let before=b.bytes().to_vec();
        assert!(b.push(tag,&vec![8;n]).is_none());
        assert!(b.push(b'C', &[121;5]).is_none());
        assert_eq!(&b.summary()[..4],&[1,48,2,0]);
        assert_eq!(b.bytes(),before);
    }
    let mut b=TraceBatch::reserve().unwrap();
    b.storage.truncate(240);
    assert!(b.push(b'R', &[9;23]).is_none());
    assert_eq!(b.push(b'C', &[122;5]),Some([122,122]));
    let prefix=b.bytes().to_vec();
    assert!(b.push(b'P', &[123;5]).is_none());
    assert_eq!(&b.summary()[..4],&[2,240,1,122]);
    assert_eq!(b.bytes(),prefix);
    for size in 0..192 {
        let mut short=vec![0xa5;size];
        assert!(encode_trace(b'R',&[0;23],&mut short).is_none());
        assert_eq!(short,vec![0xa5;size]);
    }
    let mut guard=[19;255];
    assert!(encode_trace(b'R',&[0;24],&mut guard).is_none());
    assert_eq!(guard,[19;255]);
    println!("WIRE_BATCH_REFUSAL shapes=6 short=192 full=1 oversized=1");
}

#[test]
fn retired_load_costs_use_only_complete_monotonic_stamps() {
    let mut checked = 0;
    for first in [1u64, 1_000_000_001, 1<<63, u64::MAX-13] {
        for mask in 1u32..8192 {
            let mut row = [first; 14];
            let mut expected = [0u64; 13];
            for i in 0..13 {
                expected[i] = u64::from((mask>>i)&1);
                row[i+1] = row[i] + expected[i];
            }
            assert_eq!(load_parts(&row),Some(expected));
            assert_eq!(expected.iter().sum::<u64>(),row[13]-row[0]);
            checked += 1;
        }
    }
    assert_eq!(checked,32764);
    assert_eq!(load_parts(&[1;14]),None);
    let good:[u64;14]=std::array::from_fn(|i| 10+i as u64*2);
    for i in 0..14 {
        let mut row=good;
        row[i]=0;
        assert_eq!(load_parts(&row),None);
    }
    for i in 1..14 {
        let mut row=good;
        row[i]=row[i-1]-1;
        assert_eq!(load_parts(&row),None);
    }
    println!("LOAD_PARTS monotonic=32764 missing=14 reverse=13 flat=1");
}

#[test]
fn distant_probes_preserve_every_lease_visit_and_short_wait() {
    let mut trials = 0;
    for rate in [0u64, 99_999_999, 100_000_000, 2_699_998_371,
                 10_000_000_000, 10_000_000_001, u64::MAX] {
        let good = (100_000_000..=10_000_000_000).contains(&rate);
        for remaining in [0, 255_999, 256_000, 256_001, u64::MAX] {
            assert_eq!(distant_hint(remaining, rate), good && remaining >= 256_000);
        }
        for groups in 0..=128u64 {
            for us in [0u128, 1, 7, 8, 16, 31, 32, 47, 48, 63, 64, 96, 128] {
                let middle = (u128::from(rate) * us / 1_000_000) as u64;
                for left in [middle.saturating_sub(1), middle, middle+1] {
                    let micros = if good { u128::from(left)*1_000_000 / u128::from(rate) } else { 0 };
                    for far in [true, false] {
                        let width = if far && good {
                            match micros { 0..=7=>1, 8..=15=>2, 16..=31=>4, 32..=63=>8, _=>16 }
                        } else {
                            match micros { 0..=47=>1, 48..=95=>2, _=>4 }
                        };
                        let want = (groups+width).min(128);
                        assert_eq!(next_hint_group(far,groups,left,rate), want);
                        trials+=1;
                    }
                }
            }
        }
    }
    assert_eq!(trials, 70_434);
    assert_eq!(next_hint_group(true,u64::MAX,u64::MAX,100_000_000),128);
    let mut totals = [0;2];
    for far in [false,true] {
        for cut in 0..=2048 {
            let (mut seen, mut groups, mut reads) = (0,0,0);
            let mut probe=next_hint_group(far,0,128000,1_000_000_000);
            'hint: loop {
                for _ in 0..16 {
                    if seen==cut { break 'hint; }
                    seen+=1;
                }
                groups+=1;
                if groups<probe { continue; }
                reads+=1;
                let stamp=groups*1000;
                if !poll_again(0,stamp,128000,groups) { break; }
                probe=next_hint_group(far,groups,128000-stamp,1_000_000_000);
            }
            assert_eq!(seen,cut);
            assert!(groups<=128 && reads<=groups);
            if cut==2048 {
                assert_eq!(groups,128);
                totals[usize::from(far)]=reads;
            }
        }
    }
    assert!(totals[1]*2 < totals[0]);
    println!("HINT_GROUP boundaries={trials} revocations=4098 max_groups=128");
}

#[test]
fn exact_read_indices_when_replacing_one_of_several_minima() {
    use slide_page::{ReadPeaks, ServoLog, READ_PEAKS, SERVO_COUNT, SERVO_PAGES};
    // Measured nanosecond costs. In particular, tick 42 replaces a
    // higher index with a value tied with tick 35 at the lower index.
    let first:[u64;46]=[43169,2270146,2748,1702,213111,40781,52817,43230,26433,2389,2549,3634,2430,3116,2509,3395,2250,2220,2459,2250,2051,1902,3136,3017,2220,2211,3117,3335,2907,3226,3774,3127,3245,2977,3246,3504,3036,3345,3176,2957,3375,3246,2180,2330,2300,5227];
    #[derive(Clone)]
    #[repr(C,align(4096))]
    struct Block([u8;4096]);
    let mut pages=vec![Block([0;4096]);SERVO_PAGES as usize];
    // SAFETY: fresh aligned zeroed backing for a single test writer.
    let log=unsafe {ServoLog::mapped(pages.as_mut_ptr() as usize,pages.len()*4096)}.unwrap();
    let mut actual=ReadPeaks::default();
    let mut by_slot:Vec<(u64,usize,u64)>=Vec::new();
    let mut changed=0;
    for i in 0..SERVO_COUNT {
        let tick=i as u64+1;
        let wake=10_000_000+tick*5_000_000;
        let cost=first.get(i).copied().unwrap_or_else(||20_000+tick/7);
        let stamp=tick*20_000_000;
        let marks=[stamp,stamp+1,stamp+2,stamp+3];
        actual.note(log,tick,wake,wake+cost,marks).unwrap();
        // Tuple ordering chooses the lowest index among tied lengths.
        if i<READ_PEAKS {
            by_slot.push((cost,i,tick));
        } else {
            let (floor,slot,_)=*by_slot.iter().min().unwrap();
            if cost>floor { by_slot[slot]=(cost,slot,tick); changed+=1; }
        }
        for &(v,j,n) in &by_slot {
            let row=log.peak(j).unwrap();
            assert_eq!((row[0],row[2]-row[1]),(n,v));
            assert_eq!(row[3],n*20_000_000);
        }
        if tick==46 {
            assert_eq!(log.peak(3).unwrap()[0],46);
            assert_eq!(log.peak(13).unwrap()[0],42);
        }
    }
    assert!(changed>9000);
    assert_eq!(log.hint_totals(),None);
    actual.note_wait(true,128,20);
    actual.note_wait(false,32,18);
    actual.note_wait(true,48,6);
    assert_eq!(log.hint_totals(),None);
    actual.seal(log);
    assert_eq!(log.reads(),Some(60000));
    assert_eq!(log.hint_totals(),Some([2,176,26,1,32,18]));
    println!("READ_EXACT samples=60000 prefix=46 tie=3,13");
}

#[test]
fn calibrated_servo_wait_never_passes_the_next_required_clock_check() {
    let mut checked=0;
    for rate in [0,99_999_999,100_000_000,2_699_998_371,10_000_000_000,10_000_000_001,u64::MAX] {
        for left in (0..=200_000u64).chain([1_000_000,u64::MAX-60_000,u64::MAX]) {
            let bounds=if (100_000_000..=10_000_000_000).contains(&rate) { left.min(128000) } else {0};
            let want=u128::from(bounds)*u128::from(rate)/1_000_000_000;
            assert_eq!(servo_wait_cycles(rate,left) as u128,want);
            checked+=1;
        }
    }
    assert_eq!(checked,1_400_028);
    println!("SERVO_HINT limits=1400028 cap_ns=128000");
}

#[test]
fn virtual_counter_batching_is_bounded_and_rechecks_the_tail() {
    let rates=[0,99_999_999,100_000_000,2_699_998_371,10_000_000_000,10_000_000_001,u64::MAX];
    let mut cases=0;
    for hz in rates {
        for group in 0..=128u64 {
            for us in [0u64,1,47,48,49,95,96,97,128] {
                let center=(u128::from(hz)*u128::from(us)/1_000_000) as u64;
                for left in [center.saturating_sub(1),center,center+1,u64::MAX] {
                    let valid=(100_000_000..=10_000_000_000).contains(&hz);
                    let quota=if valid {u128::from(left)*1_000_000/u128::from(hz)} else {0};
                    let step=match quota {0..=47=>1,48..=95=>2,_=>4};
                    assert_eq!(servo_probe_group(group,left,hz),(group+step).min(128));
                    cases+=1;
                }
            }
        }
    }
    assert_eq!(cases,32_508);
    assert_eq!(servo_probe_group(u64::MAX,u64::MAX,1_000_000_000),128);
    // One 1 us simulated group per turn with an independent lease visit
    // before every load. Revoking at any load must preclude later loads.
    for revoked in 0..=2048 {
        let mut groups=0;
        let mut probe=servo_probe_group(0,128_000,1_000_000_000);
        let mut visits=0;
        let mut reads=0;
        'scan: loop {
            for _ in 0..16 {
                if visits==revoked { break 'scan; }
                visits+=1;
            }
            groups+=1;
            if groups<probe { continue; }
            reads+=1;
            let t=groups*1000;
            if !poll_again(0,t,128_000,groups) { break; }
            probe=servo_probe_group(groups,128_000-t,1_000_000_000);
        }
        assert_eq!(visits,revoked);
        assert!(groups<=128 && reads<=groups);
        if revoked==2048 { assert_eq!(groups,128); assert!(reads<85); }
    }
    println!("COUNTER_BUDGET boundaries=32508 revocations=2049 max_groups=128");
}

#[test]
fn slow_reads_preserve_the_old_grant_and_each_release() {
    use slide_page::{ReadPeaks, ServoLog, READ_PEAKS, SERVO_COUNT, SERVO_PAGES};
    #[derive(Clone)]
    #[repr(C,align(4096))]
    struct Aligned([u8;4096]);
    assert_eq!(SERVO_PAGES,939);
    let mut storage=vec![Aligned([0;4096]);SERVO_PAGES as usize];
    let len=storage.len()*4096;
    let base=storage.as_mut_ptr() as usize;
    let end=core::mem::size_of::<ServoLog>()%4096;
    assert_eq!(end,3136);
    storage[0].0.fill(0xab);
    storage.last_mut().unwrap().0[end..].fill(0xcd);
    // Neither invalid extent may produce a reference.
    unsafe {
        assert!(ServoLog::mapped(base+1,len).is_none());
        assert!(ServoLog::mapped(base,len-1).is_none());
        assert!(ServoLog::mapped(base,len+1).is_none());
        assert!(ServoLog::mapped(0,len).is_none());
        assert!(ServoLog::mapped(usize::MAX&!4095,len).is_none());
    }
    {
        // SAFETY: allocated aligned zeroed atomic backing with no other access.
        let log=unsafe {ServoLog::mapped(base,len)}.unwrap();
        assert_eq!(log.reads(),None);
        assert_eq!(log.peak(0),None);
        assert!(log.output(0).is_none() && log.output(60_001).is_none());
        let mut top=ReadPeaks::default();
        let mut want=Vec::new();
        for tick in 1..=SERVO_COUNT as u64 {
            let wake=10_000_000+tick*2_000_000;
            let cost=match tick {
                1..=32=>0,
                1000..=1040=>900_000, // equal and a partially displaced tie
                3072|4096|8192|10_000|30_000|60_000=>1_261_212,
                _=>(tick*7919)%890_003,
            };
            let now=wake+cost;
            let k=tick*6_000_000;
            let row=log.output(tick).unwrap();
            let mut data=[0;15];
            data[..3].copy_from_slice(&[tick,wake,now]);
            ServoLog::put(row,tick,&data).unwrap();
            top.note(log,tick,wake,now,[k,k+2,k+9,k+cost+10]).unwrap();
            assert_eq!(log.row(tick as usize-1),Some(data));
            want.push(cost);
        }
        assert!(top.note(log,10_001,1,1,[1;4]).is_none());
        assert!(top.note(log,60_001,1,1,[1;4]).is_none());
        assert_eq!(log.reads(),None);
        top.seal(log);
        assert_eq!(log.reads(),Some(SERVO_COUNT as u64));
        let mut actual=Vec::new();
        let mut seq=std::collections::BTreeSet::new();
        for i in 0..READ_PEAKS {
            let [tick,wake,now,a,b,c,d]=log.peak(i).unwrap();
            assert_eq!(&log.row(tick as usize-1).unwrap()[..3],&[tick,wake,now]);
            assert!(seq.insert(tick));
            assert_eq!((a,b-a,c-b,d-c),(tick*6_000_000,2,7,now-wake+1));
            actual.push(now-wake);
        }
        assert_eq!(log.peak(READ_PEAKS),None);
        actual.sort_unstable();
        want.sort_unstable();
        assert_eq!(actual,&want[SERVO_COUNT-READ_PEAKS..]);
        assert!(seq.contains(&10_000) && seq.contains(&30_000) && seq.contains(&60_000));
        assert!(log.row(SERVO_COUNT).is_none());
    }
    assert_eq!(storage[0].0,[0xab;4096]);
    assert!(storage.last().unwrap().0[end..].iter().all(|v|*v==0xcd));
    println!("READ_PEAKS windows=60000 kept=16 pages=939 mapping_rejections=5");
}

#[test]
fn invalid_samples_leave_a_visible_gap_without_overwriting_valid_data() {
    use slide_page::{ReadPeaks, ServoLog, SERVO_PAGES};
    #[derive(Clone)]
    #[repr(C,align(4096))]
    struct Frame([u8;4096]);
    let mut memory=vec![Frame([0;4096]);SERVO_PAGES as usize];
    let base=memory.as_mut_ptr() as usize;
    // SAFETY: exact aligned, contiguous zeroed backing, sole writer.
    let log=unsafe {ServoLog::mapped(base,memory.len()*4096)}.unwrap();
    let mut top=ReadPeaks::default();
    assert_eq!(top.note(log,1,12,34,[10;4]),Some(()));
    let original=log.peak(0);
    for (tick,wake,now,marks) in [
        (0,13,34,[1;4]),(1,13,34,[1;4]),(3,13,34,[1;4]),
        (2,0,12,[1;4]),(2,14,13,[1;4]),(2,14,14,[0,1,2,3]),
        (2,13,14,[4,3,4,5]),(2,13,14,[3,4,3,5]),(2,13,14,[2,3,4,3]),
    ] {
        assert_eq!(top.note(log,tick,wake,now,marks),None);
        assert_eq!(log.peak(0),original);
        assert_eq!(log.peak(1),None);
    }
    top.seal(log);
    assert_eq!(log.reads(),Some(1));
    assert_eq!(original,Some([1,12,34,10,10,10,10]));
    assert_eq!(memory[0].0,[0;4096]);
    println!("READ_PEAK_REFUSALS rejected=9 sealed=1");
}

#[test]
fn reserve_checks_every_delayed_wake_and_preserves_ordinary_advice_errors() {
    let mut calls=0u64;
    for late in 0..=1_000_000u64 {
        let due=59_000_008;
        let wake=due+late;
        let remaining=1_000_000-late;
        let reserve=reserve_due(wake,due);
        assert_eq!(reserve,remaining<=250_000);
        let sample=optional_advice(reserve,||{calls+=1; Ok::<_,u8>(Some(wake))});
        assert_eq!(sample,Ok(if remaining<=250_000 { None } else { Some(wake) }));
    }
    assert_eq!(calls,750_000);
    assert!(reserve_due(0,1));
    assert!(reserve_due(u64::MAX,0));
    assert!(reserve_due(u64::MAX,u64::MAX-750_000));
    assert!(!reserve_due(u64::MAX,u64::MAX-749_999));
    assert!(!reserve_due(u64::MAX,u64::MAX));
    assert!(reserve_due(3_997_810_170,3_997_000_000));
    assert_eq!(optional_advice::<u64,u8>(false,||Err(31)),Err(31));
    assert_eq!(optional_advice::<u64,u8>(false,||Ok(None)),Ok(None));
    assert_eq!(optional_advice::<u64,u8>(true,||panic!("advice read on reserve")),Ok(None));
    let mut flags_cases=0;
    for value in 0..=15 {
        for v in [i64::MIN,-48,0,48,i64::MAX] {
            for hold in [false,true] {
                let expected=match (value,v,hold) {
                    (1|3,0,true)=>Some(value+4),
                    (1|3,0,false)|(0|2,_,false)=>Some(value),
                    _=>None,
                };
                assert_eq!(diagnostic_flags(value,v,hold),expected);
                flags_cases+=1;
            }
        }
    }
    assert_eq!(flags_cases,160);
    println!("ADVICE_RESERVE wakes=1000001 ordinary={} flags={} extremes=6",calls,flags_cases);
}

#[path = "revision-f/source/user/shared/slide_control.rs"]
pub mod slide_control;

#[test]
fn isolated_camera_checks_confirmation_duplicate_tighten_bad_provenance() {
    // Include the exact guest self-test, publisher, camera, policy, Rail,
    // CDR and receipt code. Only clock reads are supplied by this fixture.
    for stride in [1, 7, 5000, 99_987, 1_000_000] {
        let normal = core::array::from_fn(|i| ARM + i as u64 * stride);
        assert_eq!(frame_harness::run(normal), (Ok(()), 20));
        let mut stalled = normal;
        stalled[0] = 0;
        assert_eq!(frame_harness::run(stalled), (Err(68), 1));
        stalled = normal;
        stalled[3] = normal[2] - 1;
        assert_eq!(frame_harness::run(stalled), (Err(70), 4));
        stalled = normal;
        stalled[4] = normal[3] - 1;
        assert_eq!(frame_harness::run(stalled), (Err(51), 5));
        stalled = normal;
        stalled[5] = normal[4] - 1;
        assert_eq!(frame_harness::run(stalled), (Err(72), 6));
        // At exact expiry the duplicate may not keep the original alive.
        stalled = normal;
        for i in 7..20 {
            stalled[i] = normal[1] + vision_wire::TTL + (i - 7) as u64;
        }
        assert_eq!(frame_harness::run(stalled), (Err(72), 10));
        stalled = normal;
        stalled[10] = normal[9] - 1;
        assert_eq!(frame_harness::run(stalled), (Err(68), 11));
    }
    println!("FIRST_FRAME rehearsal=5 rejected=30 live_grants=0 real_sdk=true");
}

#[test]
fn readback_rehearsal_requires_no_grants_and_never_borrows_mission_time() {
    for _ in 0..16 { assert_eq!(slide_page::rehearse_timing(),Some(())); }
    let mut cases=0;
    for margin in [4*MS,12*MS] {
        for (arm,now) in [(0,0),(20*MS,0),(20*MS,1),(20*MS,20*MS-margin),
                (20*MS,20*MS-margin+1),(20*MS,20*MS),(20*MS,20*MS+1),
                (u64::MAX,u64::MAX-margin),(1,u64::MAX)] {
            let expected=now!=0 && (arm as i128 - now as i128)>=margin as i128;
            assert_eq!(has_lead(arm,now,margin),expected);
            cases+=1;
        }
    }
    println!("REHEARSAL banks=16 lead_cases={} live_writes=0",cases);
}

#[test]
fn release_probes_are_disjoint_and_keep_exact_ties() {
    use slide_page::{PollLog, PollRank, ServoLog, POLL_PEAKS, SERVO_COUNT, SERVO_PAGES};
    use core::mem::size_of;
    #[repr(C, align(4096))]
    #[derive(Clone)]
    struct Block([u8; 4096]);
    let mut pages=vec![Block([0;4096]); SERVO_PAGES as usize+2];
    let base=pages.as_mut_ptr() as usize+4096;
    let len=SERVO_PAGES as usize*4096;
    let split=4096+size_of::<ServoLog>();
    assert_eq!((split,len-split,size_of::<PollLog>(),POLL_PEAKS),(3845184,960,960,7));
    pages[0].0.fill(0x77);
    pages.last_mut().unwrap().0.fill(0xbb);
    pages[1].0.fill(0x11);
    pages[SERVO_PAGES as usize].0[..split%4096].fill(0x55);
    for (addr,n) in [(base,len-1),(base,len+1),(base+1,len),(0,len),(usize::MAX&!4095,len)] {
        assert!(unsafe {PollLog::mapped(addr,n)}.is_none());
    }
    {
        // SAFETY: first and last guard pages are outside the claimed
        // region. Only the zero-initialized suffix is accessed as PollLog.
        let log=unsafe {PollLog::mapped(base,len)}.unwrap();
        assert_eq!(log as *const PollLog as usize,base+split);
        assert_eq!(log.count(),None);
        assert!(log.row(0).is_none() && log.row(7).is_none());
        let mut rank=PollRank::default();
        let mut expected=Vec::<[u64;15]>::new();
        for tick in 1..=SERVO_COUNT as u64 {
            let due=tick*4_000_000;
            let late=match tick {
                1..=14=>0,
                2000..=2021=>880_000,
                3001|5001|9999|10_000|30_000|60_000=>2_300_000,
                _=>tick*11113%800_000,
            };
            let start=tick*10_000_000;
            let prev=if tick==1 { 0 } else { start-1024 };
            let mut row=[tick,due,due+late,prev,start,2,start,due-100,start+8,
                         start+32,start+55,23,24,31,late+100];
            if tick%11==0 {
                row[5..14].copy_from_slice(&[1,0,0,0,start,start+12,12,0,12]);
            }
            rank.note(log,row).unwrap();
            if expected.len()<7 { expected.push(row); } else {
                let smallest=expected.iter().map(|p|p[2]-p[1]).min().unwrap();
                if late>smallest {
                    *expected.iter_mut().find(|p|p[2]-p[1]==smallest).unwrap()=row;
                }
            }
        }
        for (i,expected) in expected.into_iter().enumerate() {
            assert_eq!(log.row(i),Some(expected));
        }
        assert_eq!(log.count(),None);
        rank.seal(log);
        assert_eq!(log.count(),Some(60_000));
    }
    assert_eq!(pages[0].0,[0x77;4096]);
    assert_eq!(pages.last().unwrap().0,[0xbb;4096]);
    assert_eq!(pages[1].0,[0x11;4096]);
    assert_eq!(pages[SERVO_PAGES as usize].0[..3136],[0x55;3136]);
    println!("POLL_TRACE windows=60000 retained=7 suffix_bytes=960 guards=4");
}

#[test]
fn invalid_probe_sequences_cannot_seal_a_complete_report() {
    use slide_page::{PollLog, PollRank, SERVO_PAGES};
    #[repr(C,align(4096))]
    #[derive(Clone)]
    struct Block([u8;4096]);
    let mut pages=vec![Block([0;4096]);SERVO_PAGES as usize];
    let log=unsafe { PollLog::mapped(pages.as_mut_ptr() as usize, pages.len()*4096) }.unwrap();
    let mut rank=PollRank::default();
    let row=[1,100,200,0,20,2,20,99,30,50,70,20,20,30,101];
    let cases=[(0,2),(1,0),(2,99),(3,1),(4,0),(5,0),(5,1),(6,31),(7,100),
               (8,51),(9,29),(10,49),(11,19),(12,0),(12,21),(13,19),(13,u64::MAX),
               (14,100),(14,201)];
    for (i,v) in cases {
        let mut bad=row;
        bad[i]=v;
        assert_eq!(rank.note(log,bad),None,"index {i}");
    }
    assert!(log.row(0).is_none());
    rank.note(log,row).unwrap();
    assert_eq!(rank.note(log,row),None);
    rank.seal(log);
    assert_eq!(log.count(),Some(1));
    assert_eq!(log.row(0),Some(row));
    assert!(log.row(1).is_none());
    println!("POLL_REFUSALS invalid={} duplicate=1 sealed=1",cases.len());
}

#[test]
fn actual_flip_indices_are_disjoint_and_bounded() {
    let mut indices=Vec::new();
    for i in 0..65536u32 {
        if matches!(i,2|3) || (i>=4 && (i & (i-1))==0) {
            assert_eq!(milestone(i),Some(indices.len()));
            indices.push(i);
        } else {
            assert_eq!(milestone(i),None);
        }
    }
    for bit in 16..32 {
        let n=1u32<<bit;
        assert_eq!(milestone(n),Some(indices.len()));
        assert_eq!(milestone(n-1),None);
        assert_eq!(milestone(n+1),None);
        indices.push(n);
    }
    assert_eq!(indices.len(),32);
    assert_eq!(milestone(u32::MAX),None);
    println!("FLIP_SLOTS indices=32 small=65536");
}

#[test]
fn publication_receipt_keeps_first_longest_and_refuses_gaps() {
    use slide_page::{PollLog,PollRank,SERVO_PAGES};
    #[repr(C,align(4096))]
    #[derive(Clone)]
    struct Block([u8;4096]);
    let mut pages=vec![Block([0;4096]);SERVO_PAGES as usize];
    let base=pages.as_mut_ptr() as usize;
    let len=pages.len()*4096;
    // SAFETY: this test owns every aligned byte and uses only the suffix.
    let log=unsafe { PollLog::mapped(base,len) }.unwrap();
    let mut rank=PollRank::default();
    assert_eq!(log.delivery(),None);
    for t in 1..=60_000u64 {
        let a=t*1_000_000;
        let last=if t==1 {0} else {a-5};
        let stages=[a+2,a+4,a+4,a+6];
        rank.note(log,[t,a,a,last,a,1,0,0,0,a,a+1,1,0,1,0]).unwrap();
        if t==1 {
            for (tick,now,sent,v) in [(2,1,2,stages),(1,0,1,stages),(1,2,1,stages),
                (1,1,1,[0,1,2,3]),(1,1,2,[2,1,2,3]),(1,1,2,[1,3,2,4]),(1,1,2,[1,2,4,3])] {
                assert_eq!(rank.sent(tick,now,sent,v),None);
            }
        }
        let span=if t==9 || t==10_000 || t==30_000 || t==60_000 { 1_200_000 } else { t-1 };
        rank.sent(t,a,a+span,stages).unwrap();
        assert_eq!(rank.sent(t,a,a+span,stages),None);
        if t==1 {
            rank.seal(log);
            assert_eq!(log.delivery(),Some([1,1,a+2,a+4,a+4,a+6]));
        }
    }
    rank.seal(log);
    assert_eq!(log.delivery(),Some([60_000,9,9_000_002,9_000_004,9_000_004,9_000_006]));
    assert_eq!(log.count(),Some(60_000));
    println!("SEND_AUDIT attempts=60000 invalid=7 first_tie=9");
}

#[test]
fn simulated_camera_only_rests_after_fresh_matching_publication() {
    use CameraRest::*;
    let base=7_000_000_000u64;
    let mut cases=0;
    let mut rests=0;
    for id in 1..=301u64 {
        let end=base+id*PERIOD;
        for left in [PERIOD,PERIOD-1,10_000_001,10_000_000,9_999_999,6_000_000,
                     5_000_001,5_000_000,4_999_999,1,0] {
            let now=end-left;
            for servo in [false,true] {
                for lab in [false,true] {
                    for observed in [id-1,id,id+1] {
                        for done in [id-1,id,id+1] {
                            let want=servo && lab && observed==id && done==id &&
                                     now>=end-10_000_000 && now<end-5_000_000;
                            let (mut leases,mut reads)=(0,0);
                            let state=camera_rest(servo,lab,base,now,observed,done,
                                ||{leases+=1;true},||{reads+=1;observed});
                            if want {
                                assert_eq!((state,leases,reads),(Park(4),1,1));
                                assert_eq!(camera_rest(servo,lab,base,now,id,id,||false,||panic!()),Revoked);
                                for changed in [id-1,id+1] {
                                    assert_eq!(camera_rest(servo,lab,base,now,id,id,||true,||changed),Recheck);
                                }
                                rests+=1;
                            } else {
                                assert_eq!((state,leases,reads),(Existing,0,0));
                            }
                            cases+=1;
                        }
                    }
                }
            }
        }
    }
    for (arm,now,observed) in [(0,PERIOD-7_000_000,1),(9,8,1),(1,u64::MAX,u64::MAX),
                                (u64::MAX,u64::MAX,1),(1,PERIOD-7_000_000,0)] {
        assert_eq!(camera_rest(true,true,arm,now,observed,observed,||panic!(),||panic!()),Existing);
    }
    let arm=u64::MAX-(PERIOD-7_000_000);
    assert_eq!(camera_rest(true,true,arm,u64::MAX,1,1,||true,||1),Park(4));
    assert_eq!((cases,rests),(119196,1204));
    println!("CAMERA_REST cases=119196 eligible=1204 revoked=1204 changed=2408 endpoints=6");
}

#[test]
fn fresh_camera_reads_are_bounded_and_recheck_the_lease() {
    use CameraIdle::*;
    let end=100+PERIOD;
    let at=end-10_000_000;
    for (servo,lab,arm,now,id,done) in [
        (false,true,100,at,1,1),(true,false,100,at,1,1),(true,true,0,at,1,1),
        (true,true,100,99,1,1),(true,true,100,at,0,0),(true,true,100,at,1,0),
        (true,true,100,at-1,1,1)] {
        assert_eq!(tail_wait(servo,lab,arm,now,id,done,||panic!(),||panic!()),Sleep);
    }
    for boundary in 1..=2048 {
        let (mut polls,mut checks)=(0,0);
        let r=tail_wait(true,true,100,at,1,1,|| {
            polls+=1;
            if polls==boundary { 2 } else { 1 }
        },||{checks+=1;true});
        assert_eq!((r,polls,checks),(Retry,boundary,1+(boundary-1)/256));
    }
    for revocation in 1..=8 {
        let (mut polls,mut checks)=(0,0);
        let r=tail_wait(true,true,100,end-1,1,1,||{polls+=1;1},
                        ||{checks+=1;checks!=revocation});
        assert_eq!((r,polls,checks),(Revoked,(revocation-1)*256,revocation));
    }
    let mut polls=0;
    assert_eq!(tail_wait(true,true,100,end,1,1,||{polls+=1;1},||true),Retry);
    assert_eq!(polls,2048);
    assert_eq!(tail_wait(true,true,100,end,1,1,||0,||true),Retry);
    println!("CAMERA_EDGE changing=2048 revoked=8 guards=7 cap=2048");
}

#[test]
fn wire_report_agrees_with_bitwise_reference_and_retained_history() {
    use slide_page::{History,cdr_check};
    fn bitwise(bytes:&[u8])->u16 {
        let mut check=0xffffu16;
        for &byte in bytes {
            check^=u16::from(byte)<<8;
            for _ in 0..8 {
                let feedback=if check&0x8000!=0 { 0x1021 } else { 0 };
                check=(check<<1)^feedback;
            }
        }
        check
    }
    assert_eq!(cdr_check(&[]),0xffff);
    for n in 0..=u16::MAX {
        let bytes=n.to_be_bytes();
        assert_eq!(cdr_check(&bytes),bitwise(&bytes));
    }
    #[repr(C,align(4096))]
    struct Bank([u8;4096]);
    let mut a=Bank([0;4096]);
    let mut b=Bank([0;4096]);
    // SAFETY: test-owned zeroed distinct banks, never moved after mapping.
    let one=unsafe { History::mapped(a.0.as_mut_ptr() as usize,4096) }.unwrap();
    let two=unsafe { History::mapped(b.0.as_mut_ptr() as usize,4096) }.unwrap();
    for t in 1..=10_000u64 {
        let now=t*1_000_000+t%100;
        let position=20_000+(t*673%460_001);
        let speed=(t%321) as i64-160;
        let wire=slide_cdr::encode(now,position,speed).unwrap();
        let check=one.record_cdr(t,now,position,speed,&wire);
        two.record(t,now,position,speed,&wire);
        assert_eq!(check,bitwise(&wire));
        assert_eq!(one.sample(t),Some([t,now,position,speed as u64,u64::from(check)]));
        for earlier in [0,47,48,95,96,143] {
            if t>earlier {
                assert_eq!(one.retained(t-earlier),two.retained(t-earlier));
            }
        }
    }
    println!("WIRE_REUSE words=65536 histories=10000");
}

#[test]
fn preflight_fast_polling_preserves_the_full_eligibility_window() {
    // At 200 ns per poll the old global loop was gone after 800 ms.
    let start = 123_456_789;
    let deadline = start + 3000 * MS;
    let mut original = PreflightPoll::new(start, false);
    let mut timed = PreflightPoll::new(start, true);
    let mut turns = 0;
    let mut first = None;
    let mut last = None;
    for i in 0..=15_000_000_u64 {
        let at = start + i * 200;
        let due = i % 5000 == 0;
        if i <= 4_000_000 {
            assert_eq!(original.poll(at), (i < 4_000_000).then_some(due));
        }
        assert_eq!(timed.poll(at), Some(due));
        if due && stage_open(1, true, true, deadline, at) {
            turns += 1;
            first.get_or_insert(at);
            last = Some(at);
        }
    }
    assert_eq!(turns, 1000);
    assert_eq!(first, Some(start + 2000 * MS));
    assert_eq!(last, Some(deadline - MS));
    assert_eq!(timed.poll(start + 4000 * MS - 1), Some(true));
    assert_eq!(timed.poll(start + 4000 * MS), None);
    println!("FAST_PREFLIGHT probes=15000001 old_stop_ms=800 arm_ms=2000 turns=1000");
}

#[test]
fn preflight_stalls_regression_and_overflow_stay_bounded() {
    let start = 29 * MS;
    for frozen in [true, false] {
        let mut wait = PreflightPoll::new(start, true);
        for i in 0..4_000_000_u64 {
            // Even a clock advancing by one ns every four reads never
            // reaches the next service in this interval.
            let at = start + if frozen { 0 } else { i / 4 };
            assert_eq!(wait.poll(at), Some(i == 0));
        }
        assert_eq!(wait.poll(start + MS), None);
    }
    let mut wait = PreflightPoll::new(start, true);
    assert_eq!(wait.poll(start), Some(true));
    assert_eq!(wait.poll(start + MS - 1), Some(false));
    assert_eq!(wait.poll(start + MS - 2), None);
    assert_eq!(PreflightPoll::new(0, true).poll(1), None);
    assert_eq!(PreflightPoll::new(1, true).poll(0), None);
    let mut edge = PreflightPoll::new(u64::MAX - 2, true);
    assert_eq!(edge.poll(u64::MAX - 2), Some(true));
    assert_eq!(edge.poll(u64::MAX - 1), Some(false));
    assert_eq!(edge.poll(u64::MAX), None);
    let mut drift = PreflightPoll::new(start, true);
    assert_eq!(drift.poll(start), Some(true));
    let jump = start + 1500 * MS + 3;
    assert_eq!(drift.poll(jump), Some(true));
    assert_eq!(drift.poll(jump), Some(false));
    assert_eq!(drift.poll(jump + MS - 1), Some(false));
    assert_eq!(drift.poll(jump + MS), Some(true));
    assert_eq!(drift.poll(start + 4000 * MS + 1), None);
    println!("PREFLIGHT_STALL frozen=1 slow=1 backward=1 invalid=2 overflow=1 no_catchup=1");
}

#[test]
fn bounded_controller_arm_hint_cannot_substitute_for_a_lease() {
    let now = 10*MS;
    let mut used = 0;
    for end in [None, Some(0), Some(now-1), Some(now), Some(now+865*MS-1),
                Some(now+1040*MS+1), Some(u64::MAX)] {
        assert!(!lead_idle(now, end, &mut used, || panic!()));
    }
    assert!(!lead_idle(0, Some(1000*MS), &mut used, || panic!()));
    assert_eq!(used, 0);
    for left in [865, 1000, 1040] {
        let mut reads = 0;
        assert!(lead_idle(now, Some(now+left*MS), &mut used, || {
            reads += 1; now + reads*10_000
        }));
        assert_eq!(reads, 10);
    }
    let pending = Some(now+1000*MS);
    let mut frozen = 0;
    assert!(!lead_idle(now, pending, &mut used, || { frozen += 1; now }));
    assert_eq!(frozen, 2048);
    let mut back = [now+2, now+1].into_iter();
    assert!(!lead_idle(now, pending, &mut used, || back.next().unwrap()));
    assert!(!lead_idle(now, pending, &mut used, || 0));
    let mut steps = 0;
    assert!(lead_idle(now, pending, &mut used, || { steps += 1; now+steps }));
    assert_eq!(steps, 2048);
    assert_eq!(used, 7);
    for _ in 7..1536 {
        assert!(lead_idle(now, pending, &mut used, || now+100_000));
    }
    assert!(!lead_idle(now, pending, &mut used, || panic!()));
    assert_eq!(used, 1536);
    println!("ARM_GAP groups=1536 reads=2048 retired=true");
}

#[test]
fn startup_tail_leaves_original_camera_and_timing_intact() {
    use vision_wire::{Journal, Startup, WIDTH};
    let mem = Ram::zeroed();
    let p = mem.0.as_ptr() as usize;
    let log = unsafe { Journal::mapped(p,4096) }.unwrap();
    for (at, n) in [(0,4096),(p+1,4096),(p,4095),(p,usize::MAX),(usize::MAX-63,4096)] {
        assert!(unsafe { Startup::mapped(at,n) }.is_none());
    }
    let rec = unsafe { Startup::mapped(p,4096) }.unwrap();
    assert_eq!(rec as *const Startup as usize, p+4032);
    assert_eq!(rec.snapshot(), None);
    log.push_observed(&[17; WIDTH], [2,3,4,5,6]);
    log.note_delay(&[11;7]);
    let before: Vec<_> = mem.0.iter().map(|v|v.load(Relaxed)).collect();
    let record = [1,2,3,4,0,6,1500];
    assert!(rec.seal(&record));
    assert!(!rec.seal(&[7;7]));
    assert_eq!(rec.snapshot(), Some(record));
    for (i,v) in mem.0.iter().enumerate() {
        if !(504..512).contains(&i) { assert_eq!(v.load(Relaxed),before[i]); }
    }
    assert_eq!(log.get(17),Some([17; WIDTH]));
    assert_eq!(log.poll_snapshot(),Some([17,2,3,4,5,6]));
    assert_eq!(log.peak_delay(),Some([11;7]));
    for k in 18..=4096 {
        log.push(&[k; WIDTH]);
        log.note_delay(&[k;7]);
    }
    assert_eq!(rec.snapshot(), Some(record));
    println!("ARM_TAIL offset=4032 span=64 original=3200 peers=4096");
}

mod lease_fixture {
    use super::{slide_page::{Window, MS, SERVO_NS}, Ram};
    use std::{cell::Cell, rc::Rc};
    const SHM_PROT_READ: u64 = 1;
    thread_local! {
        static RAM: Rc<Ram> = Rc::new(Ram::zeroed());
        static NOW: Cell<u64> = const { Cell::new(1) };
        static NAPS: Cell<u64> = const { Cell::new(0) };
    }
    struct Mapping(Rc<Ram>);
    impl Mapping {
        fn map(id:u64, mode:u64) -> Result<Self,()> {
            assert_eq!(mode,SHM_PROT_READ);
            if id == 0 { return Err(()); }
            Ok(Self(RAM.with(Rc::clone)))
        }
        fn base(&self) -> usize { self.0.0.as_ptr() as usize }
        fn mapped_len(&self) -> usize { 4096 }
    }
    mod sys { pub fn clock_ns() -> u64 { super::NOW.with(|v|v.get()) } }
    mod userlib {
        pub fn sleep_ticks(t:u64) {
            assert_eq!(t,1);
            super::NAPS.with(|v|v.set(v.get()+1));
            super::NOW.with(|v|v.set(v.get()+super::MS));
        }
    }
    include!(env!("ARM_LEASE_SOURCE"));
    fn publish(row:[u64;4]) {
        let m=Mapping::map(7,SHM_PROT_READ).unwrap();
        window(&m).unwrap().publish(&row);
    }
    #[test]
    fn live_lease_is_the_only_authority_even_with_a_resident_wait() {
        let arm=100*MS;
        let initial=[0,1000*MS,1,0];
        let armed=[arm,arm+SERVO_NS,1,0];
        let mut count=0;
        let mut ready=0;
        assert_eq!(Lease::open(0,||panic!()).err(),Some(33));
        let x=Lease::open_with_wait(7,||{ready+=1; publish(initial)},|t,limit|{
            assert_eq!((t,limit),(1,Some(initial[1])));
            count+=1;
            publish(armed);
        }).unwrap();
        assert_eq!((count,ready,x.arm,x.end),(1,1,arm,arm+SERVO_NS));
        assert!(x.servo() && x.live(arm));
        publish([arm,arm+SERVO_NS,1,1]);
        assert!(!x.live(arm));
        for bad in [[0,1,1,0],[0,arm,2,0],[0,arm,1,1],[arm,arm,1,0],[arm,arm+7_200_000*MS+1,1,0]] {
            assert_eq!(Lease::open_with_wait(7,||publish(bad),|_,_|panic!()).err(),Some(35));
        }
        let halted=Lease::open_with_wait(7,||publish(initial),|_,_|publish([0,arm,1,1]));
        assert_eq!(halted.err(),Some(35));
        let mut cap=0;
        assert_eq!(Lease::open_with_wait(7,||publish(initial),|_,_|cap+=1).err(),Some(34));
        assert_eq!(cap,20_000);
        assert_eq!(Lease::open_with_wait(7,||publish([0,5000*MS,0,0]),|_,limit|{
            assert_eq!(limit,None);
            NOW.with(|v|v.set(4000*MS+1));
        }).err(),Some(34));
        NOW.with(|v|v.set(1));
        assert_eq!(Lease::open(7,||publish([0,3*MS,0,0])).err(),Some(35));
        assert_eq!(NAPS.with(|v|v.get()),3);
        println!("ARM_LEASE cap=20000 timeout_ms=4000 legacy_ticks=3 invalid=5");
    }
}

#[test]
fn reference_midpoint_encloses_io_without_spending_the_outer_guard() {
    let mut cases = 0;
    for delay in [0,1,345,1800,127777] {
        for on in 1..=16 {
            for off in 1..=32 {
                for tail in [0,1,40000,125000] {
                    let min = 80_000_000;
                    let length=delay+on+min+off+tail;
                    for base in [1,1_000_000,u64::MAX-length] {
                        let pre=base+delay;
                        let post=pre+on;
                        let lo=post+min;
                        let hi=lo+off;
                        let actual=lab_span(base,hi+tail,[pre,post,lo,hi]).unwrap();
                        let sum=(lo as u128-post as u128)+(hi as u128-pre as u128);
                        assert_eq!(actual as u128,sum/2);
                        assert!(min<=actual && actual<=min+on+off);
                        cases+=1;
                    }
                }
            }
        }
    }
    assert_eq!(cases,30720);
    // Exact boundary: 2000 guaranteed cycles and 10 uncertain or external.
    assert_eq!(lab_span(1,2011,[2,4,2004,2008]),Some(2003));
    assert_eq!(lab_span(1,2012,[2,4,2004,2008]),None);
    for top in [0,1,2,3,4,5] {
        for bad in 0..=top {
            let mut a=[1,2,4,2004,2008,2011];
            a[top]=if bad==0 {0} else if top==1 || top==5 {a[bad-1]-1} else {a[bad-1]};
            assert_eq!(lab_span(a[0],a[5],[a[1],a[2],a[3],a[4]]),None);
        }
    }
    assert_eq!(lab_span(1,u64::MAX,[2,4,u64::MAX-1,u64::MAX]),
               Some(u64::MAX-4));
    assert_eq!(lab_span(u64::MAX-2,1,[u64::MAX-1,u64::MAX,0,1]),None);
    println!("CLOCK_SPAN bounds=30720 order=21 overflow=2 guards=2");
}

mod timer_span_trials {
    use super::lab_original_pit as boot_policy;
    mod port {
        use super::super::lab_poll_gap;
        use super::boot_policy::Refusal::*;
        use std::{cell::Cell,sync::atomic::{AtomicU32,Ordering}};
        const PIT_CHANNEL0:u16=0x40;
        const PIT_COMMAND:u16=0x43;
        static PIT_POLLS:AtomicU32=AtomicU32::new(0);
        thread_local! {
            static FEED:Cell<([u8;4],usize)>=const { Cell::new(([0;4],0)) };
            static EDGE:Cell<usize>=const { Cell::new(0) };
            static FROZEN:Cell<bool>=const { Cell::new(false) };
            static READ:Cell<u64>=const { Cell::new(0) };
            static WRITE:Cell<usize>=const { Cell::new(0) };
        }
        fn rdtsc()->u64 { READ.with(|r|{r.set(r.get()+1000);r.get()}) }
        fn lab_stamp()->u64 {
            if FROZEN.with(|r|r.get()) { return 100; }
            let v=[2,4,12,22,32,42,2004,2008,2010,2011];
            EDGE.with(|n|{let j=n.get();n.set(j+1);v.get(j).copied().unwrap_or(2012+j as u64)})
        }
        unsafe fn out8(port:u16,value:u8) {
            WRITE.with(|t|{
                let i=t.get();
                let wb=47727u16.to_le_bytes();
                let expected=[(0x43,0x30),(0x40,wb[0]),(0x40,wb[1])];
                assert_eq!((port,value),expected.get(i).copied().unwrap_or((0x43,0xe2)));
                t.set(i+1);
            });
        }
        unsafe fn in8(port:u16)->u8 {
            assert_eq!(port,0x40);
            FEED.with(|q|{
                let (v,i)=q.get();
                q.set((v,i+1));
                v[i.min(3)]
            })
        }
        include!(env!("LAB_EDGE_WAIT"));
        #[test]
        fn actual_latch_sequence_never_promotes_timeout_or_missing_low() {
            let trial=|vals,frozen| {
                EDGE.with(|k|k.set(0));
                WRITE.with(|k|k.set(0));
                FROZEN.with(|k|k.set(frozen));
                FEED.with(|k|k.set((vals,0)));
                let sample=lab_pit_wait(47727,1_000_000_000,|_,_| true);
                let count=PIT_POLLS.load(Ordering::Relaxed) as usize;
                assert_eq!(WRITE.with(|k|k.get()),3+count);
                assert_eq!(FEED.with(|k|k.get().1),count);
                sample
            };
            assert_eq!(trial([0x70,0x30,0x30,0xb0],false),Ok([2,4,2004,2011]));
            let high=trial([0xb0;4],false).unwrap();
            assert_eq!(super::super::lab_span(1,2014,high),None);
            assert_eq!(trial([0x30,0x30,0x30,0xb0],true),Err(BadCalibration));
            assert_eq!(trial([0x30,0,0x30,0xb0],false),Err(PitZero));
            assert_eq!(trial([0x30,0x31,0x30,0xb0],false),Err(PitBadStatus));
            assert_eq!(trial([0x30;4],false),Err(PitTimeout));
            assert_eq!(PIT_POLLS.load(Ordering::Relaxed),200000);
            println!("CLOCK_PORT cap=200000 valid=1 rejected=5 real_io=0");
        }
    }
}

// The production estimator with synthesized, exactly known tick rates.
// Vary transaction length, position, count rounding and reference error.
#[test]
fn running_counter_interval_encloses_the_original_tick_ratio() {
    let mut n=0;
    for factor in [128u64,521,1000,2763,4000,7391] {
        for uncertainty in 1..=12u64 {
            for bias in 0..=12u64 {
                for phase in [0u64,3,10,53] {
                    let hz=factor*1_193_182;
                    let nominal=hz*(9940+bias*10)/10000;
                    let actual=47_727*factor;
                    let zero=7_000_000_000;
                    let post=zero+factor;
                    let edges=[zero-factor,post,zero+actual-16*factor,zero+actual+16*factor];
                    let mut z=LabPhase::default();
                    let mut first=Vec::new();
                    let mut second=Vec::new();
                    for j in 0..128 {
                        let us=2000+32000*(j/64)+47*(j%64);
                        let before=post+(us*nominal+999999)/1_000_000+phase;
                        let after=before+factor*uncertainty/8;
                        let captured=before+(after-before)*(1+j%11)/12;
                        let value=47727-((captured-zero)/factor) as u16;
                        assert!(z.observe(nominal,post,before,||(before,after,value)));
                        assert_eq!(z.n,j as usize+1);
                        if j<64 {first.push((before,after,value));}
                        else {second.push((before,after,value));}
                    }
                    let [a,b,q,lo,hi,selected]=z.fit(edges).unwrap();
                    let mut sum=[0u64;3];
                    for (x,y) in first.iter().zip(&second) {
                        sum[0]+=y.0-x.1;
                        sum[1]+=y.1-x.0;
                        sum[2]+=u64::from(x.2-y.2);
                    }
                    assert_eq!([a,b,q],sum);
                    assert!(lo<=actual && actual<=hi && lo<=selected && selected<=hi);
                    assert!(selected.abs_diff(actual)*10_000<=actual);
                    assert!(z.observe(nominal,post,edges[2],||panic!("extra latch")));
                    assert_eq!(z.n,128);
                    assert_eq!(z.fit([zero-factor,post,zero+actual+150*factor,zero+actual+151*factor]),None);
                    assert_eq!(z.fit([zero-factor,post,z.last-1,zero+actual+16*factor]),None);
                    n+=1;
                }
            }
        }
    }
    assert_eq!(n,3744);
    println!("PHASE_ORACLE ratios={} observations={} flags=bounded",n,n*128);
}

#[test]
fn malformed_samples_cannot_commit_a_partial_measurement() {
    let mut z=LabPhase::default();
    let early=2_000_001;
    assert!(z.observe(1_000_000_000,1,early-1,||panic!("too early")));
    assert_eq!(z.n,0);
    assert!(!z.observe(1000,9,8,||panic!("reversed")));
    assert!(!z.observe(1_000_000_000,1,early,||(early-1,early+3,40000)));
    for count in [0,47728,u16::MAX] {
        assert!(!z.observe(1_000_000_000,1,early,||(early,early+2,count)));
    }
    assert!(!z.observe(1_000_000_000,1,early,||(early,early,40000)));
    assert_eq!(z.sums,[[0;3];2]);
    assert!(z.observe(1_000_000_000,1,early,||(early,early+2,40000)));
    assert!(!z.observe(1_000_000_000,1,early,||panic!("backwards")));
    let saved=z.sums;
    assert!(!z.observe(1_000_000_000,1,early+50000,||(early+50000,early+50002,40001)));
    assert_eq!(z.sums,saved);
    assert_eq!(z.fit([1,2,42000000,42000001]),None);
    z.sums[0][1]=u64::MAX;
    assert!(!z.observe(1_000_000_000,1,early+50000,||(early+50000,early+50002,39999)));
    assert_eq!(z.n,1);
    assert_eq!(z.sums[0][0],saved[0][0]);
    for n in [0,63,64,127,128,129,usize::MAX] {
        z.n=n;
        assert_eq!(z.fit([0,1,u64::MAX-1,u64::MAX]),None);
        assert_eq!(z.fit([100,100,101,102]),None);
    }
    println!("PHASE_REFUSAL early=true overflow=true reversal=true incomplete=true");
}

mod phase_latch_simulation {
    use std::cell::Cell;
    const PIT_COMMAND:u16=0x43;
    const PIT_CHANNEL0:u16=0x40;
    thread_local! { static STEP:Cell<usize>=const { Cell::new(0) }; }
    fn step()->usize {STEP.with(|s|{let n=s.get();s.set(n+1);n})}
    fn lab_stamp()->u64 {match step(){0=>210,2=>340,_=>panic!("stamp order")}}
    unsafe fn out8(port:u16,cmd:u8){assert_eq!((port,cmd,step()),(0x43,0,1));}
    unsafe fn in8(port:u16)->u8{
        assert_eq!(port,0x40);
        match step(){3=>0x34,4=>0x12,_=>panic!("byte order")}
    }
    include!(env!("LAB_COUNT_CAPTURE"));
    #[test]
    fn stamp_the_latch_and_consume_both_bytes() {
        assert_eq!(lab_count_latch(),(210,340,0x1234));
        assert_eq!(step(),5);
        println!("PHASE_IO exact=5 real_io=0");
    }
}

#[test]
fn continuous_clock_and_neural_buckets() {
    use slide_page::{SERVO_NS, record_second, stimulus};
    assert_eq!(SERVO_NS, 60_000_000_000);
    let mut counts = [0u64; 16];
    for i in 0..1500u64 {
        if (150..=160).contains(&i) { continue; }
        record_second(&mut counts, i / 25).unwrap();
    }
    for (word, &value) in counts.iter().enumerate() {
        let expected = match word {
            8 => 0x19191919190e,
            2..=11 => 0x191919191919,
            _ => 0,
        };
        assert_eq!(value, expected);
    }
    let old = counts;
    for sec in [60,61,u64::MAX] {
        assert_eq!(record_second(&mut counts, sec), None);
        assert_eq!(counts, old);
    }
    for sec in 0..60 {
        let mut v=[0u64;16];
        for _ in 0..255 { record_second(&mut v, sec).unwrap(); }
        let full=v;
        assert_eq!(record_second(&mut v, sec), None);
        assert_eq!(v, full);
    }
    for seq in 0..=1801 {
        assert_eq!(stimulus(seq,false),seq);
        let expected=match seq { 0..=300=>seq,301..=600=>seq-300,601..=900=>seq-600,
            901..=1200=>seq-900,1201..=1500=>seq-1200,1501..=1800=>seq-1500,_=>1 };
        assert_eq!(stimulus(seq,true),expected);
    }
    println!("CONTINUOUS_DESK slots=60000 frames=1800 buckets=60 inferences=1489 overflow=60");
}

#[test]
fn continuous_vision_preserves_the_separate_stall_fixture() {
    let arm = 2_401_000_000u64;
    let begin = arm + 500 * PERIOD;
    let end = arm + 513 * PERIOD;
    let mut stalled = 0;
    for period in 0..=1800 {
        let start = arm + period * PERIOD;
        for at in [start, start + PERIOD/2, start + PERIOD - 1] {
            let original = begin <= at && at < end;
            assert_eq!(vision_fault_pause(false, true, arm, at), original);
            assert!(!vision_fault_pause(true, true, arm, at));
            assert!(!vision_fault_pause(true, false, arm, at));
            assert!(!vision_fault_pause(false, false, arm, at));
            stalled += usize::from(original);
        }
    }
    assert_eq!(stalled, 13 * 3);
    for (epoch, ns) in [(arm, arm - 1), (0, u64::MAX), (u64::MAX, 0),
                        (u64::MAX, u64::MAX)] {
        assert!(!vision_fault_pause(false, true, epoch, ns));
        assert!(!vision_fault_pause(true, true, epoch, ns));
    }
    assert!(vision_fault_pause(false, true, u64::MAX - 500 * PERIOD, u64::MAX));
    assert!(!vision_fault_pause(true, true, u64::MAX - 500 * PERIOD, u64::MAX));
    println!("VISION_SPLIT frames=1801 pauses=13 continuous=0 boundaries=10");
}

// Exercise the extracted refusal and publication path. Only the simulated
// observations are injected, with no privileged register or port accesses.
#[macro_export]
macro_rules! kprintln {
    ($($arg:tt)*) => { $crate::calibration_stages::record(format!($($arg)*)) };
}

mod calibration_stages {
    use std::cell::{Cell, RefCell};
    thread_local! {
        static CUT: Cell<&'static str> = const { Cell::new("") };
        static LOG: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    }
    fn cut(s: &str) -> bool { CUT.with(|c| c.get() == s) }
    pub(crate) fn record(line: String) {
        if line.starts_with("[SERVO] calibration_failure ") {
            LOG.with(|log| log.borrow_mut().push(line));
        }
    }
    mod boot_policy {
        #[derive(Debug, Clone, Copy, Eq, PartialEq)]
        pub enum Refusal { BadCalibration, PitTimeout }
        include!(env!("LAB_FREQ_POLICY"));
    }
    mod register_model {
        use super::{boot_policy::Refusal, cut};
        use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

        const PIT_HZ: u64 = 1_193_182;
        const CAL_WINDOW_TICKS: u16 = 5_966;
        const CAL_LAPIC_START: u32 = 0xFFFF_FF00;
        const LAPIC_LVT_TIMER: u32 = 1;
        const LAPIC_TIMER_DIV: u32 = 2;
        const LAPIC_TIMER_INITCNT: u32 = 3;
        const LAPIC_TIMER_CURCNT: u32 = 4;
        const LVT_MASKED: u32 = 5;
        const TIMER_DIV_BY_1: u32 = 6;
        static BUS_HZ: AtomicU64 = AtomicU64::new(0);
        static TSC_HZ: AtomicU64 = AtomicU64::new(0);
        static CALIBRATED: AtomicBool = AtomicBool::new(false);
        static PIT_POLLS: AtomicU32 = AtomicU32::new(0);
        static READS: AtomicUsize = AtomicUsize::new(0);
        static TRIPLETS: AtomicUsize = AtomicUsize::new(0);

        macro_rules! option_env {
            ("MEOW_OS_M1_LAB_PROFILE") => {{
                if cut("half-ok") || cut("half-counter") { Some("uninterrupted-1800-v1") }
                else if cut("ten-ok") || cut("ten-counter") { Some("uninterrupted-600-v1") }
                else if cut("long-ok") || cut("long-counter") { Some("uninterrupted-300-v1") }
                else if cut("long-profile") { Some("unknown-profile") }
                else { Some("uninterrupted-60-v1") }
            }};
            ("AIOS_B146_SIM_PIT") => {{
                if cut("ordinary") || cut("ordinary-bad") { None }
                else if cut("profile") { Some("unexpected") }
                else { Some("paced-40ms-v2") }
            }};
        }
        fn is_initialized() -> bool { !cut("init") }
        fn lapic_write(_: u32, _: u32) {}
        fn lapic_read(reg: u32) -> u32 {
            assert_eq!(reg, LAPIC_TIMER_CURCNT);
            let index = READS.fetch_add(1, Ordering::SeqCst);
            assert!(index < 4);
            if (index == 0 && cut("reference-expired")) || (index == 2 && cut("window-expired")) {
                0
            } else if (index == 0 && (cut("reference-frequency") || cut("ordinary-bad")))
                || (index == 2 && cut("window-frequency")) {
                CAL_LAPIC_START
            } else {
                CAL_LAPIC_START - if index == 0 { 5_000_000 } else { 40_000_000 }
            }
        }
        static CLOCK: AtomicU64 = AtomicU64::new(1);
        fn rdtsc() -> u64 {
            CLOCK.fetch_add(80_000_000, Ordering::SeqCst)
        }
        fn pit_wait(ticks: u16) -> Result<(), Refusal> {
            assert_eq!(ticks, CAL_WINDOW_TICKS);
            if cut("reference-io") { Err(Refusal::PitTimeout) } else { Ok(()) }
        }
        fn lab_stamp() -> u64 {
            assert!(cut("long-ok") || cut("long-counter") || cut("ten-ok") || cut("ten-counter") || cut("half-ok") || cut("half-counter"));
            CLOCK.fetch_add(1_000_000, Ordering::SeqCst)
        }
        fn lab_count_latch() -> (u64, u64, u16) {
            assert!(cut("long-ok") || cut("long-counter") || cut("ten-ok") || cut("ten-counter") || cut("half-ok") || cut("half-counter"));
            let t = CLOCK.fetch_add(800, Ordering::SeqCst);
            let count = (t * PIT_HZ / 2_000_000_000) as u16;
            (t - 25, t + 25, if cut("long-counter") || cut("ten-counter") || cut("half-counter") { 14 } else { 0u16.wrapping_sub(count) })
        }
        pub(super) fn bounds() {
            use std::cell::Cell;
            // Generate exact rational counter timelines with many modulo
            // crossings, including zero, without using the estimator.
            let run = |hz: u64, prior: u64, phase: u16, width: u64, fault: usize| {
                let index = Cell::new(0usize);
                let cursor = Cell::new(500_000u64);
                let result = lab_extended_rate(prior, || {
                    if index.get() == 129 && fault == 1 { return 0; }
                    let d = if index.get() == 129 && fault == 2 { 100 } else { 33 };
                    cursor.set(cursor.get() + hz * d / 1000);
                    cursor.get()
                }, || {
                    let i = index.get();
                    index.set(i + 1);
                    let t = cursor.get();
                    let k = ((t - 500_000) as u128 * 1_193_182 / hz as u128) as u16;
                    let c = phase.wrapping_sub(k);
                    let row = (t, t + width, c);
                    if i != 129 { return row; }
                    match fault {
                        3 => (t, t, c),
                        4 => (t - 1, t + width, c),
                        5 => (t, t + width, c.wrapping_add(2_000)),
                        6 => (t, t + width, c.wrapping_add(6)),
                        7 => (t, t + hz / 500, c),
                        _ => row,
                    }
                });
                if result.is_some() { assert_eq!(index.get(), 257); }
                result
            };
            for hz in [100_000_000u64, 700_000_003, 2_000_000_000, 4_651_271_973, 10_000_000_000] {
                for prior in [hz, hz + hz / 1000, hz - hz / 1000] {
                    if !(100_000_000..=10_000_000_000).contains(&prior) { continue; }
                    for phase in [0, 1, 32_768, 65_535] {
                        let (ticks, lo, hi, chosen) = run(hz, prior, phase, hz / 20_000_000, 0).unwrap();
                        assert!(lo <= hz && hz <= hi);
                        assert!(ticks > PIT_HZ * 8 && (hi - lo) * 2_000_000 <= lo);
                        assert_eq!(chosen, lo + (hi - lo) / 2);
                    }
                }
            }
            let hz = 2_000_000_000u64;
            for fault in 1..=7 {
                assert!(run(hz, hz, 0, 50, fault).is_none(), "fault {fault}");
            }
            for prior in [0, 99_999_999, hz + hz / 80, 10_000_000_001, u64::MAX] {
                assert!(run(hz, prior, 0, 50, 0).is_none());
            }
            assert!(run(hz, hz, 0, 100_000, 0).is_none());
            assert!(lab_extended_rate(hz, || 100, || (1,100,1)).is_none());
            assert!(lab_extended_rate(hz, || 100, || (u64::MAX - 1, u64::MAX, 0)).is_none());
        }
        #[derive(Default)]
        struct LabPhase { n: usize }
        impl LabPhase {
            fn observe(&mut self, _: u64, _: u64, _: u64, _: impl FnOnce() -> (u64,u64,u16)) -> bool {
                self.n += 1;
                true
            }
            fn fit(&self, _: [u64;4]) -> Option<[u64;6]> {
                if self.n != 128 { return None; }
                let v = if cut("phase-rate") { u64::MAX } else { 80_000_000 };
                Some([1, 2, 3, 4, 5, v])
            }
        }
        fn lab_pit_wait(ticks: u16, hz: u64, mut observe: impl FnMut(u64,u64) -> bool)
            -> Result<[u64;4], Refusal> {
            assert!(ticks == 47_727 && hz > 0);
            let i = READS.load(Ordering::SeqCst);
            if cut("window-io") && i == 2 { return Err(Refusal::PitTimeout); }
            let n = if cut("phase") && i == 2 { 127 } else { 128 };
            for _ in 0..n { assert!(observe(1,2)); }
            let x = 1 + (i as u64 * 2) * 80_000_000;
            Ok([x+1,x+2,x+79_999_999,x+80_000_000])
        }
        fn lab_span(_: u64, _: u64, _: [u64;4]) -> Option<u64> {
            if cut("span") { None }
            else if cut("center-rate") { Some(u64::MAX) }
            else { Some(80_000_000) }
        }
        fn lab_choose_clock(rows: [(u64,u64);3]) -> Option<usize> {
            assert!(rows.iter().all(|&(bus,hz)| bus > 0 && hz > 0));
            let stage = TRIPLETS.fetch_add(1, Ordering::SeqCst);
            if cut(["raw-agreement","center-agreement","phase-agreement"][stage]) {
                None
            } else { Some(1) }
        }
        include!(env!("LAB_CALIBRATION_PATH"));

        pub(super) fn verify(stage: &'static str, expected: Option<(usize,usize)>) {
            use Ordering::SeqCst;
            super::CUT.with(|s| s.set(stage));
            super::LOG.with(|log| log.borrow_mut().clear());
            BUS_HZ.store(1, SeqCst);
            TSC_HZ.store(1, SeqCst);
            CALIBRATED.store(true, SeqCst);
            CLOCK.store(1, SeqCst);
            READS.store(0, SeqCst);
            TRIPLETS.store(0, SeqCst);
            let outcome = timer_calibrate();
            let published = (BUS_HZ.load(SeqCst), TSC_HZ.load(SeqCst));
            let log = super::LOG.with(|log| log.borrow().clone());
            if stage == "ok" || stage == "ordinary" || matches!(stage, "long-ok" | "ten-ok" | "half-ok") {
                if matches!(stage, "long-ok" | "ten-ok" | "half-ok") {
                    assert!(published.1.abs_diff(2_000_000_000) <= 500);
                    assert_ne!(published.1, 80_000_000 * PIT_HZ / 47_727);
                }
                assert_eq!(outcome, Ok(published));
                assert!(published.0 > 0 && published.1 > 0 && CALIBRATED.load(SeqCst));
                assert_eq!(TRIPLETS.load(SeqCst), if stage == "ordinary" { 0 } else { 3 });
                assert_eq!(READS.load(SeqCst), if stage == "ordinary" { 1 } else { 4 });
            } else {
                let reason = if stage.ends_with("-io") { Refusal::PitTimeout } else { Refusal::BadCalibration };
                assert_eq!(outcome, Err(reason), "{stage}");
                assert_eq!(published, (0, 0));
                assert!(!CALIBRATED.load(SeqCst));
            }
            if let Some((i, captured)) = expected {
                assert_eq!(log, [format!("[SERVO] calibration_failure stage={} i={i} captured={captured}", if matches!(stage,"ten-counter" | "half-counter") { "long-counter" } else { stage })]);
            } else {
                assert!(log.is_empty(), "{stage}");
            }
        }
    }
    #[test]
    fn timer_failures_are_specific_and_never_publish_a_clock() {
        use register_model::verify;
        for stage in ["ordinary","ordinary-bad","ok"] { verify(stage, None); }
        for stage in ["init","profile","reference-io","reference-frequency","reference-expired"] {
            verify(stage, Some((0, 0)));
        }
        verify("window-io", Some((1,0)));
        for stage in ["window-expired","window-frequency"] { verify(stage, Some((1,128))); }
        for stage in ["span","center-rate","phase-rate"] { verify(stage, Some((0,128))); }
        verify("phase", Some((1,127)));
        for stage in ["raw-agreement","center-agreement","phase-agreement"] {
            verify(stage, Some((3,384)));
        }
        println!("CALIBRATION_PATH cuts=15 ordinary=2 success=1 real_io=0");
        verify("long-ok", None);
        for stage in ["long-counter", "long-profile"] { verify(stage, Some((3,384))); }
        println!("LONG_PATH success=1 refused=2 real_io=0");
        verify("ten-ok", None);
        verify("ten-counter", Some((3,384)));
        println!("TEN_CLOCK success=1 refused=1 real_io=0");
        verify("half-ok", None);
        verify("half-counter", Some((3,384)));
        println!("HALF_CLOCK success=1 refused=1 real_io=0");
    }
    #[test]
    fn long_reference_encloses_known_rates_and_rejects_inconsistent_reads() {
        register_model::bounds();
        println!("LONG_BOUNDS timelines=52 refused=15 real_io=0");
    }
}

#[test]
fn minute_rows_match_independent_little_endian_layout() {
    use slide_page::{Page, ServoLog, SERVO_COUNT};
    #[repr(C, align(64))]
    struct Line([u8; 64]);
    assert_eq!(core::mem::size_of::<Page<7>>(), 64);
    assert_eq!(SERVO_COUNT, 60_000);
    let mut seed = 0x19d6_3002_7a31_40abu64;
    let top = (1u64 << 48) - 1;
    for tick in 1..=60_000u64 {
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut r = [tick, next() & top, next() & top, next() & top, next() & top,
                     next() & 0xffff_ffff, next() as i16 as i64 as u64, next() & 255,
                     next() & 65535, next() & top, next() & top, next() & 65535,
                     next() & 65535, next() & 0xff_ffff, next() & 65535];
        if tick == 1 { r = [tick,0,0,0,0,0,0,0,0,0,0,0,0,0,0]; }
        if tick == 2 { r[6] = i16::MAX as u64; }
        if tick == 60_000 {
            r = [tick,top,top,top,top,u32::MAX as u64,i16::MIN as i64 as u64,255,
                 65535,top,top,65535,65535,0xff_ffff,65535];
        }
        let mut expected = Vec::new();
        for (i,n) in [(1,6),(0,2),(2,6),(8,2),(3,6),(11,2),(4,6),(12,2),(9,6),
                      (6,2),(10,6),(14,2),(5,4),(7,1),(13,3)] {
            expected.extend_from_slice(&r[i].to_le_bytes()[..n]);
        }
        let mut mem = Line([0;64]);
        // Zeroed, aligned and single-writer. Keep backing through the last read.
        let slot = unsafe { Page::<7>::mapped(mem.0.as_mut_ptr() as usize,64) }.unwrap();
        assert_eq!(ServoLog::decode(slot),None);
        ServoLog::put(slot,tick,&r).unwrap();
        let bytes: Vec<u8> = slot.read().unwrap().into_iter().flat_map(u64::to_le_bytes).collect();
        assert_eq!(bytes, expected);
        assert_eq!(ServoLog::decode(slot), Some(r));
        assert!(ServoLog::put(slot,tick,&r).is_none());
        assert_eq!(ServoLog::decode(slot), Some(r));
    }
    println!("MINUTE_ROUNDTRIP rows=60000 bytes=64 fields=15");
}

#[test]
fn minute_rows_reject_before_publication() {
    use slide_page::{Page, ServoLog};
    #[repr(C, align(64))]
    struct Line([u8; 64]);
    let mut mem=Line([0;64]);
    let slot=unsafe { Page::<7>::mapped(mem.0.as_mut_ptr() as usize,64) }.unwrap();
    let mut row=[0u64;15];
    row[0]=1;
    for (i,bad) in [(0,0),(0,60_001),(0,65536),(1,1<<48),(2,1<<48),(3,1<<48),
                    (4,1<<48),(5,1<<32),(6,32768),(6,(-32769i64) as u64),(7,256),
                    (8,65536),(9,1<<48),(10,1<<48),(11,65536),(12,65536),
                    (13,1<<24),(14,65536)] {
        let mut broken = row;
        broken[i] = bad;
        assert!(ServoLog::put(slot,broken[0],&broken).is_none());
        assert!(slot.read().is_none());
    }
    assert!(ServoLog::put(slot,2,&row).is_none());
    assert!(slot.read().is_none());
    ServoLog::put(slot,1,&row).unwrap();
    assert_eq!(ServoLog::decode(slot), Some(row));
    println!("MINUTE_REFUSALS empty_then_published=true invalid=19");
}

#[path = "revision-f/source/user/m1_ai_worker/src/observation_window.rs"]
mod observation_window;

#[test]
fn inference_profile_selector_is_explicit_and_limited_to_lab_servo() {
    use observation_window::Window;
    let arm = 99 * MS;
    for lab in [false, true] {
        for fast in [false, true] {
            let normal = Window::configured(lab, fast, arm, None).unwrap();
            let steady = Window::configured(lab, fast, arm, Some("uninterrupted-60-v1")).unwrap();
            for key in ["", "true", "uninterrupted", "uninterrupted-60-v1 ", "steady"] {
                assert!(Window::configured(lab, fast, arm, Some(key)).is_none());
            }
            for ms in [0, 5999, 6000, 6449, 6450, 59999] {
                let when = arm + ms * MS;
                let paused = (6000..6450).contains(&ms);
                assert_eq!(normal.permits(when, when), !(lab && paused));
                assert_eq!(steady.permits(when, when), !(lab && !fast && paused));
            }
        }
    }
    println!("PROFILE_SELECT cases=48 invalid=20");
}

#[test]
fn lab_clock_order_is_required_in_both_profiles() {
    use observation_window::Window;
    for arm in [1, 1_000_000_001, u64::MAX - 60_000 * MS] {
        for mode in [None, Some("uninterrupted-60-v1")] {
            let w = Window::configured(true, true, arm, mode).unwrap();
            let left = arm + 6000 * MS;
            let right = arm + 6450 * MS;
            assert!(!w.permits(arm - 1, arm));
            assert!(!w.permits(right, right - 1));
            assert!(w.permits(arm, left - 1));
            assert!(w.permits(right, right));
            assert_eq!(w.permits(left - 1, left), mode.is_some());
            assert_eq!(w.permits(right - 1, right), mode.is_some());
            assert_eq!(w.permits(left - 1, right), mode.is_some());
        }
    }
    println!("PROFILE_CLOCK cases=42");
}

#[test]
fn uninterrupted_and_injected_counts_are_disjoint() {
    use observation_window::Window;
    let worker = include_str!("revision-f/source/user/m1_ai_worker/src/live.rs");
    for expr in ["let mut due=lease.arm;", "extra.filter(|_|started>=due)", "due=started+(40*MS-(started-lease.arm)%(40*MS));"] {
        assert_eq!(worker.matches(expr).count(), 1);
    }
    let arm = 735 * MS;
    for mode in [None, Some("uninterrupted-60-v1")] {
        let w = Window::configured(true, true, arm, mode).unwrap();
        let mut by_second = [0u64; 60];
        let mut words = [0u64; 16];
        let mut eligible = 0;
        let mut due = arm;
        let mut releases = [None; 1500];
        for slot in 0..60_000u64 {
            let now = arm + slot * MS;
            let allowed = w.permits(now, now + 100);
            assert_eq!(allowed, mode.is_some() || !(6000..6450).contains(&slot));
            eligible += allowed as usize;
            // The live worker runs on the first fresh sample at or after due.
            // A partially masked bucket is eligible again at 6450 ms.
            if allowed && now >= due {
                due = now + (40 * MS - (now - arm) % (40 * MS));
                assert!(releases[(slot / 40) as usize].replace(slot).is_none());
                by_second[(slot / 1000) as usize] += 1;
                slide_page::record_second(&mut words, slot / 1000).unwrap();
            }
        }
        // Separate oracle: enumerate the first permitted sample in each bucket.
        for (bucket, actual) in releases.iter().enumerate() {
            let begin = bucket as u64 * 40;
            let first = (begin..begin + 40).find(|s| mode.is_some() || !(6000..6450).contains(s));
            assert_eq!(*actual, first);
        }
        assert_eq!(releases[161], Some(if mode.is_none() { 6450 } else { 6440 }));
        assert_eq!(releases[162], Some(6480));
        let mut expected = [25; 60];
        if mode.is_none() { expected[6] = 14; }
        assert_eq!(eligible, if mode.is_none() { 59_550 } else { 60_000 });
        assert_eq!(by_second, expected);
        assert_eq!(by_second.iter().sum::<u64>(), if mode.is_none() { 1489 } else { 1500 });
        for (index, value) in expected.iter().enumerate() {
            assert_eq!((words[2 + index % 10] >> (8 * (index / 10))) & 255, *value);
        }
    }
    println!("PROFILE_BUCKETS slots=120000 outage=1489 steady=1500 bins=60");
}

// Independent stable whole-stream oracle. Sequence numbers include the fast
// IRQs, and an abandoned return belongs to its own interval as zero.
fn verify_timer_capture<const N:usize>(kind:u64, events:usize) -> usize {
    let bank=TimerBank::<N>::new();
    let tail=TimerTail::new();
    let mut prev=1000u64;
    bank.note_with_tail(1_000_000,prev,prev,prev,true,Some(&tail));
    let mut all=Vec::<[u64;7]>::new();
    let mut early=Vec::new();
    let mut cases=0;
    for j in 0..events {
        let q=j as u64;
        let span=match kind {
            0=>500,
            1=>500+q,
            2=>500+events as u64-q,
            3=>if j>=events-65 {50000} else {500},
            4=>if j%3==0 {499} else if j%19<5 {503} else {500},
            5=>if j%19==3 {500} else if j==events-1 {9000} else {201},
            _=>500+((q*139+q*q*7+kind*53) % (kind*37)),
        };
        let end=prev+span;
        let post=if j%5==1 || j%23==0 { 0 } else {prev+1+q%3};
        if post!=0 { bank.returned(prev,post); }
        bank.note_with_tail(1_000_000,prev+7,prev+12,end,j%2==0,Some(&tail));
        if span>=500 {
            let rec=[q+2,prev,prev+7,prev+12,end,u64::from(j%2==0),post];
            all.push(rec);
            if early.len()<N { early.push(rec); }
        }
        prev=end;
        if ![1,31,63,64,65,N,N+1,N+63,N+64,N+65,events].contains(&(j+1)) { continue; }
        let slow=bank.slow.load(Relaxed);
        assert_eq!(slow,all.len() as u64);
        assert_eq!(tail.seen.load(Relaxed),slow.saturating_sub(N as u64));
        let used=all.len().saturating_sub(N).min(64);
        let last=if all.len()>N { *all.last().unwrap() } else { [0;7] };
        assert_eq!(tail.latest.load(Relaxed),last[0]);
        assert_eq!(tail.last_stamp.load(Relaxed),last[4]);
        let mut perm=Vec::new();
        for n in 0..used {
            let slot=tail.slot(n);
            if n>0 { assert!(tail.rank(tail.slot((n-1)/2))<=tail.rank(slot)); }
            perm.push(slot);
        }
        perm.sort();
        assert_eq!(perm,(0..used).collect::<Vec<_>>());
        let prefix=bank.longest(slow);
        let (ids,len)=tail.merge(&bank,prefix).unwrap();
        let mut actual=Vec::new();
        for &id in &ids[..len] {
            actual.push(if id<N {
                let a=bank.row(id).unwrap();
                [a[0],a[1],a[2],a[3],a[4],a[5],bank.prior_return(id).unwrap()]
            } else { tail.event(id-N).unwrap() });
        }
        let mut wanted=all.clone();
        wanted.sort_by_key(|x|std::cmp::Reverse(x[4]-x[1]));
        wanted.truncate(64);
        wanted.sort_by_key(|x|x[0]);
        assert_eq!(actual,wanted,"profile {kind} at {j}");
        for (i,old) in early.iter().enumerate() {
            assert_eq!(bank.row(i).unwrap()[..],old[..6]);
            assert_eq!(bank.prior_return(i),Some(old[6]));
        }
        assert_eq!(bank.invalid.load(Relaxed),0);
        assert!(tail.event(used).is_none());
        cases+=1;
    }
    cases
}

#[test]
fn timer_overflow_retains_late_bursts_and_exact_ties() {
    let mut cases=0;
    for profile in 0..11 {
        cases+=verify_timer_capture::<2048>(profile,if profile==5 {300_000} else {40_128});
    }
    assert_eq!(cases,121);
    println!("IRQ_WHOLE full=121 late=40128 stream=300000");
}

#[test]
fn timer_merge_small_banks_and_incomplete_tail_fail_closed() {
    assert!(core::mem::size_of::<TimerTail>()<=4160);
    for profile in 0..8 {
        verify_timer_capture::<0>(profile,200);
        verify_timer_capture::<3>(profile,200);
        verify_timer_capture::<64>(profile,200);
    }
    let head=TimerBank::<1>::new();
    let tail=TimerTail::new();
    assert_eq!(tail.merge(&head,head.longest(0)).unwrap().1,0);
    head.note(1_000_000,100,120,600,true);
    head.note(1_000_000,601,630,1100,false);
    assert!(tail.merge(&head,head.longest(2)).is_none());
    assert!(tail.merge(&head,head.longest(0)).is_none());
    assert_eq!(head.row(0).unwrap(),[1,100,100,120,600,1]);
    assert_eq!(tail.event(0),None);
    println!("IRQ_SMALL banks=3 profiles=8 incomplete=2");
}
