#!/usr/bin/env bash
set -euo pipefail
umask 077
test "$#" = 1
case "$1" in
    clock-sampler) flags=() ;;
    wire-checked) flags=(-C overflow-checks=on -C debuginfo=0) ;;
    wire-optimized) flags=(-O) ;;
    *) exit 2 ;;
esac
cd "$GITHUB_WORKSPACE"
echo "c2beaf70888ebe91aafe77412ec6d05c11c5add380f99b38983eadf2715a5623  tests/robot-stability/run.sh" | sha256sum --check
# Reuse the original exact 752-input assembly and the before/after guard.
source <(sed -n '1,51p' tests/robot-stability/run.sh)
# This independent host calibration has no guest or control outputs.
# Sample only our own single-threaded child. No affinity or scheduler changes.
if [[ "$1" == clock-sampler ]]; then
python3 -I -B - <<'METER'
import bisect, json, os, select, struct, tempfile, threading, time

# Waking delays from run 52649624679, used only to select probe durations.
# The 3376 delay crossed two deadlines. Never count it as two observations.
LAGS = (1421245, 2922844, 1646185, 1299522, 1412741)
N = 200
INTERVAL = 200_000
GAP = 250_000
wall = time.monotonic_ns
cpu = time.thread_time_ns
assert os.geteuid() != 0 and __debug__

def bounds(start, stop, spent, a, b):
    # CPU samples bracket both remote reads. Pessimistically subtract
    # *all* possible worker time outside the two inner sample edges.
    if not (start <= a[0] <= a[1] < b[0] <= b[1] <= stop and spent >= 0):
        raise ValueError("partial coverage")
    if any(x < 0 for x in a+b) or any(y < x for x,y in zip(a[2:], b[2:])):
        raise ValueError("reset")
    low = max(0, spent - (a[1]-start) - (stop-b[0]))
    high = min(spent, b[1]-a[0])
    return low, high, b[2]-a[2]

a, b = (10,11,1,8,4), (91,93,1,9,5)
assert bounds(0,100,100,a,b)==(80,83,0)
assert bounds(0,100,0,a,b)==(0,0,0)
assert bounds(0,100,5,a,(91,93,101,9,5))==(0,5,100)
for left,right in [(a,a),(b,a),(a,(91,101,1,9,5)),(a,(91,93,0,9,5)),
                   (a,(91,93,1,7,5)),(a,(91,93,1,9,3))]:
    try:
        bounds(0,100,10,left,right)
    except ValueError:
        continue
    raise RuntimeError("invalid sample accepted")
print("CLOCK_BOUNDS known=3 rejected=6",flush=True)

def worker(start_fd, finish_fd, output):
    # The worker itself supplies its own thread clock on the private pipe.
    tid=threading.get_native_id()
    assert tid==os.getpid()
    cid=time.pthread_getcpuclockid(threading.get_ident())
    before=cpu()
    probe=time.clock_gettime_ns(cid)
    assert before<=probe<=cpu()
    assert os.write(finish_fd,struct.pack("=ii",tid,cid))==8
    assert select.select([start_fd],[],[],5)[0] and os.read(start_fd,1)==b'1'
    begun=wall()
    results=[]
    for repetition in range(N):
        for i,duration in enumerate(LAGS):
            order=(0,1) if (repetition+i)%2 else (1,0)
            for busy in order:
                start=wall()
                before=cpu()
                t=wall()
                if busy:
                    while wall()-t<duration:
                        pass
                else:
                    time.sleep(duration/10**9)
                u=wall()
                elapsed=cpu()-before
                end=wall()
                assert start<=t and t+duration<=u<=end and 0<=elapsed
                results.append([i,busy,start,t,u,end,elapsed])
                assert end-begun<20*10**9
    output.write(json.dumps(results).encode())
    output.flush()
    assert os.write(finish_fd,b'1')==1
    # Keep the clock valid even if the final sample straddles the done byte.
    assert select.select([start_fd],[],[],5)[0] and os.read(start_fd,1)==b'2'

def observe():
    with tempfile.TemporaryFile() as output:
        go,start=os.pipe()
        finish,complete=os.pipe()
        pid=os.fork()
        if pid==0:
            os.close(start)
            os.close(finish)
            try:
                worker(go,complete,output)
            except BaseException:
                os._exit(2)
            os._exit(0)
        os.close(go)
        os.close(complete)
        try:
            assert select.select([finish],[],[],5)[0]
            tid,cid=struct.unpack("=ii",os.read(finish,8))
            # Only accept the forked child's Linux per-thread scheduler clock.
            assert tid==pid and cid<0 and (~(cid>>3))==pid and (cid&7)==6
            assert time.clock_gettime_ns(cid)>=0
            fd=os.open(f"/proc/{pid}/task/{pid}/schedstat",os.O_RDONLY|os.O_CLOEXEC)
            try:
                assert os.write(start,b'1')==1
                start_ns=wall()
                c0=cpu()
                rows=[]
                read_cost=0
                while not select.select([finish],[],[],0)[0]:
                    a=wall()
                    # Alternate ordering. Both counters use the same outer bracket.
                    if len(rows)%2==0:
                        direct=time.clock_gettime_ns(cid)
                        raw=os.pread(fd,128,0)
                    else:
                        raw=os.pread(fd,128,0)
                        direct=time.clock_gettime_ns(cid)
                    b=wall()
                    assert len(raw)<128 and len(raw.split())==3 and direct>=0
                    rows.append((a,b,*map(int,raw.split()),direct))
                    read_cost+=b-a
                    assert b-start_ns<22*10**9 and len(rows)<=110000
                    time.sleep(INTERVAL/10**9)
                cost=cpu()-c0
                span=wall()-start_ns
                assert os.read(finish,1)==b'1'
                assert os.write(start,b'2')==1
            finally:
                os.close(fd)
        finally:
            os.close(start)
            os.close(finish)
            got,status=os.waitpid(pid,0)
        assert pid==got and os.WIFEXITED(status) and os.WEXITSTATUS(status)==0
        output.seek(0)
        events=json.load(output)
    assert len(events)==N*len(LAGS)*2 and len(rows)>100
    assert all(a[1]<=b[0] and a[2]<=b[2] and a[3]<=b[3] and a[4]<=b[4] and a[5]<=b[5]
               for a,b in zip(rows,rows[1:]))
    return events,rows,cost,span,read_cost

events,rows,cost,span,read_cost=observe()
starts=[r[0] for r in rows]
ends=[r[1] for r in rows]
assert all(a[5]<=b[2] for a,b in zip(events,events[1:]))
def q(a,percent):
    return sorted(a)[(len(a)*percent-1)//100]
read=[r[1]-r[0] for r in rows]
deltas=[b-a for a,b in zip(starts,starts[1:])]
print("OBSERVER_COST",json.dumps(dict(polls=len(rows),cpu_ns=cost,elapsed_ns=span,
    read_wall_ns=read_cost,read_p50_ns=q(read,50),read_p99_ns=q(read,99),
    interval_p50_ns=q(deltas,50),interval_p99_ns=q(deltas,99)),sort_keys=True))
for kind in (0,1):
    for which,lag in enumerate(LAGS):
        used=[]
        samples=[]
        direct_samples=[]
        direct_under=direct_over=direct_zero=direct_stale=0
        only_sched=only_direct=both=0
        zero=stale=low_delta=high_delta=waited=uncertain=0
        for i,busy,start,t,u,end,spent in events:
            if (which,kind)!=(i,busy):
                continue
            used.append(spent)
            lo=bisect.bisect_left(starts,t)
            hi=bisect.bisect_right(ends,u)-1
            if hi<=lo:
                continue
            left,right=rows[lo],rows[hi]
            lower,upper,charged=bounds(start,end,spent,left,right)
            # The clocks are independent. Preserve anomalous brackets.
            if lower>upper:
                uncertain+=1
                continue
            samples.append(charged)
            direct=right[5]-left[5]
            direct_samples.append(direct)
            direct_zero+=int(direct==0)
            direct_stale+=int(direct==0 and lower>=GAP)
            direct_under+=int(direct+GAP<=lower)
            direct_over+=int(direct>=upper+GAP)
            err1=charged+GAP<=lower or charged>=upper+GAP
            err2=direct+GAP<=lower or direct>=upper+GAP
            only_sched+=int(err1 and not err2)
            only_direct+=int(err2 and not err1)
            both+=int(err1 and err2)
            zero+=int(charged==0)
            stale+=int(charged==0 and lower>=GAP)
            low_delta+=int(charged+GAP<=lower)
            high_delta+=int(charged>=upper+GAP)
            waited+=int(right[3]>left[3])
        assert len(used)==N and samples and len(samples)+uncertain<=N
        assert stale<=min(zero,low_delta) and low_delta+high_delta<=len(samples)
        assert direct_stale<=min(direct_zero,direct_under)
        assert only_sched+both==low_delta+high_delta
        assert only_direct+both==direct_under+direct_over
        assert len(samples)==len(direct_samples)>=only_direct+both+only_sched
        print("CLOCK_CASE",json.dumps(dict(
            direct_zero=direct_zero,direct_silent_busy=direct_stale,direct_p50_ns=q(direct_samples,50),
            direct_under_by_250us=direct_under,direct_over_by_250us=direct_over,
            only_sched=only_sched,only_direct=only_direct,both=both,
            kind="busy" if kind else "sleep",request_ns=lag,
            trials=N,covered=len(samples),partial=N-len(samples)-uncertain,clock_disagreement=uncertain,
            cpu_p50_ns=q(used,50),cpu_p99_ns=q(used,99),charged_p50_ns=q(samples,50),zero=zero,
            silent_busy=stale,under_by_250us=low_delta,over_by_250us=high_delta,wait_updates=waited),
            sort_keys=True))
print("PROBE_COMPLETE own_thread_clock=1 paired=1000 conditions=10 cadence_target_ns=200000 original_cause=unknown")
METER
check_inputs
echo "752 inputs verified after $1"
exit 0
fi
echo "35494953683eec3511d2f190b1173cc2c7f271f4e413e202a7307bccb33874bf  telemetry.rs" | sha256sum --check
export LAB_COUNT_CAPTURE="$out/count_latch.rs"
export LAB_EDGE_WAIT="$out/edge_wait.rs"
export LAB_FREQ_POLICY="$out/frequency_policy.rs"
export LAB_CALIBRATION_PATH="$out/calibration_path.rs"
export ARM_LEASE_SOURCE="$out/arm_lease.rs"
export AFFINITY_SOURCE="$out/affinity.rs"
python3 -I -B - <<'PY'
import os, hashlib
from pathlib import Path
src=Path("revision-f/source/kernel/src/desktop/onboard.rs").read_text()
assert src.count("fn affinity_fault(")==1
assert src.count("if affinity_fault(t.cpu_mask, 2 << i, self.masks_seen, id.captured, now)")==1
assert "if now >= self.limits[1]" in src and "start < self.limits[1]" in src
assert "clock().checked_add(3000 * MS)" in src
body=src[src.index("pub fn service(&mut self, lab: bool)"):]
assert body.count("protocol::fifo_turn(")==1 and body.count("&mut offer")==2
tail=src[src.index("pub fn presented(&mut self, transferred: usize, window: super::wm::WinId)"):src.index("pub fn service(&mut self, lab: bool)")]
assert tail.count("super::wm::client_region_visible(window, super::robot_view::CAMERA_BAND)")==1
assert tail.count("v.feed.present_panel(self.last, now, visible);")==1
assert tail.count("self.tail.drain(")==1 and tail.count("port.chunk(")==1
assert tail.index(".presented(now, self.drawn_stamp, self.last, self.painted)") < tail.index("self.tail.drain(")
assert all(x in tail for x in ["transferred > 0", "self.uart", "onboard() == 1", "p.sight.is_some()", "p.masks_seen", "!p.stopping", "!p.bad", "p.limits[0] <= now", "now < p.limits[1]"])
assert "port.read(" not in tail and "self.credit" not in tail and "self.tx =" not in tail
first=body.index("&mut offer")
packed=body.index("self.tx = b.data;")
second=body.rindex("&mut offer")
assert first < packed < second < body.index("if paint && s[0] > self.last")
assert body.count("port.chunk(")==2  # retired tail and one shared live sink
assert body.count("self.delivered += 1;")==2
a=src.index("fn affinity_fault(")
b=src.index("\n}",a)+2
code=src[a:b]
i=src.index("fn stage_open(")
code+="\n"+src[i:src.index("\n}",i)+2]+"\n"
i=src.index("fn desk_turn(")
code+="\n"+src[i:src.index("\n}",i)+2]+"\n"
boot=src[src.index("pub fn prepare("):src.index("pub fn service(")]
assert src.count("struct PreflightPoll {")==src.count("impl PreflightPoll {")==1
i=src.index("struct PreflightPoll {")
code+="\n"+src[i:src.index("\n}",src.index("impl PreflightPoll {",i))+2]+"\n"
assert boot.count("let timed = lab && super::robot_port::servo() && super::robot_port::vision();")==1
assert boot.count("let mut wait = PreflightPoll::new(clock(), timed);")==1
assert boot.count("while let Some(service) = wait.poll(clock()) {")==1
assert boot.index("if service {") < boot.index("let _ = self.service(lab);") < boot.index("pair.revoke();")
assert boot.count("let _ = self.service(lab);")==1
assert "if pair.stopping || pair.masks_seen || pair.desktop_turns[0]!=0 {\n                    return;" in boot
assert src.count("match desk_turn(")==1 and src.count("desktop_turns: [0;2],")==1
session=Path("revision-f/source/kernel/src/desktop/session.rs").read_text()
assert session.index("s.robot.prepare();")<session.index('crate::kprintln!("{}", READY_MARKER);')<session.index("super::assistant_window::start_transport();")<session.index("let painted = s.robot.service(s.info, now);")<session.index("let _transferred = compositor::present();")
activation=src[src.index("fn maintain("):]
assert activation.index("&& self.masks == [2, 4]")<activation.index("let [Some(ctrl), Some(model), _] = self.live")<activation.index("match desk_turn(")<activation.index("Some(false) => return false,")<activation.index("let group_deadline=self.limits[1];")<activation.index("let start = clock();")
assert "(self.desktop_turns[0]==0 || start >= now)" in activation
assert activation.index("if pair.maintain(now)")<activation.index("pair.receipt.take()")<activation.index("[ONBOARD] desk_turns=")<activation.index("pair.summarize(")
assert activation.index("if now >= self.limits[1]")<activation.index("if affinity_fault(")<activation.index("&& stage_open(")<activation.index("&& self.masks == [2, 4]")<activation.index("let group_deadline=self.limits[1];")<activation.index("start < self.limits[1]")<activation.index("self.limits[0] = start + 20 * MS;")
proc=Path("revision-f/source/kernel/src/proc.rs").read_text()
for token in ["const LAB_WORKERS: u32 = ", "fn lab_bsp_budget(", "fn lab_bsp_tick(", "fn lab_bsp_poll(", "fn lab_bsp_window(", "fn lab_bsp_coast(", "fn lab_bsp_measure(", "fn lab_bsp_bin(", "fn lab_bsp_sample(", "fn lab_queue_probe(", "fn lab_queue_clear(", "fn lab_idle_allowed(", "fn lab_ticks_advanced(", "fn lab_wait_rank(", "fn lab_loaded(", "fn lab_keep_running("]:
    assert proc.count(token)==1
    i=proc.index(token)
    j=proc.index(";",i)+1 if token.startswith("const ") else proc.index("\n}",i)+2
    code+="\n"+proc[i:j]+"\n"
code+="\nuse core::sync::atomic::{AtomicU32,Ordering};\n"
for token in ["static LAB_IRQ_OWNER:", "fn lab_irq_revoke(", "fn lab_irq_admit(", "fn lab_irq_skip(", "fn lab_renewable(", "fn lab_continue_slice(", "fn lab_deferred_ack("]:
    assert proc.count(token)==1
    i=proc.index(token)
    j=proc.index(";",i)+1 if token.startswith("static ") else proc.index("\n}",i)+2
    code+=proc[i:j]+"\n"
for change in ["t.kill_requested = true;", "t.resident_hold_cpu = match cpu {", "t.sched_class = class;", "let was_resident = t.run_cpu;", "RT_ISOLATED_CPUS.store(0,", "RT_ISOLATED_CPUS.store(mask,"]:
    assert proc.count(change)==1 and proc[:proc.index(change)].rstrip().endswith("lab_irq_revoke();")
for change in ["sched().current = tid;", "sched().current = IDLE_TID;"]:
    assert proc.count(change)==1 and proc[:proc.index(change)].rstrip().endswith("if this_cpu()==1 { lab_irq_revoke(); }")
assert proc.count("t.affinity = mask;")==2
assert proc.count("t.sched_class =")==2 and "t.sched_class = sched_model::SchedClass::Normal;" in proc
assert "p.present && p.sched_class.is_rt()" in proc
assert "t.affinity,t.assigned_cpu,t.run_cpu,t.kill_requested,t.resident_hold_cpu,peer" in proc
assert "(!super::robot_port::servo() || idle.enable_servo_irq())" in src
irq=proc[proc.index("pub fn irq_preempt("):]
assert irq.index("lab_irq_skip(")<irq.index("let mut sg = lock_sched()")<irq.index("lab_irq_refresh(&mut sg,current)")<irq.index("sched_model::preemption_decision_with_class(")
assert proc.index("LAB_IRQ_OWNER.swap(u32::MAX")<proc.index("WAIT_ACTIVE.store(0,")
vision=Path("revision-f/source/user/m1_ai_worker/src/vision.rs").read_text()
wire=Path("revision-f/source/user/shared/vision_wire.rs").read_text()
assert "sleep_ticks(camera_wait_ticks(lease.lab, lease.arm, ns, observed, published))" in vision
assert "if pause || ns < lease.arm" in vision and "lease.live(ns)" in vision and "camera.confirms(id)" in vision
assert "let seq = (now - self.armed_at) / PERIOD + 1;" in Path("revision-f/source/kernel/src/desktop/vision_feed.rs").read_text()
assert vision.count("let pause = vision_fault_pause(servo, lease.lab, lease.arm, ns);") == 1
assert vision.index("if servo != lease.servo()") < vision.index("if !lease.live(ns)") < vision.index("let pause = vision_fault_pause(") < vision.index("if pause || ns < lease.arm") < vision.index("let observed = camera.sequence()")
assert "mode == \"vision-khz\"" in Path("revision-f/source/user/m1_ai_worker/src/main.rs").read_text()
i=vision.index("fn camera_wait_ticks(")
assert "pub const PERIOD: u64 = 33_333_333;" in wire
code+=vision[i:vision.index("\n}",i)+2]+"\n"
code+=vision[vision.index("// camera tail begin"):vision.index("// camera tail end")]+"\n"
assert vision.index("let observed = camera.sequence()")<vision.index("match camera_rest(")<vision.index("CameraRest::Park(ticks) =>")<vision.index("match tail_wait(")
assert vision.index("if !lease.live(ns)")<vision.index("let observed = camera.sequence()")<vision.index("match tail_wait(")<vision.index("CameraIdle::Revoked => break")<vision.index("sleep_ticks(camera_wait_ticks(")<vision.index("camera.newer(seen, &mut pixels)")<vision.index("!camera.confirms(id)")
assert "||camera.sequence(),||lease.live(ns)" in vision
wait=proc[proc.index("fn idle_spin() {"):]
wait=wait[:wait.index("\n}")]
assert wait.index('asm!("cli"') < wait.index("let runnable =") < wait.index("runq_has_runnable_for") < wait.index("if !runnable && tick_now() == before") < wait.index('asm!("sti", "hlt"') < wait.index("LAB_RESUMES")
assert wait.index("if runnable {") < wait.index("if tick_now() >= deadline") < wait.index("lab_bsp_sample(") < wait.index("for _ in 0..IDLE_PAUSES")
assert wait.count("lab_bsp_sample(budget,before,||slot.ticks(),crate::arch::x86_64::apic::rdtsc,")==1
assert proc.count("lab_bsp_poll(budget,tick,limit,")==1 and proc.count("lab_bsp_tick(tick,width,&mut read,counts)")==1
assert proc.count("let quiet=lab_bsp_coast(budget,tick,read,||{")==1
assert proc.count("fn lab_bsp_dump()")==1 and proc.count("lab_bsp_dump();")==1
assert proc.index("let servo=LAB_IRQ_OWNER.swap(")<proc.index("lab_bsp_dump();")
assert proc.count("BSP_GRID.store(now.checked_add(20_000_000).unwrap_or(0)")==1
assert proc.count("lab_bsp_note(stamp);")==1 and wait.index("if quiet {")<wait.index("lab_bsp_note(stamp);")
assert "idle.arm(start)" in activation and "self.limits[0] = start + 20 * MS;" in activation
assert wait.index("runq_has_runnable_for(")<wait.index("lab_bsp_sample(")<wait.index("if stops[1]==1 {")<wait.index("lab_queue_probe(")
assert wait.count("lab_queue_probe(")==wait.count("slot.reschedule_pending()")==1
assert "lab_queue_probe(before,stamp,budget,||slot.ticks()," in wait
assert "slot.timer_running(),slot.reschedule_pending()" in wait
assert wait.count("take_reschedule()")==1 and wait.index("take_reschedule()")<wait.index("if runnable {")
assert proc.count("lab_queue_report();")==1
assert proc.index("LAB_IRQ_OWNER.swap(u32::MAX")<proc.index("lab_queue_report();")
assert proc.count("lab_bsp_measure(budget,tick,256,8,read,clock,counts,stops)")==1
assert proc.count("lab_bsp_measure(budget,tick,32,64,read,clock,counts,stops)")==1
assert wait.count('asm!("sti", "hlt"')==1 and 'if cpu==0 && mask==LAB_WORKERS' in wait
assert "self.limits[2] != 0 && self.sight.is_some()" in src
assert src.index("clock().checked_add(3000 * MS)") < src.index("LabIdle::start(clock())") < src.index("let (ctrl, _)") < src.index("idle.arm(start)") < src.index("self.limits[0] = start + 20 * MS")
assert src.count("self.check_loading()?;")==3
assert proc.index("let Some(resumed) = lab_loaded") < proc.index("self.initial = current;") < proc.index("WAIT_ACTIVE.store(1,")
assert "self.idle.take()" in src and "!idle.healthy(now)" in src and "!idle.finish()" in src
release=proc[proc.index("pub(crate) fn finish(&mut self) -> bool {"):]
assert release.index("LAB_IDLE.swap(0,") < release.index("smp::reschedule(2)") < release.index("smp::reschedule(3)")
deferred=proc[proc.index("pub fn deferred_preemption_owed()"):]
deferred=deferred[:deferred.index("\n}")]
assert deferred.index("sched_model::deferred_switch_allowed") < deferred.index("if !owed") < deferred.index("let peer = table.iter()") < deferred.index("let keep = lab_keep_running(")
assert "other.present" in deferred and "cpu_admits_class(other.affinity, 1, other.sched_class, isolated)" in deferred
assert "LAB_IDLE.load(Ordering::Acquire) != LAB_WORKERS" in deferred and "current.kill_requested" in deferred
local=Path("revision-f/source/kernel/src/percpu/mod.rs").read_text()
observe=local[local.index("pub(crate) fn reschedule_pending("):]
observe=observe[:observe.index("\n    }")]
assert observe.count("self.need_resched.load(Ordering::SeqCst)")==1 and ".swap(" not in observe and "store(" not in observe
assert deferred.index("let mut sg = lock_sched()")<deferred.index("let peer =")<deferred.index("let any_other_rt=")<deferred.index("lab_irq_admit(")<deferred.index("lab_renewable(")<deferred.index("percpu::current().reschedule_pending()")<deferred.index("LAB_IRQ_OWNER.compare_exchange(")<deferred.index("let used=bill_ticks(")<deferred.index("t.slice_overruns=")<deferred.index("LAB_IN_PLACE.fetch_add(")
assert all(word not in deferred for word in ["take_reschedule(", "drop(", "return_to_scheduler(", "save_syscall_frame(", "request_reschedule("])
assert "current.kill_requested,current.resident_hold_cpu,peer || any_other_rt" in deferred
assert "current.assigned_cpu,current.run_cpu," in deferred and "if used>=SLICE_TICKS" in deferred
assert deferred.index("LAB_CHARGED.fetch_add(")<deferred.index("lab_continue_slice(")<deferred.index("let count = if keep")
committed=proc[proc.index("pub fn preempt_at_syscall_exit("):]
committed=committed[:committed.index("\n}")]
assert committed.index("save_syscall_frame(tid, frame, ret_rax)")<committed.index("let mut sg = lock_sched()")<committed.index("let was_running=t.present && t.state==ThreadState::Running;")<committed.index("t.state = ThreadState::Runnable;")<committed.index("sched().preemptions =")<committed.index("if was_running && t.state==ThreadState::Runnable")<committed.index("reschedule_pending()")<committed.index("LAB_DEFER_SEEN.fetch_add(")<committed.index("let solo=lab_irq_admit(")<committed.index("lab_deferred_ack(")<committed.index("||percpu::current().take_reschedule()")<committed.index("LAB_DEFER_ACK.fetch_add(")<committed.index("return_to_scheduler();")
assert committed.count("take_reschedule(")==1 and committed.count("return_to_scheduler();")==1 and "drop(" not in committed and "return;" not in committed
assert "p.sched_class.is_rt() ||" in committed and "sched_model::cpu_admits_class(p.affinity,1,p.sched_class,isolated)" in committed
assert "owner.assigned_cpu,owner.run_cpu,owner.kill_requested,owner.resident_hold_cpu,peer" in committed
assert "LAB_DEFER_ACK.store(0," in proc and "LAB_DEFER_SEEN.store(0," in proc
assert "self.need_resched.swap(false, Ordering::SeqCst)" in local
mid=deferred[deferred.index("lab_continue_slice("):deferred.index("let count = if keep")]
assert mid.index("reschedule_pending()")<mid.index("LAB_IRQ_OWNER.compare_exchange(")<mid.rindex("reschedule_pending()")<mid.index("LAB_MID_COUNT.fetch_add(")<mid.index("return false;")
assert not any(k in mid for k in ("start_tick", "bill_ticks(", "slice_overruns", "LAB_CHARGED", "take_reschedule(", "threads("))
ctrl=Path("revision-f/source/user/m1_rt_ctrl/src/live.rs").read_text()
ordinary=ctrl[ctrl.index("'run: loop {"):]
assert ordinary.index("let sensed = input") < ordinary.index("let now = if vision") < ordinary.index("grid.release_after_sample") < ordinary.index("history.record(") < ordinary.index("source.note_delay(") < ordinary.index("watch.published(")
assert ctrl.index("preflight(input.as_ref()") < ctrl.index("bus::Lease::open(") < ctrl.index("if lease.servo()")
assert ctrl.index("preflight(input.as_ref()") < ctrl.index("rehearse_timing()") < ctrl.index("bus::Lease::open(")
assert ctrl.index("if lease.servo()") < ctrl.index("has_lead(lease.arm,before,12*MS)") < ctrl.index("preflight(v,&rx,Some(&lease))") < ctrl.index("let mut due=lease.arm;")
assert "if !lease.live(wake) || !has_lead(lease.arm,wake,4*crate::slide_page::MS)" in ctrl
j=ctrl.index("fn has_lead(")
code+=ctrl[j:ctrl.index("\n}",j)+2]+"\n"
assert ctrl.index("let (sample,next,now)=receive_step") < ctrl.index("Release::at(due,now)") < ctrl.index("let (end,sent,stages)=publish_step(")
sample=ctrl[ctrl.index("fn receive_step("):]
sample=sample[:sample.index("\n}")]
assert sample.count("read_stamp()")==4
assert sample.index("let start=read_stamp()") < sample.index("v.observation()") < sample.index("let vision=read_stamp()") < sample.index("bus::newest(")
assert sample.index("bus::newest(") < sample.index("let advice=read_stamp()") < sample.index("let now=clock_ns()") < sample.index("*marks=[start,vision,advice,read_stamp()]")
lab=ctrl[ctrl.index("if lease.servo()"):ctrl.index("'run: loop {")]
assert lab.index("let (end,sent,stages)=publish_step(") < lab.index("due=edge.next_ns;") < lab.index("peaks.note(") < lab.index("peaks.seal(") < lab.index("tx.socket.close()")
assert lab.count("peaks.note(")==1 and "kprintln!" not in lab
assert lab.index("let start=userlib::rdtsc()")<lab.index("let t=clock_ns()")<lab.index("if !lease.live(t)")<lab.index("if t>=due")<lab.index("servo_wait_cycles(polls[0],due-t)")<lab.index("for _ in 0..16")<lab.rindex("if !lease.live(t)")<lab.index("if !poll_again(")<lab.index("let mut marks")
assert lab.index("let far=distant_hint(due-t,polls[0]);") < lab.index("let mut probe=next_hint_group(far,0,cycles,polls[0]);") < lab.index("for _ in 0..16") < lab.rindex("if !lease.live(t)") < lab.index("groups+=1;") < lab.index("if groups<probe { continue; }") < lab.index("let counter=userlib::rdtsc();") < lab.index("if !poll_again(") < lab.index("probe=next_hint_group(far,groups,cycles-(counter-start),polls[0]);") < lab.index("peaks.note_wait(far,groups,reads);")
assert lab.index("let counter=userlib::rdtsc();") < lab.index("reads+=1;") < lab.index("if !poll_again(")
assert lab.count("probe=paced_probe(")==1 and lab.count("let runway=hint_runway(")==1
assert lab.index("let runway=hint_runway(polls[0],due-t);")<lab.index("let mut probe=next_hint_group(")
assert lab.index("if !poll_again(")<lab.index("peak_cost=hint_group_cost(peak_cost,last_read,counter,groups-at_group);")<lab.index("at_group=groups;")<lab.index("last_read=counter;")<lab.index("probe=next_hint_group(far,groups,")<lab.index("let left=runway.saturating_sub(counter-start);")<lab.index("probe=paced_probe(far,groups,probe,left,peak_cost,polls[0]);")<lab.index("peaks.note_wait(")
assert lab[lab.index("let runway="):lab.index("peaks.note_wait(")].count("userlib::rdtsc()")==1
assert src.index("log.reads()") < src.index("log.hint_totals()") < src.index("[SERVO] hint_work=") < src.index("log.peak(i)")
assert lab.index("let a=read_stamp();") < lab.index("let t=clock_ns();") < lab.index("let b=read_stamp();")
assert lab.index("if !lease.live(t)") < lab.index("if t>=due") < lab.index("let reserve=reserve_due(wake,due)")
assert lab.index("let (end,sent,stages)=publish_step(") < lab.index("let after=read_stamp();") < lab.index("rank.note(") < lab.index("rank.seal(") < lab.index("tx.socket.close()")
assert src.index("trace(b'X',") < src.index("polls.count()") < src.index("polls.row(i)") < src.index("[POLL]")
assert lab.index("let reserve=reserve_due(wake,due)")<lab.index("receive_step(v,&rx,wake,reserve,")<lab.index("if !lease.live(now)")<lab.index("Release::at(due,now)")
assert lab.index("edge.skipped+u64::from(overrun),reserve)?") < lab.index("due=edge.next_ns;")
assert "optional_advice(reserve,||bus::newest(rx,wake,buf))?" in sample
assert "let inhibit=lost | u64::from(reserve);" in ctrl
assert ctrl.index("v.step(sample,rail,now,skipped,polls,Some(inhibit))") < ctrl.index("let flags=diagnostic_flags(rail.data[5],rail.speed,reserve)") < ctrl.index("tx.publish_polled(")
assert "now,sent,end,d[2],d[3],flags,d[6]" in ctrl and "let reserve=index%2==1;" in ctrl
assert src.index("pair.live.iter().all(Option::is_none)") < src.index("trace(b'X',") < src.index("log.reads()") < src.index("log.peak(i)") < src.index("[ACQUIRE]")
assert "seen.is_some()" in ctrl and "let mut shadow=" in ctrl and "r[6]!=0" in ctrl
inputs=Path("revision-f/source/user/m1_rt_ctrl/src/vision.rs").read_text()
bus_src=Path("revision-f/source/user/shared/slide_bus.rs").read_text()
assert bus_src.count("pub struct Lease {")==1
assert ctrl.index("rehearse_timing()") < ctrl.index("rail.data[31] = READY;") < ctrl.index("bus::Lease::open_with_wait(") < ctrl.index("startup[2] = clock_ns();")
assert ctrl.index("startup[5] = clock_ns();") < ctrl.index("'ticks: while") < ctrl.index("rank.seal(") < ctrl.index("maps.seal_startup(")
with Path(os.environ["ARM_LEASE_SOURCE"]).open("x") as f:
    f.write(bus_src[bus_src.index("pub struct Lease {"):])
topic=next(s for s in bus_src.splitlines() if s.startswith("pub const CDR:"))
assert ctrl.count("frame_preflight(")==2 and ctrl.count("frame_preflight()?;")==1
assert ctrl.index("preflight(input.as_ref()") < ctrl.index("frame_preflight()?;") < ctrl.index("rehearse_timing()") < ctrl.index("rail.data[31] = READY;") < ctrl.index("bus::Lease::open(")
assert "frame_preflight" not in ctrl[ctrl.index("bus::Lease::open("):]
code+="pub mod vision {\n"+inputs[inputs.index("use crate::{"):inputs.index("use aios_bus::sys::Mapping;")]+inputs[inputs.index("pub struct Input<'a> {"):]+"\n}\n"
code+="pub mod frame_harness {\nuse super::{diagnostic_flags, slide_cdr, slide_control::Rail, slide_page::{History, Report}};\n"
code+="mod bus { "+topic+" }\n"
for signature in ("fn publish_step(", "fn frame_preflight("):
    i=ctrl.index(signature)
    fn=ctrl[i:ctrl.index("\n}",i)+2]
    assert not any(x in fn for x in ("Mapping::", "Lease::", "sys::", "userlib::", "static mut", "sleep_ticks"))
    code+=("pub(super) " if "frame_preflight" in signature else "")+fn+"\n"
code+="""
    use std::cell::Cell;
    thread_local! {
        static INDEX: Cell<usize> = const { Cell::new(0) };
        static TIMES: Cell<[u64;20]> = const { Cell::new([0;20]) };
    }
    fn read_stamp() -> u64 { 0 }
    fn clock_ns() -> u64 {
        let i = INDEX.get();
        INDEX.set(i+1);
        TIMES.get()[i]
    }
    pub fn run(times: [u64;20]) -> (Result<(),isize>, usize) {
        TIMES.set(times);
        INDEX.set(0);
        (frame_preflight(), INDEX.get())
    }
}
"""
model=Path("revision-f/source/user/m1_ai_worker/src/live.rs").read_text()
assert model.count("fn model_wait_ticks(")==1
assert model.count('option_env!("MEOW_OS_M1_LAB_PROFILE")') == 1
assert model.count("let window = Window::configured(") == 1
assert ctrl.index("if !book.virgin(polls)")<ctrl.index("preflight(input.as_ref()")<ctrl.index("bus::Lease::open(")
warm=model[model.index("let fast=lease.servo();"):model.index("let mut inference=")]
assert warm.index("if fast {")<warm.index("before>=lease.arm")<warm.index("scratch.propose(")<warm.index("after>=lease.arm")
assert "!lease.live(after)" in warm and "publish" not in warm and "counts[" not in warm
begin=model.index("fn wait_notification(")
code+=model[begin:model.index("\n}",begin)+2]+"\n"
idle=model[model.index("if fast {",model.index("if rx.latest_seq() <= seen")):model.index("if schedule.park(now)")]
assert "wait_notification(||rx.region().notify()!=hint, ||lease.live(now));" in idle
assert idle.count("continue;")==1 and "clock_ns" not in idle and "sleep_ticks" not in idle
cycle=model[model.index("let mut seen = 0;"):]
assert cycle.index("let now = clock_ns();")<cycle.index("if !lease.live(now)")<cycle.index("!window.permits(now, now)")<cycle.index("if rx.latest_seq() <= seen")<cycle.index("bus::newest(")
start=src.index("fn closing_capture(")
code+="mod closing {pub "+src[start:src.index("\n}",start)+2]+"}\nuse closing::closing_capture;\n"
assert src.count("self.disarm(true);")==1 and src.count("self.disarm(false);")==1
assert 'fn revoke(&mut self) {\n        self.disarm(false);' in src
assert src.index("if now >= self.limits[1]")<src.index("self.disarm(true);")<src.index("for i in 0..self.live.len()")
close=src[src.index("fn disarm("):src.index("fn maintain(")]
assert close.index("self.limits[3] = 1;")<close.index("self.publish_window();")<close.index("if natural && closing_capture")<close.index("let state=self.stats();")<close.index("let now=clock();")<close.index("if closing_capture(self.limits,now")<close.index("v.tick(")<close.index("idle.finish()")
assert src.index('trace(b\'X\',')<src.index('proc::servo_irq_report();')
app=Path("revision-f/source/kernel/src/arch/x86_64/apic.rs").read_text()
idx=app.index("fn lab_poll_gap(")
code+=app[idx:app.index("\n}",idx)+2]+"\n"
policy=Path("revision-f/source/kernel/src/arch/x86_64/boot_policy.rs").read_text()
idx=policy.index("pub fn wait_for_pit(")
code+="mod lab_original_pit { #[derive(Debug,PartialEq,Eq)] pub enum Refusal { PitZero, PitBadStatus, PitTimeout, BadCalibration }\n"+policy[idx:policy.index("\n}",idx)+2]+"\n}\n"
idx=app.index("#[derive(Default)]\nstruct LabPhase {")
code+=app[idx:app.index("fn lab_count_latch()",idx)]+"\n"
with Path(os.environ["LAB_COUNT_CAPTURE"]).open("x") as f:
    f.write(app[app.index("fn lab_count_latch()"):app.index("fn lab_pit_wait(")])
gap=app[app.index("fn lab_pit_wait("):app.index("fn lab_calibrate(")]
assert gap.index("super::boot_policy::wait_for_pit(")<gap.index("lab_poll_gap(reference_hz, rdtsc)")<gap.index("out8(PIT_COMMAND, 0xE2)")<gap.index("in8(PIT_CHANNEL0)")<gap.index("}, 200_000);")
assert gap.count("in8(")==1 and gap.count("return 0;")==1 and app.count("}, 200_000);")==2
assert gap.index("let pre = lab_stamp()")<gap.index("out8(PIT_CHANNEL0, (ticks >> 8)")<gap.index("let post = lab_stamp()")
assert gap.index("let edge = lab_stamp()")<gap.index("out8(PIT_COMMAND, 0xE2)")<gap.index("let latched = lab_stamp()")<gap.index("in8(PIT_CHANNEL0)")
with Path(os.environ["LAB_EDGE_WAIT"]).open("x") as f:
    f.write(gap)
idx=app.index("fn lab_span(")
code+=app[idx:app.index("\n}",idx)+2]+"\n"
idx=app.index("fn lab_choose_clock(")
code+=app[idx:app.index("\n}",idx)+2]+"\n"
pit=app[app.index("fn lab_calibrate("):app.index("pub fn bus_hz()")]
assert pit.count("super::boot_policy::calibration_frequencies(")==2
assert gap.index("let status = in8(PIT_CHANNEL0)")<gap.index("0x30 => {")<gap.index("!observe(post, latched)")<gap.index("0xb0 => high")
assert pit.index("phase.observe(prior.1, post, stamp, lab_count_latch)")<pit.index("lab_span(start, end, edges)")<pit.index('phase.fit(edges).ok_or_else(|| fail("phase"))?')<pit.index('lab_choose_clock(centers).ok_or_else(|| lab_reject("center-agreement", 3, 384, bad))?')
assert pit.index('lab_choose_clock(centers).ok_or_else(|| lab_reject("center-agreement", 3, 384, bad))?')<pit.index('lab_choose_clock(samples).ok_or_else(|| lab_reject("phase-agreement", 3, 384, bad))?')
assert pit.index("outer[i] = super::boot_policy::calibration_frequencies(")<pit.index("lab_span(start, end, edges)")<pit.index('lab_choose_clock(outer).ok_or_else(|| lab_reject("raw-agreement", 3, 384, bad))?')<pit.index('lab_choose_clock(samples).ok_or_else(|| lab_reject("phase-agreement", 3, 384, bad))?')
# Keep the calibration, publication and refusal branches byte for byte.
stage=app[app.index("fn lab_calibrate("):app.index("fn lab_extended_rate(")]
assert stage.count('option_env!("AIOS_B146_SIM_PIT")')==3
assert stage.count("lab_reject(")==10 and stage.count("CALIBRATED.store(true")==1
with Path(os.environ["LAB_CALIBRATION_PATH"]).open("x") as f:
    extra=app[app.index("fn lab_extended_rate("):app.index("/// The measured APIC bus frequency")]
    assert stage.count("lab_program_rate(bus, tsc)")==1
    assert extra.count('option_env!("MEOW_OS_M1_LAB_PROFILE")')==1 and extra.count("lab_reject(")==1
    assert extra.count("lab_extended_rate(prior, lab_stamp, lab_count_latch)")==1
    assert stage+extra==app[app.index("fn lab_calibrate("):app.index("/// The measured APIC bus frequency")]
    f.write(stage+extra)
freq=policy.index("pub fn calibration_frequencies(")
with Path(os.environ["LAB_FREQ_POLICY"]).open("x") as f:
    f.write(policy[freq:policy.index("\n}",freq)+2]+"\n")
# Validate the exact public log decoder before any guest runs.
import re
text=Path("nv_monitor.py").read_text()
start=text.index("def pit_record(raw, long_clock=False):")
stop=text.index("    pit_bound_controls(make)\n",start)+len("    pit_bound_controls(make)\n")
section=text[start:stop]
assert hashlib.sha256(section.encode()).hexdigest()=="d13b86c687651aa0f97292d966260cd6f35839586c0d326d932d310ad6ca41c0"
def check_edge(valid,reason):
    if not valid: raise RuntimeError(reason)
import ast
def check_module(source):
    ns={}
    for node in ast.parse(source).body:
        if isinstance(node,(ast.ClassDef,ast.FunctionDef,ast.AsyncFunctionDef)):
            if node.name in ns:
                raise ValueError(node.name)
            ns[node.name]=node
    return ns
definitions=check_module(text)
assert text.count("def long_clock_controls(make):")==1
try:
    check_module(text.replace("def long_clock_controls(make):","def long_controls(make):"))
except ValueError as err:
    assert err.args==("long_controls",)
else:
    raise AssertionError("duplicate monitor helper accepted")
assert text.count("    long_controls()\n")==1 and text.count("    long_clock_controls(make)\n")==1
helpers=["placement","long_survey","long_controls","servo_placement","balanced_services"]
cpu="\n\n".join(ast.get_source_segment(text,definitions[k]) for k in helpers)+"\n"
assert hashlib.sha256(cpu.encode()).hexdigest()=="910031fdbd2ca6574f85aab45e2c71dd4cda6ad8bd04092d2b8cbf8a08a7d866"
ns={"need":check_edge,"re":re}
exec(compile(cpu,"survey_fixtures","exec"),ns)
survey=ns["long_controls"]
exec(compile(section,"checked_clock_receipts","exec"),ns)
assert ns["long_controls"] is survey and ns["long_clock_controls"] is not survey
ns["pit_controls"]()
ns["long_controls"]()
print("CLOCK_NAMESPACE cpu=1 clock=1 duplicate_refused=1")
timer_full=text[text.index('def full_timer(raw,'):text.index('def timer_samples(raw,')]
assert hashlib.sha256(timer_full.encode()).hexdigest()=="33e9de87977ff2593a1d4a47043d3cd02f768a20b5b427c6f1bd7c7e5bb16822"
exec(compile(timer_full,"whole_timer","exec"),ns)
ns["full_timer_controls"]()
assert text.count('print("IRQ_FULL",*full_timer(raw,count,total,intervals),flush=True)')==1
failure_probe=text[text.index("def with_cpu_report("):text.index("def operate(")]
assert hashlib.sha256(failure_probe.encode()).hexdigest()=="89bce37fd934bb28e57e783cc3d8bdd670b9ed9170d4437b4115b5c0d6f0be5d"
assert text.count("with_cpu_report(run_guest, report_cpu)")==1
exec(compile(failure_probe,"failure_reporting","exec"),ns)
ns["check_cpu_report"]()
seconds=text[text.index('def unpack_seconds('):text.index('def audit_controls():')]
assert hashlib.sha256(seconds.encode()).hexdigest()=="7b3de92a2a62370d0cc91beec30f456d651dc464d2ef352e011cf249be40c7b4"
original_seconds=seconds[:seconds.index('def full_rate(')]+seconds[seconds.index('def check_seconds('):]
assert hashlib.sha256(original_seconds.encode()).hexdigest()=="98221362e5bf782dc0f49dfe0819546b444f21c155ea55f24724eb34c5a9ea1a"
exec(compile(seconds,"neural_seconds","exec"),ns)
ns["check_seconds"]()
ns["full_rate_controls"]()
assert text.count("neural = full_rate(per_sec, m[0], m[13])")==1
assert text.count('print("PIT_BOUNDS",*pit_bounds(raw,True),flush=True)')==1
assert "const WINDOW: u16 = 47_727;" in pit and "for (i, pair) in samples.iter_mut().enumerate()" in pit
assert pit.index("lab_pit_wait(WINDOW, prior.1,")<pit.index("if remaining == 0")<pit.index('lab_choose_clock(samples).ok_or_else(|| lab_reject("phase-agreement", 3, 384, bad))?')<pit.index("pit_wait(CAL_WINDOW_TICKS)")<pit.index('option_env!("AIOS_B146_SIM_PIT")')<pit.index('Some("paced-40ms-v2") if remaining != 0')<pit.index("BUS_HZ.store(bus_hz,")
assert "None => (bus_hz, tsc_hz)," in pit and "}, 200_000);" in app
package=Path("package.sh").read_text()
assert package.index('if [[ "$1" = package ]]; then') < package.index('export MEOW_OS_M1_LAB_PROFILE=uninterrupted-600-v1') < package.index('export MEOW_OS_M1_LAB_PROFILE=uninterrupted-60-v1')
assert package.index('test -z "${MEOW_OS_M1_LAB_PROFILE+x}"') < package.index("export MEOW_OS_M1_LAB_PROFILE=uninterrupted-60-v1") < package.index("source <(sed") < package.index("unset AIOS_B146_SIM_PIT MEOW_OS_M1_LAB_PROFILE")
assert package.index('test -z "${AIOS_B146_SIM_PIT+x}"')<package.index("export AIOS_B146_SIM_PIT=paced-40ms-v2")<package.index("source <(sed")<package.index("unset AIOS_B146_SIM_PIT")
dispatch=app[app.index("pub extern \"C\" fn apic_irq_dispatch("):]
assert dispatch.count("    eoi();")==1
assert dispatch.index("v == LAPIC_TIMER_VECTOR && crate::proc::servo_irq_probe()")<dispatch.index("let entered = if measure")<dispatch.index("percpu::on_timer_tick();")<dispatch.index("timer_rearm();")<dispatch.index("let ack = if measure")<dispatch.index("    eoi();")<dispatch.index("let done = rdtsc();")<dispatch.index("servo_irq_note(")<dispatch.index("crate::proc::irq_preempt(frame)")
assert proc.index("fn servo_irq_probe()")<proc.index("fn servo_irq_note(")
assert dispatch.count("servo_irq_return(")==1 and dispatch.index("crate::proc::irq_preempt(frame)")<dispatch.index("if captured != 0")<dispatch.index("servo_irq_return(captured, rdtsc())")
assert proc.index("fn servo_irq_return(")<proc.index("TIMER_TRACE.returned(done,stamp);")<proc.index("pub(crate) fn servo_irq_report()")<proc.index("TIMER_TRACE.prior_return(")

phase=proc[proc.index("const TIMER_LIMIT:"):proc.index("static TIMER_TRACE:")]
assert "lock_sched(" not in phase and "kprintln!" not in phase and "spin_loop" not in phase
code+="\nuse core::sync::atomic::AtomicU64 as LabWord;\n"+phase+"\n"
ix=model.index("fn model_wait_ticks(")
code+=model[ix:model.index("\n}",ix)+2]+"\n"
assert model.index("if rx.latest_seq() <= seen") < model.index("if schedule.park(now)") < model.index("first_empty.take()") < model.index("if rx.latest_seq() > seen || !schedule.park(check)") < model.index("sleep_ticks(ticks)") < model.index("schedule.resumed(begin, end)") < model.index("schedule.consumed(sensed)") < model.index("first_empty = Some(sensed)")
assert "if !lease.live(check)" in model and "if !fresh(sensed, finished, if fast { 2 * MS } else { SENSOR_TTL }) || !window.permits(sensed, finished) || (fast && !lease.live(finished))" in " ".join(model.split())
assert "progress[8 + bin(finished - sensed)] += 1;" in model
assert "model_wait combined={}" in src
assert ctrl.count("if controller_can_sleep(")==1 and "vision, lease.lab, polls[0], watch.allow_timer(now), pace.can_park(due - now)," in ctrl
for signature in ["fn lead_idle(", "fn reserve_due(", "fn optional_advice<", "fn diagnostic_flags(", "fn controller_can_sleep(", "fn poll_wait_cycles(", "fn servo_wait_cycles(", "fn servo_probe_group(", "fn distant_hint(", "fn next_hint_group(", "fn hint_runway(", "fn hint_group_cost(", "fn paced_probe(", "fn poll_ratio(", "fn poll_again("]:
    assert ctrl.count(signature)==1
    ix=ctrl.index(signature)
    code+=ctrl[ix:ctrl.index("\n}",ix)+2]+"\n"
loop=ctrl[ctrl.index("'run: loop {"):]
assert loop.index("let now = clock_ns();") < loop.index("if !lease.live(now)") < loop.index("if now < due") < loop.index("let cycles = poll_wait_cycles(") < loop.index("for _ in 0..16") < loop.index("break 'run;") < loop.index("!poll_again(") < loop.index("continue;") < loop.index("let sensed = input") < loop.index("if vision && !lease.live(now)") < loop.index("grid.release_after_sample")
assert 'if vision && lease.lab {' in ctrl and 'poll_budget={:?}' in src
feed=Path("revision-f/source/kernel/src/desktop/vision_feed.rs").read_text()
ix=feed.index("fn first_arm(")
code+=feed[ix:feed.index("\n}",ix)+2]+"\n"
assert feed.count("trace(b'A',")==1
decl=feed[feed.index("pub(super) fn announce("):feed.index("pub fn service(")]
assert "first_arm(&mut self.armed_at,arm)" in decl and "trace(b'A'," in decl
assert "self.expose(" not in decl and "publish(" not in decl
service=feed[feed.index("pub fn service("):]
assert service.index("now < arm")<service.index("self.announce(arm,lab)")<service.index("if self.armed_at == arm")<service.index("self.expose(")
pref=feed[feed.index("pub fn for_servo()"):feed.index("fn record(")]
assert "scene::snapshot(scratch" in pref and "scratch.fill(0)" in pref and not any(op in pref for op in ("publish(","trace(",".record(",".ids[",".slot"))
armed=src[src.index("self.limits[0] = start + 20 * MS;"):]
assert armed.index("self.publish_window();")<armed.index("super::robot_port::servo()")<armed.index("v.feed.announce(")<armed.index("self.masks_seen = true;")
assert lab.index("preflight(v,&rx,Some(&lease))")<lab.index("has_lead(lease.arm,check,8*MS) && lease.live(check)")<lab.index("rehearse_timing()")<lab.index("let mut due=lease.arm;")
assert "static TIMER_TRACE: TimerBank<2048>" in proc
assert proc.count("static TIMER_TAIL: TimerTail = TimerTail::new();")==1
assert proc.count("TIMER_TRACE.note_with_tail(WAIT_HZ.load(Ordering::Relaxed),enter,eoi,done,user,Some(&TIMER_TAIL));")==1
assert proc.count("TIMER_TAIL.merge(")==1 and proc.index("TIMER_TRACE.longest(")<proc.index("TIMER_TAIL.merge(")<proc.index("[TIMER_FULL]")
assert "Vec<" not in phase and "Box<" not in phase and "unsafe" not in phase
assert proc.count("TIMER_TRACE.longest(")==1 and proc.index("pub(crate) fn servo_irq_report(")<proc.index("TIMER_TRACE.longest(")
assert "pub const WIDTH: usize = 23;" in wire
assert "let sight = vision.then(|| Sight::new(fast)).transpose()?;" in src
assert "feed: if servo { Feed::for_servo()? } else { Feed::new()? }" in src
assert feed.count("self.record(")==3 and feed.count("trace(b'L',")==1
assert feed.index("let Some(batch)=self.backlog.take()") < feed.index("emit_trace(batch.bytes());") < feed.index("trace(b'D',")
assert feed.count("timed_trace(b'A',")==1 and "timed_trace(b'A'," in decl and "batch.arm_stamp" in decl
assert feed.count("timed_trace(b'L',")==1 and "Some(&mut batch.image_stamp)" in feed
assert feed.index("let Some(batch)=self.backlog.take()") < feed.index("timed_emit_trace(batch.bytes());") < feed.index("trace(b'D',") < feed.index("[SYNC_MARKS]")
assert feed.count("[SYNC_MARKS]")==1 and "stamp_first(bytes, crate::syscall::clock_ns_now, emit_trace)" in feed
# The host copy lives at the crate root. Include the same duration constant
# as the kernel and relocate only its parent-module path.
capture=feed[feed.index("const MINUTES:"):feed.index("pub(super) fn trace(")]
assert capture.count("super::slide_page::SERVO_COUNT")==1
code+="\nuse vision_wire::WIDTH;\n"+capture.replace("super::slide_page::SERVO_COUNT","crate::slide_page::SERVO_COUNT")
i=src.index("fn load_parts(")
code+="\n"+src[i:src.index("\n}",i)+2]+"\n"
elf=Path("revision-f/source/kernel/src/elf.rs").read_text()
assert src.count("proc::spawn_observed(")==3 and src.count("self.loads.as_mut().map(")==3
assert src.index("self.publish_window();",src.index("fn disarm(")) < src.index("idle.finish()") < src.index("[ONBOARD] load_ns=")
assert elf.count("load_mark(times, ")==10 and proc.count("elf::load_mark(&mut times, ")==4
assert [elf.index("load_mark(times, "+str(n)+");") for n in range(1,11)]==sorted(elf.index("load_mark(times, "+str(n)+");") for n in range(1,11))
assert proc.index("elf::load_mark(&mut times, 0);")<proc.index("elf::load_measured(blob,")<proc.index("elf::load_mark(&mut times, 11);")<proc.index("elf::load_mark(&mut times, 12);")<proc.index("elf::load_mark(&mut times, 13);")
assert 'clock().checked_add(3000 * MS)' in src and "start < self.limits[1]" in src
i=src.index("fn defer_arm_log(")
code+="\n"+src[i:src.index("\n}",i)+2]+"\n"
assert src.count("self.receipt=Some(note);")==1 and src.count("pair.receipt.take()")==1
assert src.index("v.feed.announce(")<src.index("self.receipt=Some(note);")<src.index("if pair.maintain(now)")<src.index("pair.receipt.take()")<src.index("pair.summarize(")
device=Path("revision-f/source/kernel/src/desktop/scanout_device.rs").read_text()
assert device.count("self.seed = super::super::robot_port::servo();")==1
ms=device.index("fn milestone(")
code+=device[ms:device.index("\n}",ms)+2]+"\n"
assert device.index("LOCKED.try_lock()?.submit(")<device.index("MILESTONES[i].compare_exchange(")
assert src.index("proc::servo_irq_report();")<src.index("scanout_device::retire_flips();")<src.index("polls.delivery()")
tx=ctrl[ctrl.index("fn publish_step("):ctrl.index("fn has_lead(")]
assert tx.index("let encoded=read_stamp();")<tx.index("tx.publish_polled(")<tx.index("let delivered=read_stamp();")<tx.index("let sent=clock_ns();")<tx.index("let confirmed=read_stamp();")<tx.index("let check=history.record_cdr(")<tx.index("page.publish(&rail.data)")<tx.index("let end=clock_ns();")
assert tx.count("history.record_cdr(")==1 and "cdr_check(" not in tx and "check as u64" in tx
assert lab.index("let after=read_stamp();")<lab.index("rank.note(")<lab.index("rank.sent(")<lab.index("rank.seal(")
assert device.index("LOCKED.try_lock()?.submit(")<device.index("SEEDED.store(true,")<device.index("SEEDED.swap(false,")
vm=Path("revision-f/source/kernel/src/mm/vmm.rs").read_text()
space=Path("revision-f/source/kernel/src/mm/address_space.rs").read_text()
def one_fn(name):
    assert vm.count("\n"+name+"(")==1,name
    at=vm.index("\n"+name+"(")+1
    return vm[at:vm.index("\n}",at)+2]+"\n"
builder=space[space.index('pub fn new_user('):space.index('// Map linear framebuffer')]
assert space.count("vmm::map_unpublished_mirror(")==1 and builder.count("mirror(r.start, ")==4
assert builder.count("space.destroy();")==4 and ".map_kernel_shared(" not in builder
assert "vmm::map_unpublished_mirror(space.root.start, start, pages, attrs)" in builder
assert "vmm::map_page(self.root.start, v, p, attrs & !flags::USER)" in space
assert vm.count("fn map_unpublished_mirror(")==1 and vm.count("fn map_page(")==1
code+="\npub mod mirror_pages {\n"+vm[vm.index("pub const PAGE_SIZE:"):vm.index("/// Size of the region each entry")]
for name in ["pub fn entry_with_addr","unsafe fn entry_load","unsafe fn entry_store","fn get_or_create",
             "pub fn map_page","pub(super) unsafe fn map_unpublished_mirror"]:
    code+=one_fn(name)
code+="}\n"
with Path(os.environ["AFFINITY_SOURCE"]).open("x") as f:
    f.write(code)
print("WIRE_SOURCE",hashlib.sha256(code.encode()).hexdigest())
PY
rustc --edition=2021 --crate-type rlib --crate-name aios_bus "${flags[@]}" "$source_dir/sdk/bus/src/lib.rs" -o "$out/libaios_bus.rlib"
rustc --edition=2021 --crate-type rlib --crate-name m1_infer "${flags[@]}" "$source_dir/sdk/m1_infer/src/lib.rs" -o "$out/libm1_infer.rlib"
rustc --edition=2021 --test -Dwarnings "${flags[@]}" --extern "aios_bus=$out/libaios_bus.rlib" --extern "m1_infer=$out/libm1_infer.rlib" telemetry.rs -o "$out/wire"
"$out/wire" --nocapture --test-threads=1 | tee "$out/wire.log"
grep -Fq 'ADVICE_RESERVE wakes=1000001 ordinary=750000 flags=160 extremes=6' "$out/wire.log"
grep -Fq 'CLOCK_PORT cap=200000 valid=1 rejected=5 real_io=0' "$out/wire.log"
grep -Fq 'PHASE_ORACLE ratios=3744 observations=479232 flags=bounded' "$out/wire.log"
grep -Fq 'PHASE_REFUSAL early=true overflow=true reversal=true incomplete=true' "$out/wire.log"
grep -Fq 'LONG_PATH success=1 refused=2 real_io=0' "$out/wire.log"
grep -Fq 'TEN_CLOCK success=1 refused=1 real_io=0' "$out/wire.log"
grep -Fq 'LONG_BOUNDS timelines=52 refused=15 real_io=0' "$out/wire.log"
grep -Fq 'CALIBRATION_PATH cuts=15 ordinary=2 success=1 real_io=0' "$out/wire.log"
grep -Fq 'PHASE_IO exact=5 real_io=0' "$out/wire.log"
grep -Fq 'CLOCK_SPAN bounds=30720 order=21 overflow=2 guards=2' "$out/wire.log"
grep -Fq 'ARM_GAP groups=1536 reads=2048 retired=true' "$out/wire.log"
grep -Fq 'ARM_LEASE cap=20000 timeout_ms=4000 legacy_ticks=3 invalid=5' "$out/wire.log"
grep -Fq 'ARM_TAIL offset=4032 span=64 original=3200 peers=4096' "$out/wire.log"
grep -Fq 'FIRST_FRAME rehearsal=5 rejected=30 live_grants=0 real_sdk=true' "$out/wire.log"
grep -Fq 'REHEARSAL banks=16 lead_cases=18 live_writes=0' "$out/wire.log"
grep -Fq 'POLL_TRACE windows=60000 retained=7 suffix_bytes=960 guards=4' "$out/wire.log"
grep -Fq 'POLL_REFUSALS invalid=19 duplicate=1 sealed=1' "$out/wire.log"
grep -Fq 'SEND_AUDIT attempts=60000 invalid=7 first_tie=9' "$out/wire.log"
grep -Fq 'FLIP_SLOTS indices=32 small=65536' "$out/wire.log"
grep -Fq 'CAMERA_EDGE changing=2048 revoked=8 guards=7 cap=2048' "$out/wire.log"
grep -Fq 'CAMERA_REST cases=119196 eligible=1204 revoked=1204 changed=2408 endpoints=6' "$out/wire.log"
grep -Fq 'WIRE_REUSE words=65536 histories=10000' "$out/wire.log"
grep -Fq 'READ_PEAKS windows=60000 kept=16 pages=939 mapping_rejections=5' "$out/wire.log"
grep -Fq 'READ_PEAK_REFUSALS rejected=9 sealed=1' "$out/wire.log"
grep -Fq 'VISION_SPLIT frames=1801 pauses=13 continuous=0 boundaries=10' "$out/wire.log"
grep -Fq 'MINUTE_ROUNDTRIP rows=60000 bytes=64 fields=15' "$out/wire.log"
grep -Fq 'MINUTE_REFUSALS empty_then_published=true invalid=19' "$out/wire.log"
grep -Fq 'PROFILE_SELECT cases=48 invalid=20' "$out/wire.log"
grep -Fq 'PROFILE_CLOCK cases=42' "$out/wire.log"
grep -Fq 'PROFILE_BUCKETS slots=120000 outage=1489 steady=1500 bins=60' "$out/wire.log"
grep -Fq 'CONTINUOUS_DESK slots=60000 frames=1800 buckets=60 inferences=1489 overflow=60' "$out/wire.log"
grep -Fq 'WIRE_BATCH rows=2703 bytes=259488 marker=120' "$out/wire.log"
grep -Fq 'WIRE_BATCH_REFUSAL shapes=6 short=192 full=1 oversized=1' "$out/wire.log"
grep -Fq "WIRE_AFFINITY checks=6048" "$out/wire.log"
grep -Fq "CAMERA_ARM sequences=16" "$out/wire.log"
grep -Fq "FAST_PREFLIGHT probes=15000001 old_stop_ms=800 arm_ms=2000 turns=1000" "$out/wire.log"
grep -Fq "PREFLIGHT_STALL frozen=1 slow=1 backward=1 invalid=2 overflow=1 no_catchup=1" "$out/wire.log"
grep -Fq "STAGE_CLOCK cases=96" "$out/wire.log"
grep -Fq "DESK_TURNS modes=11 sequences=3 rejected=17" "$out/wire.log"
grep -Fq "VIRGIN_BANK pages=938 rows=60000 branches=7" "$out/wire.log"
grep -Fq "ARM_REPORT modes=32 deferred=1" "$out/wire.log"
grep -Fq "RESELECT states=262144 eligible=1 boundaries=11" "$out/wire.log"
grep -Fq "MID_SLICE states=262144 eligible=1 ages=52 extremes=7" "$out/wire.log"
grep -Fq "DEFER_ACK states=262144 eligible=1 new_request=kept absent=0" "$out/wire.log"
grep -Fq "EDGE_CLOCK lengths=8193 first=1 loss=0 malformed=raw" "$out/wire.log"
grep -Fq "PRIVATE_PT cases=144 pages=512 runs=32 fragmented=1 refusals=" "$out/wire.log"
grep -Fq "MIRROR sparse=126 refused=10 allocation_failures=" "$out/wire.log"
grep -Fq "SEED comparison=192 short=3 foreign=6 modes=2" "$out/wire.log"
grep -Fq "IRQ_RETAIN cases=91 capacity=2048 report=64" "$out/wire.log"
grep -Fq "IRQ_WHOLE full=121 late=40128 stream=300000" "$out/wire.log"
grep -Fq "IRQ_SMALL banks=3 profiles=8 incomplete=2" "$out/wire.log"
grep -Fq "IRQ_PHASE rows=64 observed=129 rejected=5" "$out/wire.log"
grep -Fq "AI_IDLE notifications=4097 revocations=8" "$out/wire.log"
grep -Fq "REAL_CLOSE gates=1920 limits=3" "$out/wire.log"
grep -Fq "READ_EXACT samples=60000 prefix=46 tie=3,13" "$out/wire.log"
grep -Fq "SERVO_HINT limits=1400028 cap_ns=128000" "$out/wire.log"
grep -Fq "COUNTER_BUDGET boundaries=32508 revocations=2049 max_groups=128" "$out/wire.log"
grep -Fq "BSP_WINDOW cases=36882 max_groups=64 max_reads=2048 probes=65" "$out/wire.log"
grep -Fq "BSP_COAST cases=40980 max_groups=8 max_reads=2048 probes=9" "$out/wire.log"
grep -Fq "BSP_PROBE edges=120006 transcripts=120 invalid=6" "$out/wire.log"
grep -Fq "QUEUE_SCAN ticks=14336 pending=448 clocks=21 guards=960 cap=7" "$out/wire.log"
grep -Fq "PACE_EDGE cases=83160 rates=7 runway=84 cost=109" "$out/wire.log"
grep -Fq "PACE_RUN revocations=4096 capped=2 anomalies=6" "$out/wire.log"
grep -Fq "BSP_TICK cases=36882 max_groups=256 max_reads=2048" "$out/wire.log"
grep -Fq "BSP_READ gates=9216 budgets=9" "$out/wire.log"
grep -Fq "WIRE_IDLE checks=24576 supervision=26" "$out/wire.log"
grep -Fq "WIRE_RESIDENT cases=112 preserved=100 active=12" "$out/wire.log"
grep -Fq "WIRE_BUDGET rates=80 windows=90 probes=7200 snapshots=2048" "$out/wire.log"
grep -Fq "WIRE_MODEL_WAIT cases=30996 boundaries=8" "$out/wire.log"
grep -Fq "WIRE_DRAIN cases=315 busy=210 refused=10786" "$out/wire.log"
grep -Fq "WIRE_RETURN cases=4096 kept=3" "$out/wire.log"
grep -Fq "WIRE_SOLO admission=768 context=258 scheduler=3072" "$out/wire.log"
grep -Fq "WIRE_SOLO_REVOKE states=5 teardown=2" "$out/wire.log"
grep -Fq "WIRE_PHASE journal=16 writes=2048 bytes=3200" "$out/wire.log"
grep -Fq "WIRE_LOAD cases=2401" "$out/wire.log"
grep -Fq "WIRE_RANK cases=1024" "$out/wire.log"
grep -Fq "WIRE_EXPOSURE windows=2130 cases=191700" "$out/wire.log"
grep -Eq 'test result: ok. [1-9][0-9]+ passed; 0 failed; 0 ignored; 0 measured; 0 filtered out' "$out/wire.log"
grep -Fq 'split_telemetry_orders_marks_at_packet_edges_with_four_fifos_only ... ok' "$out/wire.log"
grep -Fq 'LOAD_PARTS monotonic=32764 missing=14 reverse=13 flat=1' "$out/wire.log"
grep -Fq 'HINT_GROUP boundaries=70434 revocations=4098 max_groups=128' "$out/wire.log"
grep -Fq 'WIRE_TURN combinations=5460' "$out/wire.log"
grep -Fq 'WIRE_COST modeled_before_ms=125 modeled_after_ms=100' "$out/wire.log"
grep -Fq 'WIRE_LEGACY interrupted=13 invalid=13 unsafe_releases=0' "$out/wire.log"
grep -Fq 'WIRE_BANK interruptions=26 premature_reads=0 expiry_holds=26 blind_holds=26' "$out/wire.log"
grep -Fq 'WIRE_BAD refused_mappings=4 corrupt_hold=1 unreadable=1 exhaustion=1' "$out/wire.log"
grep -Fq 'WIRE_SHARED writers=1 readers=3 updates=60000 probes=180000 torn=0' "$out/wire.log"

# Separate compilation, preserving all minute and fault-injection checks above.
# The source paths below refer to the verified overlay in this private job.
(set -C; cat > five.rs <<'FIVE'
#[path = "revision-f/source/user/shared/slide_page.rs"]
pub mod slide_page;
#[path = "revision-f/source/user/shared/slide_control.rs"]
pub mod slide_control;
#[path = "revision-f/source/user/m1_rt_ctrl/src/timing.rs"]
pub mod timing;
#[path = "revision-f/source/user/m1_ai_worker/src/observation_window.rs"]
mod observation_window;
use slide_page::{MS, NetworkCounts, PollLog, ServoLog, SERVO_COUNT, SERVO_NS, SERVO_PAGES};
use std::alloc::{alloc_zeroed, dealloc, Layout};

const TEN:bool=matches!(env!("MEOW_OS_M1_LAB_PROFILE").as_bytes(),b"uninterrupted-600-v1");
const N:usize=if TEN {600_000} else {300_000};
const WORDS:usize=if TEN {86} else {46};

fn sample(t: u64) -> [u64; 15] {
    let ns = (1u64 << 43) + MS * t;
    [t, ns, ns+1, ns+2, ns+3, 480_000, (-160i64) as u64, 255, t-1,
     ns-2, ns-1, t, 9001, (1<<24)-1, 65535]
}

fn log_checks() {
    assert_eq!(slide_page::FIVE_MINUTES,!TEN);
    assert_eq!(slide_page::TEN_MINUTES,TEN);
    assert_eq!((SERVO_COUNT,SERVO_NS,SERVO_PAGES), (N,N as u64*MS,if TEN {9377} else {4689}));
    let size = SERVO_PAGES as usize * 4096;
    let layout = Layout::from_size_align(size + 4096, 4096).unwrap();
    // Private aligned zero mapping plus an independent tail guard.
    let ptr = unsafe { alloc_zeroed(layout) };
    assert!(!ptr.is_null());
    let addr = ptr as usize;
    unsafe {
        ptr.write_bytes(0x41, 4096);
        ptr.add(size).write_bytes(0xb2, 4096);
        let wrong=if TEN {4689} else {9377};
        assert!(ServoLog::mapped(addr,wrong*4096).is_none());
        assert!(PollLog::mapped(addr,wrong*4096).is_none());
        if TEN { ptr.add(size-2048).write_bytes(0x33,2048); }
        for (p, n) in [(addr+1,size),(addr,size-4096),(addr,size+4096),(addr,939*4096)] {
            assert!(ServoLog::mapped(p,n).is_none());
            assert!(PollLog::mapped(p,n).is_none());
        }
        let log = ServoLog::mapped(addr,size).unwrap();
        let polls = PollLog::mapped(addr,size).unwrap();
        assert!(log.virgin(polls));
        assert!(log.output(0).is_none() && log.output(N as u64+1).is_none());
        for (field, bits) in [(1,44),(2,44),(3,44),(4,48),(5,32),(6,15),(7,8),(8,20),
                              (9,48),(10,48),(11,20),(12,16),(13,24),(14,16)] {
            let mut row = sample(1);
            row[field] = 1 << bits;
            assert!(ServoLog::put(log.output(1).unwrap(),1,&row).is_none());
            assert!(log.row(0).is_none());
        }
        for t in 1..=N as u64 {
            let row = log.output(t).unwrap();
            let data = sample(t);
            ServoLog::put(row,t,&data).unwrap();
            assert!(ServoLog::put(row,t,&data).is_none());
        }
        assert!(!log.virgin(polls));
        for i in 0..N {
            assert_eq!(log.row(i),Some(sample(i as u64+1)));
        }
        assert!(log.row(N).is_none());
        if TEN { assert!(std::slice::from_raw_parts(ptr.add(size-2048),2048).iter().all(|&b| b==0x33)); }
        assert!(std::slice::from_raw_parts(ptr,4096).iter().all(|&b| b==0x41));
        assert!(std::slice::from_raw_parts(ptr.add(size),4096).iter().all(|&b| b==0xb2));
        dealloc(ptr,layout);
    }
}

fn inference_checks() {
    use observation_window::Window;
    assert!(Window::configured(true,true,MS,Some("uninterrupted-600-v1 ")).is_none());
    assert!(Window::configured(true,true,MS,Some("uninterrupted-300-v1 ")).is_none());
    for fast in [false,true] {
        let gate = Window::configured(true,fast,MS,option_env!("MEOW_OS_M1_LAB_PROFILE")).unwrap();
        assert_eq!(gate.permits(6100*MS,6200*MS),fast);
        assert!(!gate.permits(0,6100*MS) && !gate.permits(6200*MS,6199*MS));
    }
    let mut a = [0u64; WORDS];
    let gate = Window::configured(true,true,MS,option_env!("MEOW_OS_M1_LAB_PROFILE")).unwrap();
    for i in 0..N as u64/40 {
        let t = MS + i * 40 * MS;
        assert!(gate.permits(t,t+2*MS));
        slide_page::record_second(&mut a,i/25).unwrap();
    }
    assert_eq!(&a[2..12],&[0x191919191919;10]);
    let extra:Vec<u8>=a[16..].iter().flat_map(|n| n.to_le_bytes()).collect();
    let used=N/1000-60;
    assert_eq!(extra.len()-used,if TEN {20} else {0});
    assert!(extra[..used].iter().all(|&b| b==25));
    assert!(extra[used..].iter().all(|&b| b==0));
    assert_eq!((&a[..2],&a[12..16]),(&[0u64;2][..],&[0u64;4][..]));
    assert!(std::mem::size_of::<NetworkCounts>() <= 4096-512);
    for s in 0..N as u64/1000 {
        let mut one = [0u64;WORDS];
        let ix = if s < 60 { 16 + 8*(s%10) + s/10 } else { 128 + s-60 };
        for _ in 0..255 { slide_page::record_second(&mut one,s).unwrap(); }
        let before=one;
        assert!(slide_page::record_second(&mut one,s).is_none());
        assert_eq!(one,before);
        for (j, b) in one.iter().flat_map(|x| x.to_le_bytes()).enumerate() {
            assert_eq!(b,if j==ix as usize { 255 } else { 0 });
        }
    }
    let before = a;
    assert!(slide_page::record_second(&mut a,N as u64/1000).is_none());
    assert!(slide_page::record_second(&mut a,u64::MAX).is_none());
    assert_eq!(a,before);
}

fn replay() {
    // Recorded wake offsets and elapsed wake-to-finish ns from run 52649624679.
    // Verify original expiry and post-loss hold independently of the retry host.
    use slide_control::{Advice, Rail, HOLD};
    use timing::Release;
    let mut holes = Vec::new();
    for (first,delay,work,resume) in [
        (2176,1421245,17198,2177), (3376,2922844,37600,3378),
        (17401,1646185,51748,17402), (39536,1299522,31890,39537),
        (57119,1412741,16058,57120),
    ] {
        let due = first * MS;
        let wake = due + delay;
        let edge = Release::at(due,wake).unwrap();
        assert_eq!(edge.next_ns,(resume+1)*MS);
        assert_eq!(edge.skipped,resume-first);
        assert!(wake+work < edge.next_ns);
        assert_eq!(Release::at(due,wake+work).unwrap().skipped,edge.skipped);
        assert!(Release::at(edge.next_ns,wake+work).is_none());
        holes.extend(first..resume);
        // A fresh observation can never cancel the missed-window interlock.
        for (missed,stopped) in [(0,false),(edge.skipped,true)] {
            let mut rail = Rail::new();
            let t = wake - MS;
            rail.step_servo(t,0,160);
            assert!(rail.accept_servo(Advice {seq:1,tick:1,sensed:t,finished:t+1000,offset:0},wake));
            rail.step_servo(wake,missed,160);
            assert_eq!(rail.speed == 0,stopped);
            assert_eq!(rail.data[5]&HOLD!=0,stopped);
        }
    }
    assert_eq!(holes,[2176,3376,3377,17401,39536,57119]);
}
// All control and timing logic below comes from the same verified image inputs.
// The test substitutes ordinary memory for the read-only lease and synthetic
// timestamps for a scheduler. It does not measure the running host's jitter.
mod armed {
    use crate::slide_page::{Window, MS, SERVO_NS};
    use std::sync::atomic::AtomicU64;
    const SHM_PROT_READ: u64 = 1;
    #[repr(align(4096))]
    struct Mapping([AtomicU64;512]);
    impl Mapping {
        fn map(id:u64, mode:u64) -> Result<Self,()> {
            assert_eq!((id,mode),(7,SHM_PROT_READ));
            let m=Self(std::array::from_fn(|_| AtomicU64::new(0)));
            window(&m).unwrap().publish(&[MS,MS+SERVO_NS,1,0]);
            Ok(m)
        }
        fn base(&self) -> usize { self.0.as_ptr() as usize }
        fn mapped_len(&self) -> usize { 4096 }
    }
    mod sys { pub fn clock_ns() -> u64 { 1 } }
    mod userlib { pub fn sleep_ticks(_:u64) { panic!("unexpected sleep") } }
    include!(env!("ARM_LEASE_SOURCE"));
}

// Repeat the five measured delays once per minute on ONE release grid.
// Track both holes of the long wake but issue one command with a hold.
// Inject a separate final-slot loss with no remaining legal command.
fn continuous() {
    use slide_control::{Advice, Rail, HOLD};
    use timing::Release;
    let lease = armed::Lease::open(7,||{}).unwrap();
    assert!(lease.servo());
    let mut rail=Rail::new();
    let mut due=lease.arm;
    let mut holes=Vec::new();
    let mut last=0;
    let mut resumed=0;
    let mut held=0;
    let mut after_hold=false;
    while due < lease.end {
        let first=(due-lease.arm)/MS;
        let delay=match first%60_000 {
            2176=>1421245,3376=>2922844,17401=>1646185,39536=>1299522,57119=>1412741,
            _ if first==599999 => MS, _=>0,
        };
        let wake=due+delay;
        if !lease.live(wake) {
            assert_eq!((first,wake),(599999,lease.end));
            assert!(lease.live(wake-1) && !lease.live(wake+1));
            holes.push(first);
            break;
        }
        let e=Release::at(due,wake).unwrap();
        let issued=(wake-lease.arm)/MS;
        assert_eq!(e.skipped,issued-first);
        assert_eq!(e.next_ns,lease.arm+(issued+1)*MS);
        assert!(Release::at(e.next_ns,wake).is_none());
        holes.extend(first..issued);
        if last!=0 {
            let a=Advice{seq:rail.tick,tick:rail.tick,sensed:last,finished:last+1,offset:0};
            assert_eq!(rail.accept_servo(a,wake),wake-last<=2*MS);
        }
        rail.step_servo(wake,e.skipped,160);
        if e.skipped!=0 {
            assert_eq!(rail.speed,0);
            assert_ne!(rail.data[5]&HOLD,0);
            held+=1;
        }
        if after_hold {
            assert_eq!(rail.data[5]&HOLD,0);
            resumed+=1;
        }
        after_hold=e.skipped!=0;
        last=wake;
        due=e.next_ns;
    }
    let mut expected=Vec::new();
    for m in 0..10 {
        expected.extend([2176,3376,3377,17401,39536,57119].map(|n| m*60_000+n));
    }
    expected.push(599999);
    assert_eq!(holes,expected);
    assert_eq!((rail.tick,held,resumed),(599939,50,50));
    assert_eq!(rail.tick+holes.len() as u64,SERVO_COUNT as u64);
    assert!(Release::at(u64::MAX-MS,u64::MAX).is_none());
    println!("SLOT_REPLAY scheduled=600000 issued=599939 gaps=60 held=50 resumed=50 expired=1");
}

// Absolute read brackets from the five waking iterations of run 52649624679.
// Each lost release has its OWN end deadline. Attribute only when the enclosing
// calls bracket both samples and the deadline is strictly inside a phase.
fn poll_boundaries() {
    const HZ:u128=2_300_031_243;
    const ARM:u64=5_574_931_706;
    fn ns(t:u64)->u64 { (t as u128*1_000_000_000/HZ) as u64 }
    fn at(n:u64)->u64 { (n as u128*HZ).div_ceil(1_000_000_000).try_into().unwrap() }
    fn phase([due,wake,b,prior,c,enter,exit]:[u64;7],deadline:u64) -> Option<u8> {
        if !(b<=c && c<enter && enter<=exit && ns(b)<=prior && prior<=ns(c)
            && ns(c)<due && due<deadline && deadline<=wake && ns(enter)<=wake && wake<=ns(exit)) {
            return None;
        }
        let t=at(deadline);
        if c<t && t<enter { Some(1) } else if enter<t && t<exit { Some(2) } else { None }
    }
    let mut crossed=Vec::new();
    for row in [
        [7750931706,7752352951,17825764464,7750227262,17825765632,17830651124,17830657150],
        [8950931706,8953854550,20586499216,8950530824,20586503060,20590699394,20594182540],
        [22975931706,22977577891,52844862298,22975715562,52844865012,52845157016,52849193832],
        [45110931706,45112231228,103755431328,45110444953,103755435328,103759536708,103759546134],
        [62693931706,62695344447,144197728112,62693813467,144197732412,144201248298,144201256338],
    ] {
        let [due,wake,_,_,_,_,_]=row;
        assert_eq!((due-ARM)%MS,0);
        let e=timing::Release::at(due,wake).unwrap();
        for j in 0..e.skipped {
            let deadline=due+(j+1)*MS;
            assert!(ns(at(deadline)-1)<deadline && ns(at(deadline))==deadline);
            let kind=phase(row,deadline).unwrap();
            for d in [deadline-1000,deadline+1000] { assert_eq!(phase(row,d),Some(kind)); }
            crossed.push(((due-ARM)/MS+j,kind));
            for (i,bad) in [(3,ns(row[2])-1),(3,ns(row[4])+1),(6,row[4]),(5,at(deadline)),(1,ns(row[6])+1)] {
                let mut corrupt=row;
                corrupt[i]=bad;
                assert_eq!(phase(corrupt,deadline),None);
            }
        }
    }
    assert_eq!(crossed,[(2176,1),(3376,1),(3377,2),(17401,2),(39536,1),(57119,1)]);
    println!("POLL_REPLAY wakes=5 between_reads=4 inside_read=2 attribution=unresolved");
}

// Counter deltas describe whole sample intervals, never the exact delay
// inside an enclosed control slot. Preserve zeros, partial overlap and resets.
fn counter_controls() {
    #[derive(PartialEq,Debug)]
    enum Evidence { Invalid, Partial, NoUpdate, EnclosedDelta(u64) }
    use Evidence::*;
    fn evidence(a:(u64,u64),b:(u64,u64),slot:u64)->Evidence {
        if a.0>=b.0 || a.1>b.1 || slot.checked_add(MS).is_none() { return Invalid; }
        if a.0>slot || b.0<slot+MS { return Partial; }
        if a.1==b.1 { NoUpdate } else { EnclosedDelta(b.1-a.1) }
    }
    let a=(MS-1,13);
    let b=(2*MS,13);
    let c=(3*MS,13+1_734_000);
    assert_eq!(evidence(a,b,MS),NoUpdate);
    assert_eq!(evidence(b,c,MS),Partial);
    assert_eq!(evidence(a,c,MS),EnclosedDelta(1_734_000));
    assert_eq!(evidence((MS,13),(2*MS-1,99),MS),Partial);
    assert_eq!(evidence(b,(3*MS,2),2*MS),Invalid);
    assert_eq!(evidence(a,b,u64::MAX),Invalid);
    assert_eq!(evidence(b,a,MS),Invalid);
    println!("SCHED_REPLAY delayed=1 partial=2 zero=1 invalid=3 causal_credit=0");
}

fn main() {
    log_checks();
    inference_checks();
    replay();
    if TEN {
        continuous();
        poll_boundaries();
        counter_controls();
        println!("TEN_MINUTE_HOST rows=600000 bins=600 replies=15000 pages=9377");
    } else {
        println!("FIVE_MINUTE_HOST rows=300000 bins=300 replies=7500 pages=4689 recovered=5 missed_reference=6");
    }
}
FIVE
)
MEOW_OS_M1_LAB_PROFILE=uninterrupted-300-v1 rustc --edition=2021 -Dwarnings "${flags[@]}" \
    --extern "aios_bus=$out/libaios_bus.rlib" five.rs -o "$out/five"
"$out/five" | tee "$out/five.log"
grep -Fxq "FIVE_MINUTE_HOST rows=300000 bins=300 replies=7500 pages=4689 recovered=5 missed_reference=6" "$out/five.log"
MEOW_OS_M1_LAB_PROFILE=uninterrupted-600-v1 rustc --edition=2021 -Dwarnings "${flags[@]}" \
    --extern "aios_bus=$out/libaios_bus.rlib" five.rs -o "$out/ten"
"$out/ten" | tee "$out/ten.log"
grep -Fxq "TEN_MINUTE_HOST rows=600000 bins=600 replies=15000 pages=9377" "$out/ten.log"
grep -Fxq "SLOT_REPLAY scheduled=600000 issued=599939 gaps=60 held=50 resumed=50 expired=1" "$out/ten.log"
grep -Fxq "POLL_REPLAY wakes=5 between_reads=4 inside_read=2 attribution=unresolved" "$out/ten.log"
grep -Fxq "SCHED_REPLAY delayed=1 partial=2 zero=1 invalid=3 causal_credit=0" "$out/ten.log"
check_inputs
echo "752 inputs verified after $1"
