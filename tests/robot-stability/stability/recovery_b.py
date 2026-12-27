"""Test exact B141 bridge scheduling, wire parser, transfer and acknowledgment.
Only the endpoint process/stream backing and read-only simulation are doubles.
No real process, network, model, actuator or hardware is started by this file.
"""
from pathlib import Path
import importlib.util, hashlib, json, io, os, contextlib, re, struct, time
import sys, select, stat, tempfile, threading, zlib, binascii
from collections import Counter

Q = Path.cwd()
here = Q / 'stability'
pins = json.loads((here/'pinned.json').read_text())
def pinned(name):
    path = Q/name
    assert path.resolve()==path and not path.is_symlink()
    assert hashlib.sha256(path.read_bytes()).hexdigest()==pins[name]
    return path

def mod(name):
    p=pinned('records/'+name+'.py')
    spec=importlib.util.spec_from_file_location(name,p)
    m=importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m

chat=mod('vision_reply')
eyes=mod('eye')
assert chat.WIDTH==12 and chat.MAX_REQUEST==192 and chat.MAX_REPLY==768
# The bridge uses named FIFOs inside an exclusive directory. Its producer
# and consumer share no file handles with other workers or a live guest.
os.umask(0o077)
stats=Counter()
passed=[]
def mark(item):
    assert item not in passed
    passed.append(item)
    print('passed',item,flush=True)

def expect_fail(f,*args):
    try: f(*args)
    except (ValueError, KeyError, OverflowError, UnicodeError, chat.Failed):return
    raise AssertionError('accepted a negative control')

def sse(data):
    return b'data: '+json.dumps(data,ensure_ascii=False).encode()+b'\n\n'
def stream(prompt,slot,chunks):
    total=14
    rows=[]
    for i,token in enumerate(chunks):
        rows.append(dict(stop=False,id_slot=-1,index=0,content=token,
                         tokens_predicted=i+1,tokens_evaluated=total))
    n=len(rows)
    rows.append(dict(stop=True,truncated=False,id_slot=slot,index=0,
        model='stand-in',prompt=prompt,content='',stop_type='eos',
        generation_settings=dict(temperature=0,n_predict=144),
        timings=dict(cache_n=3,prompt_n=total-3,predicted_n=n),
        tokens_predicted=n,tokens_evaluated=total,tokens_cached=total+n-1))
    return rows
def receive(raw):
    return chat.stream_frames(io.BytesIO(raw),0,'sample prompt for local test',
                              'stand-in',lambda *_:None)

def protocol():
    text='sample prompt for local test'
    rows=stream(text,0,['A compact ','answer.'])
    wire=b''.join(map(sse,rows))
    raw,proof=receive(wire)
    assert raw==b'A compact answer.' and proof['read']==11 and proof['generated']==2
    for k in range(len(wire)-2):
        expect_fail(receive,wire[:k])
        stats['refused_stream_cuts']+=1
    for index,changes in [
        (0,dict(id_slot=1)),(0,dict(tokens_predicted=-1)),(0,dict(tokens_predicted=True)),
        (0,dict(index=1)),(0,dict(content=9)),(1,dict(tokens_evaluated=13)),
        (1,dict(tokens_predicted=1)),(1,dict(content='z'*16385)),
        (2,dict(id_slot=1)),(2,dict(stop_type='limit')),(2,dict(truncated=True)),
        (2,dict(prompt='previous prompt')),(2,dict(model='other')),
        (2,dict(tokens_cached=0)),(2,dict(tokens_predicted=3)),
        (2,dict(generation_settings=dict(temperature=0,n_predict=999))),
    ]:
        modified=rows.copy()
        modified[index]=dict(rows[index],**changes)
        expect_fail(receive,b''.join(map(sse,modified)))
        stats['refused_stream_fields']+=1
    for data in (wire+wire,sse(rows[2]),b'data: {"stop":true,"stop":false}\n'+wire,
                 b'data: {"value":NaN}\n',b'data: \xff\n',b'a'*32769+b'\n'):
        expect_fail(receive,data)
        stats['refused_malformed_streams']+=1
    assert chat.preview(b'<think>unverified scratch')==''
    assert chat.preview(b'<think>unverified scratch</think>Visible text he')=='Visible text'
    assert chat.clean(b'<think>private</think>Plain reply.<|im_end|>')=='Plain reply.'
    for bad in (b'',b' <think>never ended',b'<|im_start|>message',b'   ',b'\xff'):
        expect_fail(chat.clean,bad)
    mark('validated streaming and truncation')
    for n in range(1,193):
        q=('x'*n if n%2 else ('~?'*(n//2)))
        for kind in ('N1','Q1'):
            frm=chat.frame(kind,n,q)
            assert chat.parse(frm[:-1])==(kind=='N1',n,q)
            stats['round_trips']+=1
            damaged=bytearray(frm[:-1]);damaged[20+n//2]^=1
            assert chat.parse(bytes(damaged)) is None
            stats['rejected_crc_changes']+=1
    for q in ('',' ','a'*193,'multi\nline','a\x00b','🚲'):
        expect_fail(chat.user_line,q)
    for n in range(3,68):
        entries=[('q'+str(i)+' .'*(i%58),'text.'*(7+i%61)) for i in range(n)]
        ctx,count=chat.context(entries)
        assert count<=3 and len(ctx)<=len(chat.context([])[0])+1024
        parts=chat.history_parts(ctx.decode(),'')
        assert parts[-1]==ctx.decode()
        assert all(b.startswith(a) and len(a)<len(b) for a,b in zip(parts,parts[1:]))
        for k in ('<|im_start|>','<|im_end|>','<think>','</think>'):
            for p in parts[:-1]:
                assert not any(a.start()<len(p)<a.end() for a in re.finditer(re.escape(k),parts[-1]))
        stats['history_limits']+=1
    mark('framing, history and input limits')

# Isolated local readers intentionally expose no writable target or velocity.
class Simulation:
    def __init__(self):
        self.lock=threading.Lock()
        self.mode='normal'
        self.lamps=[]
        self.calls=0
    @property
    def live(self):
        if self.mode=='quiet':return None
        t=time.monotonic_ns()
        age=200_000_000 if self.mode=='old' else 200_000
        return (dict(tick=60,sample=1_010_000_000,sent=1_010_000_800),t-age,t)
    def state(self,n):
        assert type(n) is int and 0<=n<=4
        self.lamps.append(n)
    def ask(self):
        self.calls+=1
        return None if self.mode=='quiet' else (60,1_010_000_000,240,-24)
    def classify(self,seq,word):
        assert seq==60 and word in ('left','right','stopped')
        if self.mode=='expired':return None
        return 9_000_000,word=='left',True

def record(tag,row):
    b=b'EYE1'+tag+bytes([len(row)])+struct.pack('<%dQ'%len(row),*row)
    return b+struct.pack('<H',binascii.crc_hqx(b,65535))
def camera():
    row=[50,50,1_000_000_000,5432,1_001_000_000,1_002_000_000,
         10,int.from_bytes(bytes([41,18,15,20]),'little'),91,0,3,59,
         1_008_000_000,240_000,0,0,0,1,58,1_004_000_000,1_005_000_000,50,0]
    return record(b'C',row[1:4]+[239_000,0])+record(b'R',row)

# All subprocess operations and socket connections are replaced *within this
# process*. Real Transfer uses http.client.HTTPResponse over this byte stream.
class NoChild:
    def __init__(self,n):
        self.pid=-10000-n
        self.returncode=None
    def poll(self):return self.returncode
    def terminate(self):
        assert self.returncode is None
        self.returncode=-15
    def wait(self,timeout=None):
        assert self.returncode is not None
        return self.returncode

class Plan:
    mode='normal'
    prompts=[]
    endpoints=[]
    blocking=threading.Event()
    count=0
    def select(self,kind):
        self.mode=kind
        self.blocking.clear()
    def apply(self,req,end):
        self.prompts.append((end.channel,req['prompt']))
        slot=req['id_slot']
        assert end.channel==slot and req['stream'] is True
        assert req['n_predict']==144 and req['seed']==1234
        prompt=req['prompt']
        if slot:
            assert prompt.encode()==chat.SENSOR_PREFIX+b'-24:'
            pieces=['Right' if self.mode=='wrong' else 'Left']
        elif prompt.startswith(eyes.SEED.decode()):
            assert 'Frame 50. Object: Rubber duck. Speed ceiling: 0 mm/s.' in prompt
            pieces=['Rubber duck / OPEN' if self.mode=='unsafe' else 'Rubber duck / HOLD']
        else:
            pieces=['A private stable reply ','arrived successfully.']
        chunks=stream(prompt,slot,pieces)
        if self.mode=='malformed':
            chunks[-1]['model']='incorrect'
        if self.mode=='died':
            end.proc.returncode=9
            return sse(chunks[0])
        if self.mode=='cracked':return b'data: {"stop":false\n'
        if self.mode=='cutoff':chunks.pop()
        if self.mode=='time':raise TimeoutError('simulated read timeout')
        if self.mode=='hang':
            self.blocking.set()
            if not end.stop.wait(3):raise AssertionError('worker did not receive cancellation')
            raise OSError('test socket interrupted')
        return b''.join(map(sse,chunks))
plan=Plan()

class MockSocket:
    def __init__(self,ep):self.ep=ep
    def __enter__(self):return self
    def __exit__(self,*exc):pass
    def settimeout(self,d):assert d in (4,45)
    def shutdown(self,how):assert self.ep.stop.is_set()
    def sendall(self,b):
        lines,payload=b.split(b'\r\n\r\n',1)
        if lines.startswith(b'GET /health '):
            assert not payload
            buf=b'{"status":"ok"}'
        else:
            assert lines.startswith(b'POST /completion HTTP/1.1\r\nHost: localhost\r\n')
            assert lines.endswith(('Content-Length: '+str(len(payload))).encode())
            buf=plan.apply(json.loads(payload),self.ep)
        self.rx=io.BytesIO(b'HTTP/1.1 200 OK\r\nContent-Length: '+str(len(buf)).encode()+b'\r\nConnection: close\r\n\r\n'+buf)
    def makefile(self,mode):
        assert mode=='rb'
        return self.rx

class FakeEndpoint:
    def __init__(self,slot):
        self.channel=slot
        self.weights='stand-in'
        self.stop=threading.Event()
        self.proc=NoChild(len(plan.endpoints))
        self.peer_id=self.proc.pid
        self.root=self
        self.identity=(slot,self.proc.pid)
        self.closed=False
        plan.endpoints.append(self)
    def check(self):
        assert self.proc.poll() is None and not self.stop.is_set()
    def open(self):
        self.check()
        return MockSocket(self)

def fake_close(ep,identity,peer_id):
    assert ep in plan.endpoints and ep.identity==identity and ep.peer_id==peer_id
    assert ep.stop.is_set() and ep.proc.poll() is not None and not ep.closed
    ep.closed=True

def forbid(*args,**kwargs):raise AssertionError('real external operation attempted')
chat.sp.Popen=forbid
chat.socket.socket=forbid
chat.close_ipc=fake_close
chat.LocalModel._endpoint=lambda self,ch:FakeEndpoint(ch)

def read_bytes(fd,n):
    out=b''
    deadline=time.monotonic()+4
    while len(out)<n:
        left=deadline-time.monotonic()
        assert left>0 and select.select([fd],[],[],left)[0],('serial timeout',len(out),n)
        piece=os.read(fd,n-len(out))
        assert piece
        out+=piece
    return out

class Guest:
    def __init__(self,link):
        self.link=link
        self.seq=0
        self.rx=link.to_guest
        self.tx=link.from_guest
    def send(self,data):assert os.write(self.tx,data)==len(data)
    def sync(self):
        self.seq+=1
        self.send(chat.frame('B1',self.seq,'ready'))
        assert read_bytes(self.rx,12)==chat.token(self.seq)
        self.link.check()
        assert self.link.model.staged is None
        jobs=self.link.model.jobs
        assert set(jobs) in (set(),{'boot'},{'sensor_boot'})
        for name,task in list(jobs.items()):
            assert task.done.wait(1) and task.result is True and not task.error
            assert task.slot is None and task.endpoint.channel==int(name=='sensor_boot')
            stats['checked_opposite_lane']+=1
        stats['barriers']+=1
    def begin(self,q,reset=False):
        self.seq+=1
        self.send(chat.frame('N1' if reset else 'Q1',self.seq,q))
    def receive(self,completion=b'\x04'):
        assert read_bytes(self.rx,1)==b'\n'
        b=bytearray()
        for i in range(1,800):
            value=read_bytes(self.rx,1)
            if value==b'\n':
                k,seq,content=b[:-9].decode().split(' ',2)
                assert b[-9]==32 and len(b[-8:])==8
                assert k in ('R1','P1','E1') and int(seq,16)==self.seq
                assert int(b[-8:],16)==zlib.crc32(b[:-9])
                assert all(32<=v<127 for v in b) and 0<len(content)<=768
                self.send(completion)
                stats[k]+=1
                return k,content
            b.extend(value)
            if i%12==0:self.send(b'\x06')
        raise AssertionError('unbounded response')
    def exchange(self,q,mode='normal',reset=False,finish=b'\x04'):
        plan.select(mode)
        self.begin(q,reset)
        seen=[]
        while True:
            assert len(seen)<14
            k,text=self.receive(finish)
            seen.append((k,text))
            if k!='P1' or finish!=b'\x04':break
        self.sync()
        return seen
    def ordinary(self,q):
        seen=self.exchange(q)
        assert seen[-1]==('R1','A private stable reply arrived successfully.')
        assert seen[0][0]=='P1' and seen[-1][1].startswith(seen[0][1])
        assert self.link.model.history[-1]==(q,seen[-1][1])
        return seen

def exercise():
    sim=Simulation()
    with contextlib.ExitStack() as stack:
        priv=Path(tempfile.mkdtemp(prefix='bridge-',dir=os.environ['CARGO_TARGET_DIR']))
        with (priv/'vision.bin').open('xb') as f:f.write(camera())
        def check():
            stats['model_checks']+=1
            if plan.mode=='refuse':raise chat.Failed('Test integrity refusal.')
        common=dict(SIMULATION=sim,eyes=vars(eyes),check_model=check,PRELOAD_LOCAL_MODEL=False)
        link=chat.Bridge(common,priv,stack,audit=False)
        g=Guest(link)
        m=link.model
        link.thread.start()
        stack.callback(link.close)
        g.send(b'firmware\n\n'+chat.HELLO+b'\n')
        g.sync()
        assert link.handshakes==1
        g.send(b'x'*350+b'\n')
        bad=chat.frame('Q1',8,'intact')
        g.send(bad.replace(b'intact',b'bogus!'))
        g.send(chat.frame('Q1',1,'duplicate'))
        g.sync()
        assert link.bad==3 and not link.events and not plan.prompts
        mark('handshake, bad input and sequence recovery')
        g.ordinary('what is a queue?')
        assert set(m.jobs)=={'sensor_boot'}
        g.ordinary('give me an example')
        assert 'what is a queue?' in plan.prompts[-1][1]
        assert len(m.history)==2 and link.events==[dict(kind='R1',delivered=True)]*2
        for case in ('malformed','died','cracked','cutoff','time','refuse'):
            previous=list(m.history)
            seen=g.exchange('should not commit '+case,case)
            assert seen[-1][0]=='E1' and m.history==previous and not m.child
            assert 'should not commit' not in seen[-1][1]
            assert all(e.closed for e in plan.endpoints)
            g.ordinary('fresh request after '+case)
            assert 'should not commit' not in plan.prompts[-1][1]
            assert len(m.history)<=3
            stats['worker_recoveries']+=1
        mark('six fault paths with a fresh next turn')
        previous=list(m.history)
        plan.select('hang')
        g.begin('unanswered question')
        assert plan.blocking.wait(2)
        start=time.monotonic_ns()
        g.send(b'\x1a')
        g.sync()
        elapsed=time.monotonic_ns()-start
        assert elapsed<2_000_000_000 and link.events[-1]==dict(kind='CANCEL',delivered=False)
        stats['cancel_to_barrier_ns']=elapsed
        assert m.history==previous and not m.jobs and not m.child
        assert all(e.closed for e in plan.endpoints)
        g.ordinary('answer after stop')
        assert 'unanswered' not in plan.prompts[-1][1]
        mark('interrupted blocked read and resume')
        previous=list(m.history)
        # Refuse a prefix in one turn, then refuse the final frame of the next.
        seen=g.exchange('unacknowledged preview',finish=b'\x1a')
        assert len(seen)==1 and seen[0][0]=='P1'
        assert m.history==previous and not m.child
        g.begin('reject this completed answer')
        assert g.receive()[0]=='P1'
        assert g.receive(b'\x15')[0]=='R1'
        g.sync()
        assert m.history==previous and not m.child
        g.ordinary('after the failed handshakes')
        assert 'unacknowledged' not in plan.prompts[-1][1]
        assert 'reject this completed' not in plan.prompts[-1][1]
        mark('unacknowledged previews and final frames')
        for mode,question in [('old','what do you see?'),('quiet','camera'),('quiet','robot speed')]:
            sim.mode=mode
            before=len(plan.prompts)
            previous=list(m.history)
            seen=g.exchange(question)
            assert len(seen)==1 and seen[0][0]=='E1' and 'fresh' in seen[0][1].lower()
            assert len(plan.prompts)==before and m.history==previous
            stats['denied_unavailable']+=1
        sim.mode='normal'
        seen=g.exchange('what do you see?')
        assert seen[0][0]=='P1' and seen[-1][0]=='R1'
        assert 'Qwen read HOLD' in seen[-1][1] and 'Rubber duck' in seen[-1][1]
        assert 'what is a queue?' not in plan.prompts[-1][1]
        seen=g.exchange('camera','unsafe')
        assert seen[-1][0]=='R1' and 'Camera limit: HOLD' in seen[-1][1]
        assert 'Qwen did not confirm' in seen[-1][1] and 'OPEN' not in seen[-1][1]
        assert sim.lamps[-1]==4
        mark('stale images denied and conflicting advice withheld')
        for kind,mode in [('wrong','normal'),('normal','expired')]:
            previous=list(m.history)
            sim.mode=mode
            seen=g.exchange('robot speed',kind)
            assert seen[-1][0]=='E1' and 'Qwen confirmed' not in seen[-1][1]
            assert m.history==previous and not m.child
        sim.mode='normal'
        seen=g.exchange('which way is the robot moving?')
        assert seen[-1][0]=='R1' and 'left at 24 mm/s' in seen[-1][1] and 'Qwen confirmed' in seen[-1][1]
        assert len(m._facts)==1 and set(m.jobs)=={'boot'}
        mark('direction mismatch, expiry and fresh recovery')
        seen=g.exchange('robot status and what is a cache?')
        assert seen[-1][0]=='R1' and ' Answer: A private stable reply arrived successfully.' in seen[-1][1]
        assert m.history[-1]==('what is a cache?','A private stable reply arrived successfully.')
        assert len(plan.prompts)>=2 and {c for c,_ in plan.prompts[-2:]}=={0,1}
        assert not any('what is a cache?' in s for c,s in plan.prompts[-2:] if c)
        assert not m.jobs
        mark('independent chat and sensor prompts')
        g.send(b'\x18')
        g.sync()
        assert not m.history and not m._facts and not m.child and not m.jobs
        old=len(plan.prompts)
        seen=g.exchange('open a new conversation',reset=True)
        assert len(m.history)==1 and len(plan.prompts)==old+1 and 'what is a cache?' not in plan.prompts[-1][1]
        assert 'Sensor tick' not in plan.prompts[-1][1]
        m.since=time.monotonic()-m.idle_seconds-1
        g.seq+=1
        g.send(chat.frame('T1',g.seq,'localtime'))
        kind,clock=g.receive()
        g.sync()
        assert kind=='R1' and len(clock)==14 and 0<=int(clock)<86_400_000_000_000 and not m.child
        assert len(m.history)==1
        g.ordinary('did the model restart?')
        assert 'open a new conversation' in plan.prompts[-1][1]
        mark('fresh panel reset, idle retirement and restart')
        calls=sim.calls
        before=len(plan.prompts)
        for n in range(64):
            q='question %02d about cache memory'%n
            g.ordinary(q)
            assert len(m.history)<=3 and 0<len(link.events)<=48
        assert sim.calls==calls and len(plan.prompts)==before+64
        assert len(link.events)==48 and len(link.barriers)==4
        assert all(set(v)=={'kind','delivered'} for v in link.events)
        assert all('private stable' not in str(ev) for ev in link.events)
        assert not m.prefill and not m.ends and not link.orphan_controls and link.error is None
        assert not link.eye.check().st_size%8 and (priv/'vision.bin').read_bytes()==camera()
        stats['consecutive_final_turns']=64
        stats['sim_status_only']=len(sim.lamps)
        mark('bounded interactive history and metadata')
    assert all(ep.closed and ep.proc.poll() is not None for ep in plan.endpoints)
    assert not link.thread.is_alive()
    assert not any(t.name.startswith(('aios-','local-model-')) for t in threading.enumerate())
    assert not m.history and not m.jobs and m.child is None and not m._facts
    stats['ended_doubles']=len(plan.endpoints)
    mark('no surviving transfer or bridge threads')

if __name__=='__main__':
    assert __debug__ and len(sys.argv)==2 and Path(sys.argv[1]).parent==here
    protocol()
    exercise()
    out=dict(passed=passed,counts=stats,model='scripted endpoint only',guest=False,
        hardware=False,code={k:v for k,v in pins.items() if k in ('records/vision_reply.py','records/eye.py')})
    print('cases',len(passed),'counts',dict(stats),flush=True)
    with Path(sys.argv[1]).open('x') as f:
        json.dump(out,f,indent=2,sort_keys=True)
        f.write('\n')
        f.flush();os.fsync(f.fileno())
