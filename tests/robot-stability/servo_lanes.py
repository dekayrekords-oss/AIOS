"""Choose logical CPUs once, before the first release. No privileged knobs."""
import os, re, json, sys, time, subprocess
from pathlib import Path

def need(ok,msg):
    if not ok: raise ValueError(msg)

def core_layout(allowed):
    cores = {}
    for n in sorted(allowed):
        p = Path("/sys/devices/system/cpu/cpu%d/topology" % n)
        pkg = int((p/"physical_package_id").read_text())
        cid = int((p/"core_id").read_text())
        peers = (p/"thread_siblings_list").read_text().strip()
        need(pkg >= 0 and cid >= 0 and re.fullmatch(r"[0-9,-]{1,192}",peers), "processor topology")
        cores[n] = (pkg,cid)
        print("CPU_CORE logical", n, "package",pkg, "core",cid, "peers",peers,flush=True)
    return cores



def host_counts(mask, raw):
    rows = raw.splitlines()
    need(rows and rows[0] in ("version 15", "version 16", "version 17"), "unknown scheduler format")
    result = {}
    for line in rows[1:]:
        fields = line.split()
        if not fields or not re.fullmatch(r"cpu[0-9]+", fields[0]):
            continue
        cpu = int(fields[0][3:])
        if cpu not in mask:
            continue
        need(cpu not in result and len(fields) == 10 and all(x.isdecimal() for x in fields[1:]),
             "invalid scheduler counters")
        result[cpu] = tuple(map(int, fields[7:10]))
    need(set(result) == mask, "scheduler membership")
    return result


def lane_cost(samples):
    score = [0, 0, 0]
    for left, right in zip(samples, samples[1:]):
        run, waiting, slices = (b-a for a, b in zip(left, right))
        need(min(run, waiting, slices) >= 0, "scheduler counters went backwards")
        score[0] = max(score[0], run + waiting)
        score[1] += run + waiting
        score[2] += slices
    return tuple(score)


def lane_survey(allowed):
    # Read aggregate counters for the job's allowed processors once. The
    # mission uses the chosen masks throughout, even if the host gets busier.
    history = {cpu: [] for cpu in allowed}
    t = time.monotonic_ns()
    for index in range(13):
        if index:
            time.sleep(0.100)
        counts = host_counts(allowed, Path("/proc/schedstat").read_text())
        for cpu, record in counts.items():
            history[cpu].append(record)
    print("SURVEY_TIME", time.monotonic_ns()-t, flush=True)
    scores = {}
    for cpu in sorted(allowed):
        rows = history[cpu]
        scores[cpu] = lane_cost(rows)
        deltas = [[b-a for a,b in zip(previous,current)] for previous,current in zip(rows,rows[1:])]
        print("SURVEY_CPU", cpu, *scores[cpu], json.dumps(deltas, separators=(",",":")), flush=True)
    return scores



def main():
    need(len(sys.argv)==2 or (len(sys.argv)==3 and sys.argv[2] in ("minute","complete","soak")), "profile")
    allowed = os.sched_getaffinity(0)
    need(len(allowed)>=3 and max(allowed)<1024, "three permitted vCPUs required")
    layout = core_layout(allowed)
    scores = lane_survey(allowed)
    ctrl = min(allowed,key=lambda n:(scores[n],n==0,-n))
    brain = min(allowed-{ctrl},key=lambda n:(layout[n]==layout[ctrl],scores[n],n))
    eyes = min(allowed-{ctrl,brain},key=lambda n:(layout[n]==layout[ctrl],layout[n]==layout[brain],scores[n],n))
    print("SERVO_AFFINITY",ctrl,brain,eyes,flush=True)
    subprocess.run([sys.argv[1],str(ctrl),str(brain),str(eyes)],check=True,timeout=335 if sys.argv[2:]==["soak"] else 85 if len(sys.argv)==3 else 25)

if __name__=="__main__": main()
