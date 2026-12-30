"""Hosted lab peer. Only receive two quantized positions over stdin."""
import contextlib
import os
from pathlib import Path
import re
import select
import signal
import subprocess as sp
import sys
import time

import runner as core


def prepare(work,run,bind,verify):
    out=work/'output'
    exe=out/'pair-peer'
    source=work/'revision-f/source'
    digest=core.sha(source/'user/m2_llm_worker/src/main.rs')
    assert digest=='ea5061249c699533babb748b0507e3e472d1d1a6af0b988a20cc56e99440e4b7'
    cfg=['rustc','--edition=2021','-O','-C','overflow-checks=on']
    steps=[
        ('pair-read',[sys.executable,'-I','-B','disk.py',digest],'selected_disk.rs'),
        ('pair-gguf',cfg+['--crate-name','aios_gguf','--crate-type','rlib',
                       str(source/'sdk/m2_gguf/src/lib.rs'),'-o',str(out/'libpair_gguf.rlib')],'output/libpair_gguf.rlib'),
        ('pair-bus',cfg+['--crate-name','aios_bus','--crate-type','rlib',
                       str(source/'sdk/bus/src/lib.rs'),'-o',str(out/'libpair_bus.rlib')],'output/libpair_bus.rlib'),
        ('pair-worker',cfg+['-Dwarnings','attention.rs','--extern','aios_gguf='+str(out/'libpair_gguf.rlib'),
                           '--extern','aios_bus='+str(out/'libpair_bus.rlib'),'-o',str(exe)],'output/pair-peer'),
    ]
    files={}
    def same():
        for p,(key,h,mode) in files.items():assert key==core.ident(p,mode) and h==core.sha(p)
    for stage,cmd,dest in steps:
        p=work/dest
        assert not os.path.lexists(p)
        bind(work);verify();same()
        core.census(stage,run,3072)
        sp.run(cmd,check=True,cwd=work,timeout=75)
        mode=0o700 if p==exe else 0o600
        files[p]=(core.ident(p,mode),core.sha(p),mode)
        same();verify();bind(work)
    core.census('pair-verify',run,3072)
    result=sp.run([str(exe),'verify'],capture_output=True,check=True,cwd=work,timeout=45)
    assert result.stdout.strip()==b'ATTENTION pairs=3721 correct=[1830, 61, 1830] missed_without_values=990 numeric_recovered=531'
    assert not result.stderr
    print(result.stdout.decode().strip(),'worker',core.sha(exe),flush=True)
    same();verify();bind(work)
    return exe,same


def usable(issued, packed_age, now):
    return (0 < issued <= now and 0 <= packed_age <= 40_000_000 and
            now-issued+packed_age < 120_000_000)


def freshness_controls():
    assert usable(1, 0, 1) and usable(1, 40_000_000, 80_000_000)
    assert not usable(1, 40_000_000, 80_000_001)
    assert not usable(1, 0, 120_000_001)
    assert not usable(0, 0, 0) and not usable(2, 0, 1)
    assert not usable(1, -1, 1) and not usable(1, 40_000_001, 1)
    print("LIVE_FRESHNESS valid=2 refusals=6", flush=True)


class Reader:
    def __init__(self,proc):
        self.proc=proc
        self.latest=0
        self.samples=[]
        self.pending=b''
        self.positions=None
        self.ahead = []
        self.live_answers = {}
        self.suspended = None
        self.resumed = []
        self.suppressed = 0

    def line(self,budget):
        deadline=time.monotonic()+budget
        while b'\n' not in self.pending:
            left=deadline-time.monotonic()
            assert left>0 and select.select([self.proc.stdout],[],[],left)[0], 'worker deadline'
            part=os.read(self.proc.stdout.fileno(),128)
            assert part and len(self.pending)+len(part)<=128
            self.pending+=part
        s,self.pending=self.pending.split(b'\n',1)
        assert not self.pending
        return s.decode('ascii')

    def sample(self,tick,position,old,source,turn=0):
        # Store historical positions in the audit only. No command, speed,
        # target or camera class is passed to the model.
        assert source<tick and tick-source==160
        a,b=old//8000,position//8000
        assert 0<=a<=60 and 0<=b<=60 and self.proc.poll() is None
        ident=len(self.samples)+1
        bad=turn==5
        raw=('%d %d %d %s\n'%(ident,a,b,'bad' if bad else 'ok')).encode('ascii')
        start=time.monotonic_ns()
        assert os.write(self.proc.stdin.fileno(),raw)==len(raw)
        line=self.line(.75)
        elapsed=time.monotonic_ns()-start
        assert re.fullmatch(str(ident)+r' (left|right|same|invalid)',line)
        word=line.split()[1]
        expected='invalid' if bad else 'left' if a>b else 'same' if a==b else 'right'
        assert word==expected
        self.samples.append((turn,tick,source,a,b,word,elapsed))
        if turn:
            print('MODEL answer turn',turn,'samples',source,tick,'bins',a,b,'token',word,'wall_ns',elapsed,flush=True)
        return a,b,word

    def update(self, joints, snapshot):
        (tick, _, position, _), issued, packed_age = snapshot
        if tick <= 160:
            return
        # A24 retains 144 slots. Even with a delayed archive, this older
        # endpoint already exists and never has to be approximated.
        through = len(joints)
        now = time.monotonic_ns()
        if not usable(issued, packed_age, now):
            self.positions = None
            if self.suspended is None:
                self.suspended = (tick, now, len(self.samples))
            self.suppressed += 1
            return
        if self.suspended is not None:
            prior, since, count = self.suspended
            assert tick > prior and len(self.samples) == count
            self.resumed.append((prior, tick, now-since, tick-through))
            self.suspended = None
        assert tick - 160 <= through
        old = joints[tick - 160][1]
        gap = max(0, tick - through)
        if tick >= self.latest + 8:
            self.latest = tick
            self.sample(tick, position, old, tick - 160)
            if gap:
                self.ahead.append((tick, gap))
        self.positions = (tick, old, position, gap, issued, packed_age)

    def ask(self, tick, u, turn):
        assert self.positions is not None, "model input unavailable"
        live, old, position, gap, issued, packed_age = self.positions
        assert (tick, u) == (live, position)
        now = time.monotonic_ns()
        assert usable(issued, packed_age, now)
        age = now - issued + packed_age
        assert 0 <= age < 120_000_000, ("old answer input", turn, tick, age)
        if turn != 5:
            self.live_answers[turn] = (tick, gap, age)
            print("LIVE_ANSWER turn", turn, "tick", tick, "ahead", gap,
                  "age_upper_ns", age, flush=True)
        return self.sample(tick, u, old, tick - 160, turn)

    def audit(self,joints,start,stop):
        answers=[]
        counts=dict.fromkeys(('left','right','same','invalid'),0)
        during=0
        for turn,tick,source,a,b,word,ns in self.samples:
            assert (a,b)==(joints[source][1]//8000,joints[tick][1]//8000)
            assert tick-source==160 and ns>=0
            assert word==('invalid' if turn==5 else 'left' if b<a else 'right' if b>a else 'same')
            counts[word]+=1
            if turn:answers.append(turn)
            if start<tick<stop:during+=1
        assert answers==[2,4,5,6] and counts['invalid']==1
        gaps = [r for r in self.resumed if 6600 <= r[0] < 6900]
        assert len(gaps) == 1 and self.suppressed > 0 and self.suspended is None
        prior, tick, duration, ahead = gaps[0]
        assert start < prior < tick < stop and duration >= 120_000_000 and ahead > 0
        assert any(t > prior and t <= tick and gap > 0 for t,gap in self.ahead)
        assert any(joints[i][2] for i in range(prior+1,tick+1))
        print("LIVE_SILENCE prior",prior,"fresh",tick,"ahead",ahead,
              "suppressed",self.suppressed,"stale_ns",duration,"stale_predictions=0",flush=True)
        assert len(self.ahead) >= 8 and max(gap for _,gap in self.ahead) >= 48
        assert sorted(self.live_answers) == [2,4,6]
        assert all(gap >= 1 for _, gap, _ in self.live_answers.values()), self.live_answers
        print("LIVE_MODEL predictions_ahead", len(self.ahead),
              "max_ticks", max(gap for _,gap in self.ahead),
              "fresh_chat", len(self.live_answers), flush=True)
        assert min(counts[k] for k in ('left','right','same'))>=50
        assert len(self.samples)>=800 and during>=45
        times=sorted(r[-1] for r in self.samples)
        print('MODEL checked',len(times),'outputs',counts,'during_chat_stall',during,
              'wall_us_p50_p95_max',[round(times[k]/1000,1) for k in (len(times)//2,len(times)*95//100,-1)],
              'mismatches=0',flush=True)


@contextlib.contextmanager
def start(run,env,built):
    freshness_controls()
    exe,same=built
    same()
    core.census('pair-launch',run,3072)
    child=sp.Popen([str(exe),'sample'],stdin=sp.PIPE,stdout=sp.PIPE,stderr=sp.PIPE,bufsize=0,
                   cwd=run,env=env,close_fds=True,start_new_session=True)
    handle=None
    try:
        handle=os.pidfd_open(child.pid)
        assert os.path.samefile('/proc/%d/exe'%child.pid,exe)
        reader=Reader(child)
        assert reader.line(3)=='ATTENTION_READY'
        yield reader
    finally:
        child.stdin.close()
        try:exit_code=child.wait(timeout=4)
        except sp.TimeoutExpired:
            assert handle is not None
            signal.pidfd_send_signal(handle,signal.SIGKILL)
            exit_code=child.wait(timeout=3)
        out=child.stdout.read(200);err=child.stderr.read(500)
        child.stdout.close();child.stderr.close()
        if handle is not None:os.close(handle)
        print('MODEL close exit',exit_code,'extra_bytes',len(out),'stderr_bytes',len(err),flush=True)
        assert not Path('/proc',str(child.pid)).exists()
        same()
        assert exit_code==0 and not out and not err
