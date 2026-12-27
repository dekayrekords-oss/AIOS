"""Read-only bridge from the guest's bounded, CRC-framed vision journal.
The camera worker and slide continue with this entire module unplugged.
"""
from pathlib import Path
import os,stat,struct,binascii,time,re
SIZES={b'A':6,b'C':5,b'R':23,b'P':5,b'Z':8}
NAMES=('Clear belt','Lucky cat','Red car','Toy truck','Green frog','Glue bottle','Wood house','Orange mug','Telephone','Soda can','Rubber duck','Pear','Blue ring','Unknown object','No image')
PERIOD=33_333_333
TTL=90_000_000
def signed(v):
    return v if v<2**63 else v-2**64
def require(v,why):
    if not v:raise ValueError(why)
def decode(raw,partial=False):
    pos=0
    while pos<len(raw):
        if len(raw)-pos<6 and partial:break
        require(raw[pos:pos+4]==b'EYE1' and len(raw)-pos>=6,'vision framing')
        kind=raw[pos+4:pos+5];n=raw[pos+5]
        require(SIZES.get(kind)==n,'vision message size')
        end=pos+8*n+8
        if end>len(raw) and partial:break
        require(end<=len(raw) and binascii.crc_hqx(raw[pos:end-2],65535)==int.from_bytes(raw[end-2:end],'little'),'vision CRC')
        yield kind,struct.unpack_from('<%dQ'%n,raw,pos+6)
        pos=end

def secure(p,fd):
    s=os.fstat(fd)
    require(p.resolve()==p and os.path.samestat(s,p.lstat()) and stat.S_ISREG(s.st_mode) and s.st_uid==os.getuid() and stat.S_IMODE(s.st_mode)==0o600 and s.st_nlink==1 and s.st_size<128*1024*1024,'journal identity')
    return s
class Eye:
    def __init__(self,private,stack):
        self.path=private/'vision.bin'
        self.fd=os.open(self.path,os.O_NOFOLLOW|os.O_RDONLY)
        stack.callback(os.close,self.fd)
        self.initial=secure(self.path,self.fd)
    def check(self):
        return secure(self.path,self.fd)
    def tail(self):
        size=self.check().st_size
        if size<8:return []
        start=max(0,size-32768)
        data=os.pread(self.fd,size-start,start)
        require(len(data)==size-start,'short journal read')
        if start:
            # Ignore only an initial partial record, never a bad interior CRC.
            i=data.find(b'EYE1')
            require(0<=i<200,'journal boundary')
            data=data[i:]
        return list(decode(data,partial=True))
    def fresh(self,sim):
        # Bound age using two clock domains separately. A fresh ROS sample
        # must have been stamped *after* the controller receipt. No timestamp
        # or words from a user's question can describe the camera.
        recent=self.tail()
        with sim.lock:
            if not sim.live:return
            o,asked,received=sim.live
            tick,stamp,sent=o['tick'],o['sample'],o['sent']
        basis=time.monotonic_ns()
        if not(0<asked<=received<=basis and 0<stamp<=sent):return
        for k,r in reversed(recent):
            if k!=b'R' or r[11]>tick:continue
            n,seq,ns,check,start,end,label,box,score,cap,why,step,release,um,prior,normal,speed,flags,mt,ms,done,count,skipped=r
            if why in (0,6,7) or not seq or not 0<ns<=start<=end<=release<=stamp:return
            age=sent-ns+basis-asked
            if age>=TTL:return
            if (b'C',(seq,ns,check)) not in {(t,v[:3]) for t,v in recent if t==b'C'}:return
            require(0<n and 0<step<=tick and seq==count+skipped and 0<=label<len(NAMES) and 0<=score<=100 and box<1<<32 and 0<why<=8,'invalid observation')
            x,y,w,h=box.to_bytes(4,'little')
            if box:require(x>=2 and y>=2 and w>=3 and h>=3 and x+w<=94 and y+h<=62,'camera ROI')
            if label==0:require(box==0 and score==100,'clear');limit,rule=160,1
            elif label==14:require(box==0 and score==0,'exposure');limit,rule=0,5
            elif label==13:require(score==0,'unknown');limit,rule=0,4
            else:
                require(score and box,'detection')
                extra=5 if label in (2,3) else 0
                limit,rule=(0,3) if x<60+extra and x+w>36-extra else (48,2)
            require((limit==cap and why==rule) or (why==8 and cap<limit and cap in (0,48)),'reported ceiling')
            speed=signed(speed)
            require(abs(speed)<=cap and (not flags&1 or speed==0) and (cap or flags&1) and 20000<=um<=480000,'rail sample')
            if not flags&1:require(0<step-mt<=2 and 0<ms<=done<=release and release-ms<=8_000_000,'advisory age')
            return dict(serial=n,seq=seq,ns=ns,check=check,label=label,name=NAMES[label],cap=cap,reason=why,
                        motion_tick=step,speed=speed,flags=flags,position_um=um,release=release,box=[x,y,w,h],
                        age_bound_ns=age,at_host_ns=basis,ros_tick=tick,ros_ns=stamp)
    def ask(self,sim,stop):
        deadline=time.monotonic()+.22
        for i in range(32):
            if stop.is_set():return
            value=self.fresh(sim)
            if value:return value
            if time.monotonic()>=deadline:return
            stop.wait(.007)
        return None

def interested(question):
    q=' '.join(re.findall(r'[a-z0-9]+',question.lower()))
    q=re.sub(r'^(?:please |can you |could you )','',q)
    if q in ('camera','vision','look','look around','what s ahead','what is ahead','what is there','what s in front of you','what is in front of you'):return True
    if re.fullmatch(r'why (?:is|did|has|was) (?:the )?(?:robot|slide|arm|it) (?:slow|stopped|holding|stop|paused|pause|slowing)(?: down| moving)?',q):return True
    if not re.match(r'^(?:show|describe|what|where|which|can|do|is|explain|check|read|identify|detect|recognize)\b',q):return False
    if not re.search(r'\b(?:camera|vision|image|scene|view|object|objects|items?|obstacles?|see|sees|detect|identify|recognize|looking|blocking|belt|ahead)\b',q):return False
    words=set(q.split())
    return len(q.split())<=16 and words<=set('a an my is be now seeing what it i you me ahead there blocking see sees looking at do on in to the view vision camera see is s your can could robot slide arm assistant what which live object objects visible right front of this that belt path lane frame image feed current show describe identify recognize detect scene status here picture snapshot item items obstacle obstacles where explain read check does'.split())

def question_for(v):
    return f"Frame {v['seq']}. Object: {v['name']}. Speed ceiling: {v['cap']} mm/s."
SEED=('<|im_start|>system\nYou interpret one historical robot camera observation. '
      'Reply with just the object name copied exactly, a slash, and the correct word. '
      'A speed ceiling of 0 means HOLD, 48 means SLOW, 160 means OPEN. Example: Pear / SLOW. '
      'Do not add other words.<|im_end|>\n').encode('ascii')

def initial(v):
    return f"Frame {v['seq']}: {v['name']}. Checking the recorded limit."
def explain(v,output):
    expected={0:'HOLD',48:'SLOW',160:'OPEN'}[v['cap']]
    check=bool(re.fullmatch(re.escape(v['name'])+r'\s*/\s*'+expected+r'\.?',output.strip(),re.I))
    label=v['name']
    x,_,w,_=v['box']
    why={1:'The path was clear.',2:'It was off to the '+('left' if x+w<=36 else 'right')+'.',3:'It crossed the protected lane.',4:'The object was unfamiliar.',5:'The camera image was invalid.',8:'Waiting for three fresh views.'}[v['reason']]
    speed=v['speed']
    movement=('Stationary' if speed==0 else ('Left' if speed<0 else 'Right')+f' at {abs(speed)} mm/s')
    prefix=f"Frame {v['seq']}: {label}. "
    if check:prefix+=f"Qwen read {expected}. "
    else:prefix+=f"Camera limit: {expected}. Qwen did not confirm. "
    return prefix+why+f" {movement} at tick {v['motion_tick']}.",check
