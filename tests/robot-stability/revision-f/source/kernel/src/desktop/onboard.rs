//! Three-vCPU slide with an optional fourth vision vCPU. Only the BSP's established desktop session owns
//! this state. The AP schedulers stay active until this disposable guest ends.
//! The only reverse input to the simulation is early cancellation of its lease.
use super::{
    onboard_wire::{self as protocol, Credit, Decoder, Stats},
    robot_packet as wire,
    robot_port::{Com3, Link},
    slide_page::{History, ModelStats, Report, Window, HW_BINS, MS, READY},
};
use crate::{
    arch::x86_64::smp,
    ipc::{ObjectKind, Rights},
    mm::shared_channel as shm,
    percpu,
    proc::{self, HandleGrant, SchedClass},
    scheduler,
    syscall::clock_ns_now as clock,
};

struct Region(u64);
impl Region {
    fn new(pages: u64) -> Result<Self, &'static str> {
        if super::slide_page::HALF_HOUR && pages == super::slide_page::SERVO_PAGES {
            return shm::create_with_flags(pages, 0).map(Self);
        }
        shm::create(pages).map(Self)
    }
    fn grant(&self, writable: bool) -> HandleGrant {
        HandleGrant {
            kind: ObjectKind::Memory,
            object_id: self.0,
            rights: if writable {
                Rights::READ | Rights::WRITE
            } else {
                Rights::READ
            },
        }
    }
    fn single(&self) -> Result<usize, &'static str> {
        if shm::page_count(self.0) != Some(1) {
            return Err("wrong page count");
        }
        shm::phys_base(self.0)
            .map(|p| p as usize)
            .ok_or("no physical backing")
    }
}
impl Drop for Region {
    fn drop(&mut self) {
        let _ = shm::release_handle_ref(self.0);
    }
}

// The desktop is the sole reaper of these children. Record each process
// generation before yielding, including the initializer. Never act on a
// recycled slot. An AP that has started scheduling cannot be parked safely
// by resetting the global CPU count. A failed boot is closed by the launcher.
#[derive(Clone, Copy)]
struct Owned {
    pid: u16,
    generation: u32,
    captured: u64,
}
impl Owned {
    fn capture(pid: u16) -> Result<Self, &'static str> {
        Ok(Self {
            pid,
            generation: proc::pid_generation(pid).ok_or("lost child")?,
            captured: clock(),
        })
    }
    fn matches(self) -> bool {
        proc::pid_generation(self.pid) == Some(self.generation)
    }
}
// Counts from every CPU. Timer IRQs declining a transient context are
// listed separately from violations of residency and queue ownership.
fn sched_sample() -> [u64; 5] {
    let h = proc::invariant_counts_machine();
    let irq = h.get(proc::Invariant::IrqSawTransientState);
    [
        h.total().saturating_sub(irq),
        h.get(proc::Invariant::DoubleEnqueue),
        h.get(proc::Invariant::DuplicateExecution),
        irq,
        proc::waitq_resident_wakes(),
    ]
}

use super::vision_feed::Feed;
use super::vision_wire::{Camera, Journal, ResultPage, FRAME_PAGES};

struct Sight {
    image: Region,
    result: Region,
    journal: Region,
    base: usize,
    found: usize,
    book: usize,
    feed: Feed,
    mask: u8,
}
impl Sight {
    fn new(servo: bool) -> Result<Self, &'static str> {
        let image = Region::new(FRAME_PAGES)?;
        let result = Region::new(1)?;
        let extended = servo && super::slide_page::HALF_HOUR;
        let journal_pages = if extended { super::slide_page::SERVO_PAGES } else { 1 };
        let journal = Region::new(journal_pages)?;
        let base = shm::phys_base(image.0).ok_or("camera pages")? as usize;
        let found = result.single()?;
        let book = if extended {
            let p = shm::phys_base(journal.0).ok_or("journal backing")? as usize;
            let len = journal_pages as usize * 4096;
            // SAFETY: same controller-only grant as before. The new rows
            // and unused seals start after the entire journal header.
            if shm::page_count(journal.0) != Some(journal_pages)
                || unsafe { super::slide_page::ServoLog::mapped(p, len) }.is_none()
            {
                return Err("invalid journal backing");
            }
            p
        } else { journal.single()? };
        let limit = base
            .checked_add(FRAME_PAGES as usize * 4096)
            .ok_or("camera range")?;
        if shm::page_count(image.0) != Some(FRAME_PAGES)
            || base == 0
            || base % 4096 != 0
            || found == book
            || (base..limit).contains(&found)
            || (base..limit).contains(&book)
            || unsafe { Camera::mapped(base, FRAME_PAGES as usize * 4096) }.is_none()
            || unsafe { Journal::mapped(book, 4096) }.is_none()
            || unsafe { ResultPage::mapped(found, 4096) }.is_none()
        {
            return Err("camera backing");
        }
        Ok(Self {
            image,
            result,
            journal,
            base,
            found,
            book,
            feed: if servo { Feed::for_servo()? } else { Feed::new()? },
            mask: 0,
        })
    }
    fn state(&self) -> Option<[u64; 12]> {
        // READ only. Each Region stays live until all owned lanes exit.
        unsafe { ResultPage::mapped(self.found, 4096) }?.read()
    }
    fn ready(&self) -> bool {
        self.mask == 8
            && self
                .state()
                .is_some_and(|v| v[0] == 0 && v[11] == super::vision_wire::READY)
    }
    fn tick(&mut self, arm: u64, lab: bool, now: u64, source: Option<&Stats>) {
        // Checked normal memory. BSP is sole writer of image and reader
        // of journal. Feed never stores references into shared mappings.
        if let (Some(cam), Some(log)) = unsafe {
            (
                Camera::mapped(self.base, FRAME_PAGES as usize * 4096),
                Journal::mapped(self.book, 4096),
            )
        } {
            self.feed.service(cam, log, arm, lab, now, source)
        }
    }
    fn select(&mut self, tick: u64, now: u64) {
        if let Some(log) = unsafe { Journal::mapped(self.book, 4096) } {
            self.feed.select(log, tick, now)
        }
    }
    fn finish(&mut self) {
        if let Some(log) = unsafe { Journal::mapped(self.book, 4096) } {
            let state = self.state();
            self.feed.finish(log, state)
        }
    }
}
// Capture actual identifiers before any worker is reaped. Only
// serial formatting is deferred, never publication of the lease.
#[derive(Clone,Copy)]
struct ArmReceipt {
    window:[u64;2],
    pids:[u16;2],
    masks:[u8;2],
    camera:Option<u8>,
    cpu:usize,
    reserved:u32,
    after:u64,
    group_deadline:u64,
}
impl ArmReceipt {
    fn print(&self, retired:bool) {
        if let Some(mask)=self.camera {
            crate::kprintln!("[VISION] ready mask={} image_pages={}",mask,FRAME_PAGES);
        }
        crate::kprintln!("[ONBOARD] armed={} ctrl={} model={} stop={}",
            self.window[0],self.pids[0],self.pids[1],self.window[1]);
        crate::kprintln!("[ONBOARD] running screen={} ctrl_mask={} model_mask={} reserved={}",
            self.cpu,self.masks[0],self.masks[1],self.reserved);
        if retired {
            crate::kprintln!("[ONBOARD] loading_deadline={}",self.group_deadline);
            crate::kprintln!("[ONBOARD] activation_done={} deferred=true",self.after);
        }
    }
}

// Only the automated desktop servo waits out the first two seconds
// of its existing three-second loading budget. The clock starts at
// worker launch, never on a "quiet" result. A slow launch gets no extra
// time. Health, identity and cancellation checks run on every service.
fn stage_open(lab:u64,servo:bool,camera:bool,deadline:u64,now:u64)->bool {
    if lab!=1 || !servo || !camera { return true; }
    deadline>=3_000*MS && now>0 && now<deadline && deadline-now<=1_000*MS
}

// Only the desktop RGB servo. Return from boot preflight on the first
// ready observation. Let one ordinary service and present finish before
// publishing the lease. Both turns spend the original startup budget.
fn desk_turn(lab:u64,servo:bool,camera:bool,deadline:u64,now:u64,turns:&mut [u64;2])->Option<bool> {
    if lab!=1 || !servo || !camera { return Some(true); }
    let valid=|at| stage_open(lab,servo,camera,deadline,at);
    if !valid(now) { return None; }
    match *turns {
        [0,0] => { turns[0]=now; Some(false) }
        [first,0] if valid(first) && first<now => { turns[1]=now; Some(false) }
        [first,second] if valid(first) && valid(second) && first<second && second<now => Some(true),
        _ => None,
    }
}

fn defer_arm_log(lab:u64,servo:bool,camera:bool,armed:bool)->bool {
    lab==1 && servo && camera && armed
}

// Spans are diagnostic only, recorded before arming and printed only
// after revocation. A missing or backward timestamp is never a fast load.
fn load_parts(times: &[u64; 14]) -> Option<[u64; 13]> {
    if times[0] == 0 || times[13] <= times[0] {
        return None;
    }
    let mut out = [0; 13];
    for (i, pair) in times.windows(2).enumerate() {
        out[i] = pair[1].checked_sub(pair[0])?;
    }
    Some(out)
}

struct Pair {
    loads: Option<[crate::elf::LoadTimes; 3]>,
    receipt:Option<ArmReceipt>,
    idle: Option<proc::LabIdle>,
    sight: Option<Sight>,
    scheduler_start: [u64; 5],
    sensor: Region,
    advice: Region,
    _report: Region,
    _window: Region,
    _model: Region,
    model_report: usize,
    report: usize,
    lease: usize,
    limits: [u64; 4],
    init: Option<Owned>,
    live: [Option<Owned>; 3],
    init_deadline: u64,
    forced: bool,
    revoke_at: u64,
    failed_stop: bool,
    masks: [u8; 2],
    masks_seen: bool,
    desktop_turns: [u64;2],
    stopping: bool,
    bad: bool,
    check: u64,
}
// Loading later workers can take longer than an earlier worker's first
// scheduling window. A process can first run only after its own spawn.
// The enclosing lease still bounds the whole group, including ELF loads.
fn affinity_fault(mask: u32, expected: u32, armed: bool, captured: u64, now: u64) -> bool {
    if mask != 0 {
        return mask != expected;
    }
    armed || captured == 0 || now < captured || now - captured > 1_000 * MS
}

// The closing slot is an actual camera exposure of the last fresh
// published joint state. Expiry comes first and cannot be postponed.
fn closing_capture(limits:[u64;4], now:u64, servo:bool, armed:bool, good:bool) -> bool {
    let [start,end,lab,revoked]=limits;
    servo && armed && good && start!=0 && lab==1 && revoked==1 &&
        end.checked_sub(start)==Some(super::slide_page::SERVO_NS) && now>=end &&
        (now-start)/super::vision_wire::PERIOD==super::slide_page::SERVO_NS/super::vision_wire::PERIOD
}

impl Pair {
    fn create(lab: bool) -> Result<Self, &'static str> {
        let vision = super::robot_port::vision();
        let cpus = if vision { 4 } else { 3 };
        if percpu::current_index() != 0
            || smp::online_count() != cpus
            || scheduler::active_cpus() != 1
            || proc::rt_isolated_cpus() != 0
            || clock() == 0
            || !(1..cpus).all(|i| percpu::cpu_slot(i).state() == percpu::CpuState::Parked)
        {
            return Err("expected BSP and parked worker CPUs");
        }
        let scheduler_start = sched_sample();
        let sensor = Region::new(2)?;
        let advice = Region::new(2)?;
        let fast = super::robot_port::servo();
        if fast && !(lab && vision) { return Err("invalid servo profile"); }
        let report_pages = if fast { super::slide_page::SERVO_PAGES } else { 1 };
        let report_reg = Region::new(report_pages)?;
        let control = Region::new(1)?;
        let model_reg = Region::new(1)?;
        let model_report = model_reg.single()?;
        let report = if fast {
            let p=shm::phys_base(report_reg.0).ok_or("servo backing")? as usize;
            // This region is retained by Pair. No part is mapped to the AI worker.
            if shm::page_count(report_reg.0)!=Some(report_pages) ||
                unsafe { super::slide_page::ServoLog::mapped(p,report_pages as usize*4096) }.is_none() {
                return Err("invalid servo backing");
            }
            p
        } else { report_reg.single()? };
        let lease = control.single()?;
        // These are disjoint zeroed normal-memory allocations. The two
        // report pages and the lease stay mapped until both tasks are gone.
        if report == lease
            || model_report == lease
            || model_report == report
            || unsafe { ModelStats::mapped(model_report, 4096) }.is_none()
            || unsafe { Report::mapped(report, 4096) }.is_none()
            || unsafe { History::mapped(report, 4096) }.is_none()
            || unsafe { Window::mapped(lease, 4096) }.is_none()
        {
            return Err("bad backing");
        }
        let sight = vision.then(|| Sight::new(fast)).transpose()?;
        scheduler::set_active_cpus(cpus);
        if smp::start_scheduler_on_all_cpus(cpus) != cpus - 1 {
            return Err("AP startup");
        }
        let deadline = clock().saturating_add(1_000 * MS);
        for _ in 0..2_000_000 {
            if (1..cpus)
                .all(|i| percpu::cpu_slot(i).is_scheduling() && percpu::cpu_slot(i).timer_running())
            {
                break;
            }
            if clock() >= deadline {
                return Err("AP timeout");
            }
            core::hint::spin_loop();
        }
        if !(1..cpus)
            .all(|i| percpu::cpu_slot(i).is_scheduling() && percpu::cpu_slot(i).timer_running())
            || !proc::set_rt_isolated_cpus(2)
        {
            return Err("isolation refused");
        }
        let init = proc::spawn_with_grants_affinity_and_class(
            "m1_rt_ctrl",
            &["slide-init", "$0", "$1"],
            &[sensor.grant(true), advice.grant(true)],
            Some(2),
            SchedClass::Rt,
        );
        let (init, _) = match init {
            Ok(i) => i,
            Err(e) => {
                let _ = proc::set_rt_isolated_cpus(0);
                return Err(e);
            }
        };
        crate::kprintln!(
            "[ONBOARD] init={} aps={} bsp={} lab={}",
            init,
            cpus - 1,
            percpu::current_index(),
            lab
        );
        Ok(Self {
            loads: None,
            receipt: None,
            idle: None,
            scheduler_start,
            sensor,
            advice,
            _report: report_reg,
            _window: control,
            _model: model_reg,
            model_report,
            report,
            lease,
            limits: [0, 0, lab as u64, 0],
            init_deadline: clock().saturating_add(2_000 * MS),
            forced: false,
            revoke_at: 0,
            failed_stop: false,
            init: match Owned::capture(init) {
                Ok(id) => Some(id),
                Err(e) => {
                    let _ = proc::set_rt_isolated_cpus(0);
                    return Err(e);
                }
            },
            sight,
            live: [None, None, None],
            masks: [0, 0],
            masks_seen: false,
            desktop_turns: [0;2],
            stopping: false,
            bad: false,
            check: 0,
        })
    }
    fn stats(&self) -> Option<Stats> {
        // The borrow is confined to this call and the owner holds _report.
        unsafe { Report::mapped(self.report, 4096) }?.read()
    }
    fn model_stats(&self) -> Option<[u64; 28]> {
        // _model retains the memory until the sole writer has exited.
        unsafe { ModelStats::mapped(self.model_report, 4096) }?.read()
    }
    fn publish_window(&self) {
        // The BSP alone transitions from pending to armed to revoked.
        if let Some(w) = unsafe { Window::mapped(self.lease, 4096) } {
            w.publish(&self.limits);
        }
    }
    fn check_loading(&mut self) -> Result<(), &'static str> {
        if self.idle.as_mut().is_some_and(|idle| !idle.healthy(clock())) {
            return Err("worker timer stalled while loading");
        }
        Ok(())
    }
    fn start(&mut self) -> Result<(), &'static str> {
        // Loading ELFs is outside the control epoch. All workers initially
        // receive an unarmed lease and must acknowledge their mappings.
        self.limits[1] = clock().checked_add(3000 * MS).ok_or("startup overflow")?;
        self.publish_window();
        if self.limits[2] != 0 && self.sight.is_some() {
            self.idle = Some(proc::LabIdle::start(clock()).ok_or("worker idle refused")?);
        }
        if self.limits[2] == 1 && super::robot_port::servo() && self.sight.is_some() {
            self.loads = Some([[0; 14]; 3]);
        }
        let (ctrl, _) = if let Some(v) = &self.sight {
            proc::spawn_observed(
                "m1_rt_ctrl",
                &["slide-vision", "$0", "$1", "$2", "$3", "$4", "$5", "$6"],
                &[
                    self.sensor.grant(true),
                    self.advice.grant(false),
                    self._report.grant(true),
                    self._window.grant(false),
                    v.image.grant(false),
                    v.result.grant(false),
                    v.journal.grant(true),
                ],
                Some(2),
                SchedClass::Rt,
                self.loads.as_mut().map(|rows| &mut rows[0]),
            )
        } else {
            proc::spawn_with_grants_affinity_and_class(
                "m1_rt_ctrl",
                &["slide", "$0", "$1", "$2", "$3"],
                &[
                    self.sensor.grant(true),
                    self.advice.grant(false),
                    self._report.grant(true),
                    self._window.grant(false),
                ],
                Some(2),
                SchedClass::Rt,
            )
        }?;
        self.live[0] = Some(Owned::capture(ctrl)?);
        self.check_loading()?;
        let (model, _) = proc::spawn_observed(
            "m1_ai_worker",
            &["slide", "$0", "$1", "$2", "$3"],
            &[
                self.sensor.grant(false),
                self.advice.grant(true),
                self._window.grant(false),
                self._model.grant(true),
            ],
            Some(4),
            SchedClass::BestEffort,
            self.loads.as_mut().map(|rows| &mut rows[1]),
        )?;
        self.live[1] = Some(Owned::capture(model)?);
        self.check_loading()?;
        if let Some(v) = &self.sight {
            let (id, _) = proc::spawn_observed(
                "m1_ai_worker",
                &[
                    if super::robot_port::servo() { "vision-khz" } else { "vision" },
                    "$0", "$1", "$2",
                ],
                &[
                    v.image.grant(false),
                    v.result.grant(true),
                    self._window.grant(false),
                ],
                Some(8),
                SchedClass::BestEffort,
                self.loads.as_mut().map(|rows| &mut rows[2]),
            )?;
            self.live[2] = Some(Owned::capture(id)?);
            self.check_loading()?;
            crate::kprintln!("[VISION] worker={} camera=ro result=rw lease=ro", id);
        }
        crate::kprintln!("[ONBOARD] spawned ctrl={} model={}", ctrl, model);
        Ok(())
    }
    fn revoke(&mut self) {
        self.disarm(false);
    }
    fn disarm(&mut self, natural:bool) {
        if !self.stopping {
            self.stopping = true;
            self.revoke_at = clock();
            self.limits[3] = 1;
            self.publish_window();
            // An ordinary service turn that notices expiry before calling
            // vision would otherwise lose the final exposure. No catch-up: the
            // existing Feed still checks slot, sequence and freshness.
            if natural && closing_capture(self.limits,self.revoke_at,super::robot_port::servo(),self.masks_seen,!self.bad) {
                let state=self.stats();
                let now=clock();
                if closing_capture(self.limits,now,super::robot_port::servo(),self.masks_seen,!self.bad) {
                    if let Some(v)=self.sight.as_mut() {
                        v.tick(self.limits[0],true,now,state.as_ref());
                    }
                }
            }
            if let Some(mut idle) = self.idle.take() {
                self.bad |= !idle.finish();
            }
            // Never print during an active lease. A failed load may leave
            // a partial trace. No partial row counts as an observed load.
            if let Some(rows) = self.loads.as_ref() {
                for (i, times) in rows.iter().enumerate() {
                    if let Some(parts) = load_parts(times) {
                        crate::kprintln!("[ONBOARD] load_ns={} {:?}", i, parts);
                    } else {
                        crate::kprintln!("[ONBOARD] load_ns={} missing", i);
                    }
                }
            }
        }
    }
    fn maintain(&mut self, mut now: u64) -> bool {
        if now < self.check && !self.stopping {
            return false;
        }
        self.check = now.saturating_add(20 * MS);
        if self.idle.as_mut().is_some_and(|idle| !idle.healthy(now)) {
            self.bad = true;
            self.revoke();
            crate::kprintln!("[ONBOARD] worker timer stalled");
        }
        if self.init.is_some() && now >= self.init_deadline && !self.stopping {
            self.bad = true;
            self.revoke();
            crate::kprintln!("[ONBOARD] initializer timeout");
        }
        if self.stopping {
            let elapsed = now.saturating_sub(self.revoke_at);
            // Normally both leave at their next release. For a failed
            // worker only, request termination once after a grace interval.
            if !self.forced && elapsed > 500 * MS {
                self.bad = true;
                self.forced = true;
                for id in [self.init, self.live[0], self.live[1], self.live[2]]
                    .into_iter()
                    .flatten()
                {
                    if id.matches() {
                        let _ = proc::terminate(id.pid, -9);
                    }
                }
            }
            if elapsed > 1_500 * MS && !self.failed_stop {
                self.failed_stop = true;
                crate::kprintln!("[ONBOARD] abort: owned task failed to retire");
            }
        }
        if let Some(init) = self.init {
            if !init.matches() {
                self.init = None;
                self.bad = true;
                self.revoke();
                crate::kprintln!("[ONBOARD] initializer lost");
                return true;
            }
            let Some(code) = proc::reap(init.pid) else {
                return false;
            };
            self.init = None;
            if code != 0 || self.stopping {
                crate::kprintln!("[ONBOARD] initializer exit={}", code);
                self.bad = true;
                self.revoke();
            } else if let Err(e) = self.start() {
                crate::kprintln!("[ONBOARD] spawn failed: {}", e);
                self.bad = true;
                self.revoke();
            } else {
                // The service timestamp predates the spawns. Check the
                // original group deadline against fresh time instead.
                now = clock();
                let origin = self.limits[1].saturating_sub(3_000 * MS);
                let loaded_ms = self
                    .live
                    .map(|entry| entry.map(|id| id.captured.saturating_sub(origin) / MS));
                crate::kprintln!("[ONBOARD] loaded_ms={:?}", loaded_ms);
            }
        }
        if now >= self.limits[1] {
            if self.limits[0] == 0 && !self.stopping {
                self.bad = true;
                crate::kprintln!("[ONBOARD] readiness timeout");
            }
            self.disarm(true);
        }
        for i in 0..self.live.len() {
            let Some(id) = self.live[i] else {
                continue;
            };
            if !id.matches() {
                self.bad = true;
                self.revoke();
                self.live[i] = None;
                continue;
            }
            let pid = id.pid;
            let Some(t) = proc::thread_of(pid)
                .and_then(proc::thread_stats)
                .filter(|t| t.pid == pid)
            else {
                self.bad = true;
                self.revoke();
                if !id.matches() || proc::reap(pid).is_some() {
                    self.live[i] = None;
                }
                continue;
            };
            if affinity_fault(t.cpu_mask, 2 << i, self.masks_seen, id.captured, now) {
                if !self.stopping {
                    crate::kprintln!(
                        "[ONBOARD] affinity fault lane={} mask={} elapsed_ns={} armed={}",
                        i,
                        t.cpu_mask,
                        now.saturating_sub(id.captured),
                        self.masks_seen
                    );
                }
                self.bad = true;
                self.revoke();
            }
            if i < 2 {
                self.masks[i] = t.cpu_mask as u8
            } else if let Some(v) = self.sight.as_mut() {
                v.mask = t.cpu_mask as u8
            }
            if t.state.is_dead() {
                self.bad |= !self.stopping;
                self.revoke();
                if let Some(code) = proc::reap(pid) {
                    self.bad |= code != 0 || t.cpu_mask != (2 << i) || t.migrations != 0;
                    self.live[i] = None;
                    crate::kprintln!("[ONBOARD] reaped lane={} pid={} rc={} mask={} last={} moves={} scheduled={} ticks={}",i,pid,code,t.cpu_mask,t.last_cpu,t.migrations,t.sched_count,t.ticks);
                }
            }
        }
        if !self.stopping
            && !self.masks_seen
            && stage_open(self.limits[2],super::robot_port::servo(),self.sight.is_some(),self.limits[1],now)
            && self.masks == [2, 4]
            && self.sight.as_ref().map_or(true, Sight::ready)
            && self.stats().is_some_and(|r| r[31] == READY && r[0] == 0)
            && self
                .model_stats()
                .is_some_and(|r| r[0] == READY && r[1] == 0)
        {
            let [Some(ctrl), Some(model), _] = self.live else {
                self.bad = true;
                self.revoke();
                return false;
            };
            match desk_turn(self.limits[2],super::robot_port::servo(),self.sight.is_some(),
                self.limits[1],now,&mut self.desktop_turns) {
                Some(false) => return false,
                Some(true) => {}
                None => {
                    self.bad=true;
                    self.revoke();
                    return false;
                }
            }
            let group_deadline=self.limits[1];
            let start = clock();
            let span = if super::robot_port::servo() {
                super::slide_page::SERVO_NS
            } else if self.limits[2] != 0 {
                180_000 * MS
            } else {
                7_200_000 * MS
            };
            let Some(end) = start
                .checked_add(20 * MS + span)
                .filter(|_| start != 0 && start < self.limits[1] && (self.desktop_turns[0]==0 || start >= now))
            else {
                self.bad = true;
                self.revoke();
                return false;
            };
            if self.limits[2] != 0 && self.sight.is_some() {
                if !self.idle.as_mut().is_some_and(|idle| idle.arm(start)
                    && (!super::robot_port::servo() || idle.enable_servo_irq())) {
                    self.bad = true;
                    self.revoke();
                    crate::kprintln!("[ONBOARD] worker idle refused");
                    return false;
                }
            }
            self.limits[0] = start + 20 * MS;
            self.limits[1] = end;
            self.publish_window();
            if self.limits[2]!=0 && super::robot_port::servo() {
                if let Some(v)=self.sight.as_mut() {
                    v.feed.announce(self.limits[0],true);
                }
            }
            self.masks_seen = true;
            let note=ArmReceipt {
                window:[self.limits[0],end], pids:[ctrl.pid,model.pid],
                masks:self.masks, camera:self.sight.as_ref().map(|v| v.mask),
                cpu:percpu::current_index(), reserved:proc::rt_isolated_cpus(), after:clock(), group_deadline,
            };
            if defer_arm_log(self.limits[2],super::robot_port::servo(),note.camera.is_some(),self.masks_seen) {
                self.receipt=Some(note);
            } else {
                note.print(false);
            }
        }
        self.stopping && self.live.iter().all(Option::is_none)
    }
    fn summarize(&self, painted: u32, delivered: u32) {
        if let Some(r) = self.stats() {
            crate::kprintln!("[ONBOARD] ticks={} start={} last={} skipped={} holds={} moving={} over20={} interval_max={} publish_max={}",
                r[0],r[14],r[1],r[10],r[11],r[28],r[27],r[12],r[29]);
            crate::kprintln!("[ONBOARD] inferred={} accepted={} fast_max={} decision_max={} painted={} delivered={}",r[9],r[26],r[13],r[15],painted,delivered);
            crate::kprintln!("[ONBOARD] bins_us={:?}", HW_BINS);
            crate::kprintln!("[ONBOARD] cadence={:?}", &r[32..48]);
            if r[0] != 0 {
                crate::kprintln!(
                    "[ONBOARD] applied_max={} cap={} tick_limit={}",
                    r[31],
                    super::slide_page::DECISION_NS,
                    super::slide_page::DECISION_TICKS
                );
            }
            crate::kprintln!("[ONBOARD] inference={:?}", &r[48..64]);
            crate::kprintln!("[ONBOARD] application={:?}", &r[64..80]);
            crate::kprintln!("[ONBOARD] wake_max={}", r[30]);
            crate::kprintln!("[ONBOARD] lateness={:?}", &r[80..96]);
            crate::kprintln!("[ONBOARD] jitter={:?}", &r[96..112]);
            crate::kprintln!("[ONBOARD] release={:?}", &r[112..127]);
            if self.limits[2] != 0 {
                if let Some(v) = &self.sight {
                    if let Some(log) = unsafe { Journal::mapped(v.book, 4096) } {
                        if let Some(row) = log.poll_snapshot() {
                            crate::kprintln!("[ONBOARD] poll_budget={:?}", row);
                        }
                        if let Some(row) = log.peak_delay() {
                            crate::kprintln!("[ONBOARD] peak={:?}", row);
                        }
                        // Read only at reporting time, after worker retirement.
                        let startup = unsafe { super::vision_wire::Startup::mapped(v.book, 4096) };
                        if let Some(row) = startup.and_then(|s| s.snapshot()) {
                            crate::kprintln!("[ONBOARD] startup_clock={:?}", row);
                        }
                    }
                }
            }
        }
        if let Some(m) = self.model_stats() {
            crate::kprintln!("[ONBOARD] published={} poll_parks={} poll_groups={} poll_late={} errors={} slowest={} source={}",m[1],m[2],m[3],m[4],m[5],m[6],m[7]);
            crate::kprintln!("[ONBOARD] response={:?}", &m[8..24]);
            crate::kprintln!("[ONBOARD] model_wait combined={} ticks={} late={} max_ns={}",
                m[24], m[25], m[26], m[27]);
        }
    }
}

// Desktop RGB simulation deliberately cannot arm until two seconds of
// loading time have elapsed. Count a stuck polling interval separately
// from the four-second wall deadline so a fast clock reader cannot spend
// the whole watchdog before the first eligible desktop turn.
struct PreflightPoll {
    until: u64,
    next: u64,
    previous: u64,
    remaining: u32,
    timed: bool,
}

impl PreflightPoll {
    const MAX_POLLS: u32 = 4_000_000;

    fn new(start: u64, timed: bool) -> Self {
        Self {
            until: start.saturating_add(4000 * MS),
            next: 0,
            previous: start,
            remaining: Self::MAX_POLLS,
            timed,
        }
    }

    // None closes the lease. A service turn is never replayed after a gap.
    fn poll(&mut self, now: u64) -> Option<bool> {
        if now >= self.until || self.remaining == 0 {
            return None;
        }
        if self.timed && (self.previous == 0 || now < self.previous) {
            return None;
        }
        self.previous = now;
        let service = now >= self.next;
        if service {
            if self.timed && self.next != 0 {
                // The previous service set next at least one ms later.
                // Repeated reads or sub-ms progress earn no fresh credit.
                self.remaining = Self::MAX_POLLS;
            }
            self.next = now.saturating_add(MS);
        }
        self.remaining -= 1;
        Some(service)
    }
}

pub struct Lab {
    pair: Option<Pair>,
    opened: bool,
    decoder: Decoder,
    nonce: u32,
    credit: Option<Credit>,
    extended: bool,
    lamp: u8,
    refreshed: u64,
    next: u64,
    last: u64,
    painted: u32,
    frame_pixels: u64,
    largest_frame: u64,
    small_frames: u32,
    headers_staged: u32,
    selected: u32,
    same_slot: u32,
    under_ms: u32,
    marks: protocol::PresentFeed,
    finish: Option<(Credit, bool)>,
    end_feed: protocol::ArchiveEnd,
    drawn_stamp: u64,
    transfer_max: u64,
    transfer: [u64; 16],
    delivered: u32,
    tail: protocol::PresentTail,
    tx: [u8; protocol::MAX_FRAME],
    tx_len: usize,
    sent: usize,
    uart: bool,
}
impl Lab {
    pub const fn new() -> Self {
        Self {
            pair: None,
            opened: false,
            decoder: Decoder::new(),
            nonce: 0,
            credit: None,
            extended: false,
            lamp: 0,
            refreshed: 0,
            next: 0,
            last: 0,
            painted: 0,
            frame_pixels: 0,
            largest_frame: 0,
            small_frames: 0,
            headers_staged: 0,
            selected: 0,
            same_slot: 0,
            under_ms: 0,
            marks: protocol::PresentFeed::new(),
            finish: None,
            end_feed: protocol::ArchiveEnd::new(),
            drawn_stamp: 0,
            transfer_max: 0,
            transfer: [0; 16],
            delivered: 0,
            tail: protocol::PresentTail::new(),
            tx: [0; protocol::MAX_FRAME],
            tx_len: 0,
            sent: 0,
            uart: false,
        }
    }
    // This is a one-time boot barrier before shell output is mirrored.
    // Never wait for the first movement, model decision, UART or frame.
    pub fn prepare(&mut self, lab: bool) {
        if self.opened {
            return;
        }
        let timed = lab && super::robot_port::servo() && super::robot_port::vision();
        let mut wait = PreflightPoll::new(clock(), timed);
        while let Some(service) = wait.poll(clock()) {
            if service {
                let _ = self.service(lab);
                let Some(pair) = self.pair.as_ref() else {
                    return;
                };
                if pair.stopping || pair.masks_seen || pair.desktop_turns[0]!=0 {
                    return;
                }
            }
            core::hint::spin_loop();
        }
        if let Some(pair) = self.pair.as_mut() {
            pair.bad = true;
            pair.revoke();
        }
        crate::kprintln!("[ONBOARD] preflight timeout");
    }
    pub(super) fn header_feed(&self) -> Option<(&Feed, u64)> {
        if super::robot_port::onboard() != 1 || !super::robot_port::servo()
            || !super::robot_port::vision()
        {
            return None;
        }
        let p = self.pair.as_ref()?;
        let now = clock();
        if !p.masks_seen || p.stopping || p.bad || now < p.limits[0] || now >= p.limits[1] {
            return None;
        }
        Some((&p.sight.as_ref()?.feed, now))
    }
    pub(super) fn header_staged(&mut self) {
        self.headers_staged = self.headers_staged.saturating_add(1);
    }
    pub(super) fn vision(&self) -> Option<&Feed> {
        self.pair.as_ref()?.sight.as_ref().map(|v| &v.feed)
    }
    pub fn presented(&mut self, transferred: usize, window: super::wm::WinId) {
        let now = clock();
        if let Some(v) = self.pair.as_mut().and_then(|p| p.sight.as_mut()) {
            // Keep panel throughput and transport independent of camera credit.
            let visible = super::wm::client_region_visible(window, super::robot_view::CAMERA_BAND);
            v.feed.present_panel(self.last, now, visible);
        }
        let age = now.saturating_sub(self.drawn_stamp);
        self.transfer[super::slide_page::bin(age)] += 1;
        self.transfer_max = self.transfer_max.max(age);
        self.painted = self.painted.saturating_add(1);
        // Count the entire successful compositor transfer, including the
        // assistant footer and any other windows damaged in the same pass.
        let pixels = transferred as u64;
        self.frame_pixels = self.frame_pixels.saturating_add(pixels);
        self.largest_frame = self.largest_frame.max(pixels);
        if pixels < 488 * 396 {
            self.small_frames = self.small_frames.saturating_add(1);
        }
        self.marks
            .presented(now, self.drawn_stamp, self.last, self.painted);
        // The next ordinary turn includes a scheduler pass. Use this actual
        // transfer event to advance an in-flight observation before that wait.
        let active = transferred > 0
            && self.uart
            && super::robot_port::onboard() == 1
            && self.pair.as_ref().is_some_and(|p| {
                p.sight.is_some() && p.masks_seen && !p.stopping && !p.bad
                    && p.limits[0] <= now && now < p.limits[1]
            });
        let mut port = Com3;
        if self.tail.drain(active, &self.tx[..self.tx_len], &mut self.sent, |b| port.chunk(b)) {
            self.delivered += 1;
        }
    }
    pub fn service(&mut self, lab: bool) -> (Option<wire::Frame>, bool) {
        let mut port = Com3;
        if !self.opened {
            self.opened = true;
            self.uart = port.prepare();
            match Pair::create(lab) {
                Ok(p) => self.pair = Some(p),
                Err(e) => crate::kprintln!("[ONBOARD] refused: {}", e),
            }
        }
        let Some(pair) = self.pair.as_mut() else {
            self.end_feed
                .flush(clock(), &self.tx[..self.tx_len], &mut self.sent, |b| {
                    port.chunk(b)
                });
            return (None, true);
        };
        let now = clock();
        if self.uart {
            // A credit only asks for fresh readback. At most one is kept.
            for _ in 0..16 {
                let Some(x) = port.read() else {
                    break;
                };
                if let Some(c) = self.decoder.push(x) {
                    if c.nonce <= self.nonce {
                        continue;
                    }
                    self.nonce = c.nonce;
                    self.marks.activate(self.decoder.subscribed(), now);
                    if c.state == 255 {
                        let first = !pair.stopping;
                        pair.revoke();
                        if first && self.decoder.finish_requested() {
                            self.finish = Some((c, self.decoder.extended()));
                        }
                        break;
                    }
                    self.extended = self.decoder.extended();
                    self.credit = Some(c);
                    self.lamp = c.state;
                    self.refreshed = now;
                }
            }
        }
        let mut offer = protocol::fifo_turn(|bytes| port.chunk(bytes));
        if self.uart {
            if self
                .marks
                .flush(now, &self.tx[..self.tx_len], &mut self.sent, &mut offer)
            {
                self.delivered += 1;
            }
            if now.saturating_sub(self.refreshed) > 500 * MS {
                self.lamp = wire::OLD;
            }
        }
        if pair.maintain(now) {
            if let Some(note)=pair.receipt.take() { note.print(true); }
            if pair.desktop_turns[0]!=0 {
                crate::kprintln!("[ONBOARD] desk_turns={} {}",pair.desktop_turns[0],pair.desktop_turns[1]);
                crate::kprintln!("[ONBOARD] header_staged={}", self.headers_staged);
            }
            pair.summarize(self.painted, self.delivered);
            crate::kprintln!("[ONBOARD] transfer={:?}", self.transfer);
            crate::kprintln!("[ONBOARD] transfer_max={}", self.transfer_max);
            crate::kprintln!(
                "[ONBOARD] frame_pixels={} largest_frame={} below_panel={}",
                self.frame_pixels,
                self.largest_frame,
                self.small_frames
            );
            crate::kprintln!(
                "[ONBOARD] selected={} same_slot={} under_ms={}",
                self.selected,
                self.same_slot,
                self.under_ms
            );
            crate::kprintln!("[ONBOARD] marks={:?}", self.marks.counts());
            crate::kprintln!(
                "[ONBOARD] tail turns={} blocks={} completions={} busy={}",
                self.tail.turns, self.tail.blocks, self.tail.completions, self.tail.busy
            );
            let trace_region = pair.sight.as_ref().and_then(|v| v.feed.trace_region());
            let extra = pair.sight.as_mut().map(|v| {
                v.finish();
                [v.image.0, v.result.0, v.journal.0]
            });
            let owned = [
                pair.sensor.0,
                pair.advice.0,
                pair._report.0,
                pair._window.0,
                pair._model.0,
            ];
            let final_counts = sched_sample();
            let [invalid, repeated, concurrent, irq, deferred]: [u64; 5] =
                core::array::from_fn(|i| final_counts[i].wrapping_sub(pair.scheduler_start[i]));
            crate::kprintln!(
                "[ONBOARD] invalid={} double={} concurrent={} irq_declines={} deferred={}",
                invalid,
                repeated,
                concurrent,
                irq,
                deferred
            );
            let ok =
                !pair.bad && pair.masks_seen && invalid == 0 && repeated == 0 && concurrent == 0;
            // Stop is unconditional. Snapshot only an explicitly requested
            // suffix of the retained report after all writers have exited.
            let tail = self
                .finish
                .take()
                .filter(|_| ok && pair.live.iter().all(Option::is_none) && pair.init.is_none())
                .and_then(|(c, extended)| {
                    let tick = pair.stats()?[0];
                    // Pair owns the whole report page until the assignment below.
                    let history = unsafe { History::mapped(pair.report, 4096) }?;
                    if extended {
                        self.end_feed.capture_profile(c, tick, history, true)
                    } else {
                        self.end_feed.capture(c, tick, history)
                    }
                });
            if super::robot_port::servo() && ok && pair.init.is_none() &&
                pair.live.iter().all(Option::is_none) {
                // The producers have retired. All three handles are still held.
                // No per-release I/O is performed by the controller.
                use super::{slide_page::{NetworkCounts,ServoLog,SERVO_COUNT,SERVO_PAGES},vision_feed::trace};
                if shm::page_count(pair._report.0)==Some(SERVO_PAGES) &&
                    shm::phys_base(pair._report.0)==Some(pair.report as u64) &&
                    shm::page_count(pair._model.0)==Some(1) &&
                    shm::phys_base(pair._model.0)==Some(pair.model_report as u64) {
                    if let (Some(log),Some(counts))=unsafe {
                        (ServoLog::mapped(pair.report,SERVO_PAGES as usize*4096),
                         NetworkCounts::mapped(pair.model_report+512,4096-512))
                    } {
                        trace(b'B',&[pair.limits[0],pair.limits[1],MS,SERVO_COUNT as u64]);
                        if let Some(values)=counts.read() {
                            trace(b'N',&values[..16]);
                            // Include the block index so reordering or losing a packet
                            // fails even if every second has exactly the same count.
                            for (index, bins) in values[16..].chunks_exact(10).enumerate() {
                                let mut extension = [0u64; 11];
                                extension[0] = index as u64;
                                extension[1..].copy_from_slice(bins);
                                trace(b'Y',&extension);
                            }
                        }
                        // Recheck the second grant only after all writers retired.
                        // Missing or swapped storage yields an incomplete drain.
                        let continuation = if super::slide_page::HALF_HOUR {
                            pair.sight.as_ref().and_then(|v| {
                                if v.journal.0 == pair._report.0
                                    || shm::page_count(v.journal.0) != Some(SERVO_PAGES)
                                    || shm::phys_base(v.journal.0) != Some(v.book as u64)
                                {
                                    return None;
                                }
                                // SAFETY: Sight retains the full region until below.
                                unsafe { ServoLog::mapped(v.book, SERVO_PAGES as usize * 4096) }
                            })
                        } else { None };
                        let mut dumped=0;
                        for i in 0..SERVO_COUNT {
                            if let Some(values)=log.row_at(continuation, i) { trace(b'K',&values); dumped+=1; }
                        }
                        trace(b'X',&[dumped]);
                        crate::kprintln!("[SERVO] drained={} after_reap=true",dumped);
                        proc::servo_irq_report();
                        super::compositor::scanout_device::retire_flips();
                        // The measured interval has ended and the three writers
                        // are reaped. Do not emit from an IRQ or a live worker.
                        // SAFETY: the same size and physical report base
                        // were checked above. No live writers remain.
                        if let Some(polls)=unsafe {
                            super::slide_page::PollLog::mapped(pair.report,SERVO_PAGES as usize*4096)
                        } {
                            if let Some(count)=polls.count() {
                                crate::kprintln!("[SERVO] polled={} retained={}",count,super::slide_page::POLL_PEAKS);
                                if let Some([seen,tick,a,b,c,d])=polls.delivery() {
                                    crate::kprintln!("[SERVO] delivery={} peak={} marks={} {} {} {}",seen,tick,a,b,c,d);
                                }
                                for i in 0..super::slide_page::POLL_PEAKS {
                                    if let Some(v)=polls.row(i) {
                                        crate::kprintln!("[POLL] {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {}",
                                            i,v[0],v[1],v[2],v[3],v[4],v[5],v[6],v[7],v[8],
                                            v[9],v[10],v[11],v[12],v[13],v[14]);
                                    }
                                }
                            }
                        }
                        if let Some(count)=log.reads() {
                            crate::kprintln!("[SERVO] sampled={} retained={}",count,super::slide_page::READ_PEAKS);
                            if let Some([a,b,c,d,e,f])=log.hint_totals() {
                                crate::kprintln!("[SERVO] hint_work={} {} {} {} {} {}",a,b,c,d,e,f);
                            }
                            for i in 0..super::slide_page::READ_PEAKS {
                                if let Some(values)=log.peak(i) {
                                    crate::kprintln!("[ACQUIRE] {} {} {} {} {} {} {} {}",
                                        i,values[0],values[1],values[2],values[3],values[4],values[5],values[6]);
                                }
                            }
                        }
                    }
                }
            }
            self.pair = None;
            let released = owned
                .iter()
                .chain(extra.iter().flatten())
                .chain(trace_region.iter())
                .all(|id| shm::phys_base(*id).is_none());
            let restored = proc::rt_isolated_cpus() == 2 && proc::set_rt_isolated_cpus(0);
            if let Some(count) = tail.filter(|_| released && restored) {
                self.end_feed.arm(clock());
                crate::kprintln!("[ONBOARD] retained={}", count);
            }
            crate::kprintln!(
                "[ONBOARD] closed clean={} released={} restored={}",
                ok,
                released,
                restored
            );
            return (None, true);
        }
        if pair.stopping || pair.bad {
            return (None, true);
        }
        if !pair.masks_seen {
            return (None, false);
        }
        if pair.sight.is_some() {
            let source = pair.stats();
            if let Some(v) = pair.sight.as_mut() {
                v.tick(pair.limits[0], lab, clock(), source.as_ref())
            }
        }
        let now = clock();
        let paint = now >= self.next;
        let send = self.credit.is_some() && self.sent == self.tx_len;
        if !paint && !send {
            return (None, false);
        }
        let Some(s) = pair.stats() else {
            return (
                None,
                self.last != 0 && now.saturating_sub(self.next) > 24 * MS,
            );
        };
        let now = clock();
        if s[0] == 0 {
            return (None, now > pair.limits[0].saturating_add(24 * MS));
        }
        let Some(frame) = protocol::screen(&s, self.lamp, now) else {
            return (None, true);
        };
        if send {
            // The report mapping stays live for this bounded atomic read.
            if let Some(hist) = unsafe { History::mapped(pair.report, 4096) } {
                let take = if self.extended {
                    protocol::take_archive
                } else {
                    protocol::take_burst
                };
                if let Some(b) = take(
                    &mut self.credit,
                    &s,
                    self.lamp,
                    now,
                    self.painted,
                    pair.masks,
                    hist,
                ) {
                    self.tx = b.data;
                    self.tx_len = b.len;
                    self.sent = 0;
                    // Use only the unused part of this pass. Otherwise a
                    // fresh reply waits behind another full desktop turn.
                    if self.marks.flush(
                        now,
                        &self.tx[..self.tx_len],
                        &mut self.sent,
                        &mut offer,
                    ) {
                        self.delivered += 1;
                    }
                }
            }
        }
        if paint && s[0] > self.last {
            // Credit handling above is independent of the display schedule.
            // Return to the outer loop on a pending publication. No spin and
            // no advance of the consumed tick until a frame has been chosen.
            let arm = pair.limits[0];
            let Some(next) = protocol::next_paint(arm, self.next, s[1], now) else {
                return (None, false);
            };
            self.selected = self.selected.saturating_add(1);
            if s[1] >= next - 4 * super::slide_page::PERIOD {
                self.same_slot = self.same_slot.saturating_add(1);
            }
            if now - s[1] < MS {
                self.under_ms = self.under_ms.saturating_add(1);
            }
            self.next = next;
            self.last = s[0];
            self.drawn_stamp = s[1];
            if let Some(v) = pair.sight.as_mut() {
                v.select(s[0], now)
            }
            (Some(frame), false)
        } else {
            (None, false)
        }
    }
}
