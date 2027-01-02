"""Independent audit of all releases and the physical-time overlap on the host."""
from pathlib import Path
from struct import iter_unpack, pack, unpack_from
from collections import Counter
import base64, hashlib, math, zlib

PERIOD=1_000_000
import sys
if sys.argv[1:] not in ([],["minute"],["complete"],["soak"],["endurance"],["hour"],["two-hour"]): raise ValueError("profile")
TWO_HOUR=sys.argv[1:]==["two-hour"]
SECONDS=7200 if TWO_HOUR else 3600 if sys.argv[1:]==["hour"] else 2000 if sys.argv[1:]==["endurance"] else 300 if sys.argv[1:]==["soak"] else 60 if sys.argv[1:] else 10
COMPLETE=TWO_HOUR or sys.argv[1:] in (["complete"],["soak"],["endurance"],["hour"])
WINDOWS=SECONDS*1000

def need(valid, message):
    if not valid: raise ValueError(message)

class Trace:
    # Full scans and cross-links must both see the same immutable raw records.
    def __init__(self,data,width):
        self.data, self.stride, self.fmt = data, 8*width, f"<{width}Q"
        need(len(data)%self.stride==0, "incomplete trace")
    def __len__(self):
        return len(self.data)//self.stride
    def __iter__(self):
        return iter_unpack(self.fmt,self.data)
    def __getitem__(self,k):
        if not 0<=k<len(self): raise IndexError(k)
        return unpack_from(self.fmt,self.data,k*self.stride)

def read(name,width):
    data=Path("servo-"+name+".bin").read_bytes()
    print("RAW_SHA256",name,hashlib.sha256(data).hexdigest(),len(data))
    if TWO_HOUR: return Trace(data,width)
    return list(iter_unpack("<"+"Q"*width,data))

def signed(x):
    return x if x<1<<63 else x-(1<<64)

def timing(rows,start,period,count):
    expected=start
    late=[]
    arrivals=[]
    completions=[]
    skips=[]
    prev=start-1
    for due,wake,decide,finish,skip,*_ in rows:
        need(due==expected and prev<wake and due<=wake<=decide<=finish, "release discontinuity")
        slot=(wake-start)//period
        need(0<=slot<count and slot==(due-start)//period+skip, "incorrect release slot")
        if skip: skips.append(((due-start)//period,skip))
        expected=start+(slot+1)*period
        if finish>=expected: late.append((slot,finish-expected))
        prev=finish
        arrivals.append(wake)
        completions.append(finish)
    empty=count-len(rows)
    if expected<start+period*count:
        skips.append(((expected-start)//period,(start+period*count-expected)//period))
    need(sum(k for _,k in skips)==empty,"missing count")
    return skips,late,arrivals,completions

def cases():
    for dropped in [0,1,7,9]:
        a=1000
        rows=[]
        for i in range(10):
            if i==dropped: continue
            t=a+10*i
            rows.append((t-10*(i==dropped+1),t,t+2,t+3,int(i==dropped+1)))
        checks=timing(rows,a,10,10)
        need(checks[0]==[(dropped,1)] and not checks[1],"omission detector")
    need(timing([(1,2,3,11,0)],1,10,1)[1]==[(0,0)],"boundary completion")
    bad=[[(1,2,3,4,0),(11,2,3,4,0)],[(1,2,3,4,0),(12,12,13,14,0)],[(1,11,12,13,0)]]
    for example in bad:
        try: timing(example,1,10,2)
        except ValueError: continue
        raise ValueError("failed negative control")
    print("SERVO_AUDIT_CONTROLS pass=8")

# Separate decoder. Use standard binary64 packing and a library CRC, with
# no Rust codec or links to the controller's internally computed checksum.
import binascii
def checksum(t,position,velocity):
    sec, ns = divmod(t,1_000_000_000)
    cdr = pack("<4BII",0,1,0,0,sec,ns)
    cdr += pack("<I12sII8s",10,b"base_link",1,6,b"slide")
    cdr += pack("<I4xdI4xdI",1,position/1_000_000,1,velocity/1000,0)
    need(len(cdr)==80,"wire size")
    return binascii.crc_hqx(cdr,65535)

def report_row(row,receipt,index):
    tick,sent,stamp,um,v,flags,crc=receipt
    need(tick==index==row[5] and (stamp,um,v,flags)==(row[2],*row[6:9]),"report identity")
    need(stamp<=sent<=row[3],"report clock")
    need(crc==checksum(stamp,um,signed(v)),"report CRC")
    return pack("<IIhHH",sent-stamp,um,signed(v),flags,crc)

def report_cases():
    row=(10,11,12,14,0,1,130000,2**64-2,0)
    receipt=[1,13,12,row[6],row[7],row[8],checksum(12,row[6],-2)]
    need(len(report_row(row,receipt,1))==14,"report data width")
    for field,value in enumerate([0,15,11,130001,1,1,receipt[-1]^1]):
        bad=receipt.copy()
        bad[field]=value
        try: report_row(row,bad,1)
        except ValueError: continue
        raise ValueError("invalid readback accepted")
    need(timing([(10,11,12,20,0)],10,10,1)[1]==[(0,0)],"inclusive final timestamp")
    print("SERVO_REPORT_TESTS valid=1 refused=8")

def report_proof(rows,receipts,start):
    need(len(rows)==len(receipts)>0,"report coverage")
    payload=bytearray()
    late=0
    for i,(r,p) in enumerate(zip(rows,receipts),1):
        payload.extend(report_row(r,p,i))
        boundary=start+((r[1]-start)//PERIOD+1)*PERIOD
        late+=p[1]>=boundary
    buf=base64.b64encode(zlib.compress(payload,9)).decode("ascii")
    print("SERVO_REPORT",len(rows),hashlib.sha256(payload).hexdigest(),len(buf))
    for offset in range(0,len(buf),3000):
        print("SERVO_REPORT_CHUNK",offset,buf[offset:offset+3000])
    print("SERVO_REPORT_GRID checked",len(rows),"sent_late",late,
          "max_to_send_ns",max(p[1]-p[2] for p in receipts),
          "max_readback_ns",max(r[3]-p[1] for r,p in zip(rows,receipts)),flush=True)


def percentile(v,p):
    return sorted(v)[math.ceil(len(v)*p)-1]

def analyze():
    [(start,period,count)]=read("window",3)
    need((period,count)==(PERIOD,WINDOWS) and start>0,"predeclared test")
    ctrl=read("control",19)
    net=read("brain",10)
    eyes=read("eyes",12)
    missing,late,incoming,outgoing=timing(ctrl,start,period,count)
    for label,t in (("release",incoming),("publish",outgoing)):
        jitter=[abs(b-a-period) for a,b in zip(t,t[1:])]
        print("SPACING_NS",label,"median",percentile(jitter,.5),"p99",percentile(jitter,.99),
              "max",max(jitter),"over_200us",sum(v>200_000 for v in jitter),
              "over_500us",sum(v>500_000 for v in jitter))
    print("SERVO_GRID epoch_ns",start,"period_ns",period,"windows",count,
          "issues",len(ctrl),"missed",count-len(ctrl),"late",len(late),
          "holes",missing[:15],"overruns",late[:15],flush=True)
    report=b"".join(pack("<QII",t-start,d-t,f-d) for _,t,d,f,*_ in ctrl)
    buf=base64.b64encode(zlib.compress(report,9)).decode("ascii")
    print("SERVO_CLOCK",len(ctrl),hashlib.sha256(report).hexdigest(),len(buf))
    for n in range(0,len(buf),3000):
        print("SERVO_CHUNK",n,buf[n:n+3000])
    if COMPLETE:
        report_cases()
        report_proof(ctrl,read("report",7),start)
    # Bind every output to its actual source sample, model and image.
    end=start+period*count
    def second(t): return (t-start)//1_000_000_000
    neural=Counter()
    frames=Counter()
    moving=Counter()
    sources=Counter()
    last=0
    for i,(seq,k,sensed,begun,done,off,*scores) in enumerate(net,1):
        need(seq==i and last<k<=len(ctrl) and sensed==ctrl[k-1][2] and
             start<=sensed<=begun<=done and abs(signed(off))<=10,"neural history")
        side=250_000-ctrl[k-1][6]
        need(side*signed(off)>=0, "outward offset")
        if done<end: neural[second(done)]+=1
        last=k
    for i,(seq,stamp,check,begun,done,label,box,score,k,um,speed,due) in enumerate(eyes,1):
        need(seq==i and start<=due<=stamp<=begun<=done and label<=14,"exposure order")
        if k:
            need(0<k<=len(ctrl) and ctrl[k-1][2]<=stamp and (um,speed)==ctrl[k-1][6:8],
                 "camera position")
        if done<end:
            frames[second(done)]+=1
            if speed: moving[second(done)]+=1
    ages=[]
    for index,row in enumerate(ctrl,1):
        due,wake,now,finish,skip,tick,um,v,flags,k,sensed,done,seq,frame,seen,label,cap,reason,goal=row
        speed=signed(v)
        need(tick==index and 20_000<=um<=480_000 and cap in (0,48,160)
             and abs(speed)<=cap and not (speed and (skip or flags&1)), "unsafe envelope")
        if seq:
            need(seq<=len(net) and (k,sensed,done)==(net[seq-1][1],net[seq-1][2],net[seq-1][4])
                 and done<=now,"model linkage")
        if frame:
            need(frame<=len(eyes) and eyes[frame-1][1]==seen and eyes[frame-1][5]==label
                 and eyes[frame-1][4]<=now,"vision linkage")
        if speed:
            need(frame and seq and 0<tick-k<=2 and now-sensed<=2*period and
                 0<=now-seen<90_000_000 and reason in (1,2,8),"stale motion")
            ages.append(now-sensed)
            sources[seq]+=1
    print("SERVO_OVERLAP neural_per_sec",*[neural[k] for k in range(SECONDS)],
          "vision_per_sec",*[frames[k] for k in range(SECONDS)],
          "camera_while_moving",sum(moving.values()))
    print("SERVO_POLICY moving",len(ages),"accepted_moving",len(sources),
          "max_advice_age_ns",max(ages,default=0),"positions",len(set(x[6] for x in ctrl)),
          "reasons",sorted(Counter(x[17] for x in ctrl).items()),"max_pub_work_ns",max(r[3]-r[1] for r in ctrl))
    need(all(neural[k]>100 and frames[k]>=15 for k in range(SECONDS)),"overlap per second")
    if SECONDS>=60:
        print("MINUTE_MOTION",*[moving[k] for k in range(SECONDS)],flush=True)
        need(sum(frames.values())==30*SECONDS and all(frames[k]>=29 for k in range(SECONDS)),
             "full camera workload")
        need(all(r[-1]==start+i*33_333_333 for i,r in enumerate(eyes)),
             "camera skipped an exposure")
        need(all(sum(moving[j] for j in range(k,k+10))>30 for k in range(0,SECONDS,10))
             and len(ages)>150*SECONDS and len(sources)>75*SECONDS,"motion during every block")
    if COMPLETE:
        need(all(frames[k]==30 and neural[k]==1000 for k in range(SECONDS)),
             "full per-second inference and vision workload")
    need(len(set(s[6:] for s in net))>500 and len(set(r[2] for r in eyes))>20, "changing inference and pixels")
    need(len(ages)>1500 and len(sources)>750 and sum(moving.values())>30 and
         any(r[17]==3 and not r[7] for r in ctrl),"movement and obstacle controls")
    need(not missing and not late and len(ctrl)==count,"1 ms grid did not close")
    print(f"SERVO_PASS 1000Hz windows={count} missed=0 late=0 simulated_plant=true")

if __name__=="__main__":
    cases()
    analyze()
