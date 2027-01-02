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



def paired(layout, scores):
    all_cpus=set(layout)
    need(all_cpus==set(range(4)) and all_cpus==set(scores) and
         len(set(layout.values()))==2, "need two SMT pairs")
    services={n for n in all_cpus if layout[n]==layout[0]}
    control=all_cpus-services
    need(len(services)==len(control)==2,"asymmetric topology")
    home,idle=sorted(control,key=lambda n:(scores[n],-n))
    model,=services-{0}
    return home,model,0,idle

def paired_controls():
    from itertools import permutations
    good=bad=0
    for shape in ((0,1,0,1),(0,0,1,1),(0,1,1,0)):
        for order in permutations(range(4)):
            rates={n:(index,9,0) for index,n in enumerate(order)}
            a,m,v,b=paired(dict(enumerate(shape)),rates)
            assert sorted([a,m,v,b])==[0,1,2,3] and v==0
            assert shape[m]==shape[v]!=shape[a]==shape[b] and order.index(a)<order.index(b)
            good+=1
    for shape in ((0,0,1),(0,0,1,1,2),(0,0,0,1),(0,1,1,1),(0,0,0,0),(0,1,2,3)):
        layout=dict(enumerate(shape))
        try:
            paired(layout,{k:(1,2,3) for k in layout})
        except ValueError:
            bad+=1
        else:
            raise AssertionError("accepted invalid service pair")
    need((good,bad)==(72,6),"layout controls")
    print("HOST_PAIR tested=72 refused=6",flush=True)


def main():
    need(len(sys.argv)==2 or (len(sys.argv)==3 and sys.argv[2] in ("minute","complete","soak","pair","watch","longwatch","endurance","hour","two-hour")), "profile")
    allowed = os.sched_getaffinity(0)
    need(len(allowed)>=3 and max(allowed)<1024, "three permitted vCPUs required")
    layout = core_layout(allowed)
    scores = lane_survey(allowed)
    if sys.argv[2:] in (["watch"],["longwatch"]):
        paired_controls()
        home,model,vision,spare=paired(layout,scores)
        print("SERVO_AFFINITY",home,model,vision,flush=True)
        print("WATCH_CPU",home,"model",model,"camera",vision,"unused",spare,flush=True)
        subprocess.run([sys.argv[1],str(home),str(model),str(vision)],
                       check=True,timeout=335 if sys.argv[2:]==["longwatch"] else 85)
        return
    if sys.argv[2:]==["pair"]:
        paired_controls()
        home,model,vision,reserve=paired(layout,scores)
        print("SERVO_AFFINITY",home,model,vision,flush=True)
        print("SERVO_PAIR",home,reserve,"model",model,"camera",vision,flush=True)
        subprocess.run([sys.argv[1],str(home),str(model),str(vision),str(reserve)],check=True,timeout=85)
        return
    ctrl = min(allowed,key=lambda n:(scores[n],n==0,-n))
    brain = min(allowed-{ctrl},key=lambda n:(layout[n]==layout[ctrl],scores[n],n))
    eyes = min(allowed-{ctrl,brain},key=lambda n:(layout[n]==layout[ctrl],layout[n]==layout[brain],scores[n],n))
    print("SERVO_AFFINITY",ctrl,brain,eyes,flush=True)
    limit = 7440 if sys.argv[2:]==["two-hour"] else 3720 if sys.argv[2:]==["hour"] else 2060 if sys.argv[2:]==["endurance"] else 335 if sys.argv[2:]==["soak"] else 85 if len(sys.argv)==3 else 25
    subprocess.run([sys.argv[1],str(ctrl),str(brain),str(eyes)],check=True,timeout=limit)

if __name__=="__main__": main()
