"""Additional time and motion evidence. The original full auditor runs separately."""
from bisect import bisect_right
from collections import Counter
from pathlib import Path
from struct import iter_unpack, Struct
import sys

MS = 1_000_000
SEC = 1000 * MS
if sys.argv[1:] not in ([], ["endurance"], ["hour"], ["two-hour"]):
    raise ValueError("profile")
TWO_HOUR = sys.argv[1:] == ["two-hour"]
HOUR = TWO_HOUR or sys.argv[1:] == ["hour"]
EXTENDED = HOUR or sys.argv[1:] == ["endurance"]
SECONDS = 7200 if TWO_HOUR else 3600 if HOUR else 2000 if EXTENDED else 300


def need(condition, field):
    if not condition:
        raise ValueError(field)


class PackedRows:
    """Keep the exact bytes. Do not retain millions of expanded Python tuples."""
    def __init__(self, payload, width):
        self.record = Struct("<" + "Q" * width)
        self.payload = payload
        need(len(payload) % self.record.size == 0, "partial row")

    def __len__(self):
        return len(self.payload) // self.record.size

    def __iter__(self):
        return self.record.iter_unpack(self.payload)

    def __getitem__(self, index):
        if not 0 <= index < len(self):
            raise IndexError(index)
        return self.record.unpack_from(self.payload, index * self.record.size)


def rows(name, width):
    payload = Path("servo-" + name + ".bin").read_bytes()
    if TWO_HOUR:
        return PackedRows(payload, width)
    return list(iter_unpack("<" + "Q" * width, payload))


def check_relay(ctrl, start):
    owners = Path("servo-owners.bin").read_bytes()
    need(len(owners) == 8 * len(ctrl), "one owner per command")
    counts = [0, 0, 0]
    misses = set(range(736983, 736988)) | {2616287, 2616288}
    covered = set()
    peak = 0
    for row, (owner,) in zip(ctrl, iter_unpack("<Q", owners)):
        due, wake, _, done, skip = row[:5]
        slot = (due - start) // MS
        need(owner in (0, 1, 2) and wake - due >= 60_000 * owner, "owner timing")
        counts[owner] += 1
        if owner:
            peak = max(peak, done - due)
        if slot in misses:
            need(owner == 2 if slot >= 2616287 else owner > 0, "withheld lead")
            if not skip and done - due < MS:
                covered.add(slot)
    print("MOTION_RELAY commands=%d lead=%d first=%d second=%d" %
          (len(ctrl), *counts), flush=True)
    print("MOTION_COVER forced=%d other=%d peak_ns=%d" %
          (len(covered), counts[1]+counts[2]-len(covered), peak), flush=True)
    need(covered == misses, "previous hole coverage")


def measure():
    [(start, period, total)] = rows("window", 3)
    need(start > 0 and period == MS and total == 1000 * SECONDS, "mission size")
    stop = start + total * MS
    ctrl, report = rows("control", 19), rows("report", 7)
    eyes, brain = rows("eyes", 12), rows("brain", 10)
    need(0 < len(ctrl) == len(report) <= total and eyes and brain, "logs")
    prev = 130_000
    distance = forward = reverse = halted = changed = 0
    travel = Counter()
    misses = late = 0
    stalls = []
    due = start
    delays, costs = [], []
    for i, (r, p) in enumerate(zip(ctrl, report), 1):
        planned, wake, decide, done, skipped, tick, um, speed = r[:8]
        slot = (wake - start) // MS
        need(planned == due and due <= wake <= decide <= p[1] <= done
             and wake < stop and p[0] == tick == i, "time order")
        need((wake - due) // MS == skipped, "lost releases")
        due = start + (slot + 1) * MS
        misses += skipped
        late += done >= due
        if (skipped or done >= due) and len(stalls) < 12:
            stalls.append((slot, skipped, wake-planned, decide-wake, p[1]-decide, done-p[1]))
        delays.append(wake - planned)
        costs.append(done - wake)
        delta = um - prev
        if delta:
            need(speed and not skipped and not (r[8] & 1) and
                 (speed < 1 << 63) == (delta > 0), "move direction")
            distance += abs(delta)
            forward += delta > 0
            reverse += delta < 0
            changed += 1
            travel[slot // 10000] += abs(delta)
        if r[17] == 3:
            need(speed == 0 and r[16] == 0, "blocked motion")
            halted += 1
        prev = um
    misses += (stop - due) // MS
    need(misses == total - len(ctrl), "tail")
    if stalls:
        print("MOTION_STALL slot_skip_wake_sample_send_readback_ns", stalls, flush=True)
    print("MOTION_GRID seconds", SECONDS, "slots", total, "written", len(ctrl),
          "missed", misses, "late", late, "max_wake_ns", max(delays),
          "p99_wake_ns", sorted(delays)[(99 * len(delays) - 1) // 100],
          "max_work_ns", max(costs), "max_finish_from_due_ns",
          max(r[3]-r[0] for r in ctrl), flush=True)
    print("MOTION_PATH travel_um", distance, "moving_steps", changed, "positive", forward,
          "negative", reverse, "min_um", min(r[6] for r in ctrl),
          "max_um", max(r[6] for r in ctrl), "blocked_steps", halted,
          "ten_second_travel_um", *(travel[k] for k in range(SECONDS // 10)), flush=True)

    # Intersect measured inference and classifier intervals with a confirmed
    # moving command, ending conservatively at the next decision. An interval
    # overlap is not proof that both vCPUs executed every nanosecond.
    neural = Counter()
    frames = Counter()
    in_motion = 0
    starts = []
    for seq, n in enumerate(brain, 1):
        need(n[0] == seq and 1 <= n[1] <= len(ctrl) and
             ctrl[n[1]-1][2] == n[2] <= n[3] <= n[4] and
             (seq == 1 or brain[seq-2][4] <= n[3]), "advice order")
        starts.append(n[3])
        if n[4] < stop:
            neural[(n[4] - start) // SEC] += 1
            in_motion += bool(ctrl[n[1]-1][7])
    moving_frames = simultaneous = overlap_ns = 0
    simultaneous_blocks = set()
    peak_readout = peak_response = 0
    for index, f in enumerate(eyes):
        release = start + MS + index * SEC // 30
        need(f[11] == start + index * 33_333_333 and f[11] <= release - 100_000 <= f[1],
             "exposure phase")
        need(max(f[1], release) <= f[3] < f[4] < stop, "classifier phase")
        peak_readout = max(peak_readout, f[3]-f[1])
        peak_response = max(peak_response, f[4]-f[1])
        if f[4] < stop:
            frames[(f[4] - start) // SEC] += 1
        if not f[10] or f[4] >= stop:
            continue
        need(0 < f[8] <= len(ctrl) and ctrl[f[8]-1][6:8] == f[9:11], "moving image")
        moving_frames += 1
        j = max(0, bisect_right(starts, f[3]) - 1)
        while j < len(brain) and starts[j] < f[4]:
            n = brain[j]
            k = n[1] - 1
            right = ctrl[k+1][2] if k+1 < len(ctrl) else stop
            lo = max(n[3], f[3], report[k][1])
            hi = min(n[4], f[4], right, stop)
            if hi > lo and ctrl[k][7]:
                simultaneous += 1
                overlap_ns += hi - lo
                simultaneous_blocks.add((lo-start) // (10*SEC))
                break
            j += 1
    print("MOTION_LOAD inferences", len(brain), "vision", len(eyes),
          "neural_moving", in_motion, "camera_moving", moving_frames,
          "overlapping_moving_frames", simultaneous, "overlap_ns_lower", overlap_ns,
          "overlap_blocks", len(simultaneous_blocks),
          "min_neural_hz", min(neural[k] for k in range(SECONDS)),
          "min_camera_hz", min(frames[k] for k in range(SECONDS)),
          "peak_infer_ns", max(n[4]-n[3] for n in brain),
          "peak_classify_ns", max(f[4]-f[3] for f in eyes), flush=True)
    need(forward and reverse and halted and all(travel[k] > 0 for k in range(SECONDS//10)),
         "bidirectional motion, blocking and sustained distance")
    print("MOTION_SENSOR frames=%d max_to_classify_ns=%d max_response_ns=%d" %
          (len(eyes), peak_readout, peak_response), flush=True)
    if HOUR:
        check_relay(ctrl, start)
    # The worker records the completion timestamp and a second timestamp
    # after the atomic selection, both outside any retrospective replay.
    elect = rows("choices", 3)
    need(len(elect) == len(brain) == len(ctrl) == total, "one elected inference per tick")
    selected = Counter()
    recoveries = []
    peer_late = 0
    peak = 0
    slowest = []
    minute_peak = worst = 0
    minute_count = over_250 = over_500 = 0
    minute_ctrl = minute_standby = 0
    for i, (r, n, e) in enumerate(zip(ctrl, brain, elect), 1):
        tick, lane, published = e
        due = start + (i - 1) * MS
        need(tick == i == n[0] == n[1] == r[5] and lane in (1, 2), "election identity")
        need(r[0] == due <= r[2] == n[2] <= n[3] <= n[4] <= published, "election order")
        selected[lane] += 1
        if lane == 2:
            recoveries.append(i)
        if HOUR:
            elapsed = published - due
            need(lane == 1 or n[3] - due >= 40_000, "early standby")
            if elapsed > peak:
                worst = (tick, lane)
            if elapsed > minute_peak:
                minute_peak = elapsed
                detail = (tick, lane, n[2]-due, n[3]-n[2], n[4]-n[3], published-n[4])
            minute_standby += lane == 2
            minute_ctrl = max(minute_ctrl, r[3]-due)
            over_250 += elapsed > 250_000
            over_500 += elapsed > 500_000
            if i % 60_000 == 0:
                minute_count += 1
                need(minute_peak > 0 and sum(detail[2:]) == minute_peak, "timing parts")
                print(("MOTION_MINUTE minute=%d ticks=60000 peak_ns=%d tick=%d lane=%d "
                       "sample_ns=%d pickup_ns=%d compute_ns=%d confirm_ns=%d "
                       "control_peak_ns=%d standby=%d") %
                      (minute_count, minute_peak, *detail, minute_ctrl, minute_standby))
                minute_peak = minute_ctrl = minute_standby = 0
        peak = max(peak, published - due)
        if published >= due + MS:
            peer_late += 1
            if len(slowest) < 10:
                slowest.append((i, lane, n[3]-due, n[4]-n[3], published-due))
    print("MOTION_ELECTION ticks=%d primary=%d backup=%d latest_ns=%d late=%d" %
          (total, selected[1], selected[2], peak, peer_late), flush=True)
    if slowest:
        print("MOTION_OVERRUN tick_lane_begin_cost_confirmed", slowest, flush=True)
    if HOUR:
        need(minute_count == SECONDS // 60 and worst, "whole-hour coverage")
        print("MOTION_MARGIN tick=%d lane=%d worst_ns=%d slack_ns=%d" %
              (*worst, peak, MS-peak), flush=True)
        print("MOTION_TAIL previous_ns=925753 improvement_ns=%d over_250us=%d over_500us=%d" %
              (925_753-peak, over_250, over_500), flush=True)
    need(peer_late == 0, "late inference confirmation")
    starts = [20001, 500001, 1000001, 1500001, 1999997] if EXTENDED else [20001]
    if HOUR:
        starts.extend([2_500_001, 3_000_001, 3_599_997])
    if TWO_HOUR:
        starts += [3_600_000 + i for i in starts]
    expected = {i+k for i in starts for k in range(3)}
    need(expected.issubset(recoveries), "standby handoff")
    print("MOTION_RECOVERY injected=%d standby_live=%d other_standby=%d" %
          (len(expected), len(expected), selected[2]-len(expected)), flush=True)
    need(in_motion and moving_frames and simultaneous, "concurrent vision, AI and motion")
    need(len(eyes) == 30*SECONDS and simultaneous_blocks == set(range(SECONDS//10)),
         "three-way overlap in every ten-second block")
    if HOUR:
        need(peak < 925_753, "did not improve the prior worst AI confirmation")
    print("MOTION_CROSSCHECK matched=true synthetic=true hardware=false")


if __name__ == "__main__":
    measure()
