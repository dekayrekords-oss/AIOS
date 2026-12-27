"""Test-only chat peer with a GGUF direction probe. No motor port."""
import json
import os
import re
import stat
import time
import zlib

HELLO=b'\n\x02AIOS.LocalChat/2\x03\n'
MAX_REQUEST=192
MAX_REPLY=768

# Identical frame/parse/token implementation to records/vision_reply.py.
def frame(kind, seq, text):
    if kind not in ('N1','Q1','T1','R1','E1','P1','B1') or not 0 < seq < 2**64:raise ValueError("frame identity")
    payload = text.encode('ascii')
    if kind=='T1' and text!='localtime':raise ValueError("time request")
    if kind=='B1' and text!='ready':raise ValueError("readiness request")
    limit = MAX_REQUEST if kind in ('N1','Q1','T1','B1') else MAX_REPLY
    if not (0 < len(payload) <= limit and payload.strip() and all(32<=n<127 for n in payload)):
        raise ValueError("frame text")
    body = ("%s %016x " % (kind,seq)).encode('ascii') + payload
    return body + (" %08x\n" % zlib.crc32(body)).encode('ascii')

def parse(line):
    if len(line)>MAX_REQUEST+29:return None
    m=re.fullmatch(rb'(N1|Q1|T1|B1) ([a-f0-9]{16}) ([ -~]{1,192}) ([a-f0-9]{8})',line)
    if not m:return None
    kind,ident,body,crc=m.groups()
    if zlib.crc32(line[:-9])!=int(crc,16) or not body.strip() or not int(ident,16):return None
    if kind==b'B1':
        return ('barrier',int(ident,16),'ready') if body==b'ready' else None
    if kind==b'T1':
        return (None,int(ident,16),'localtime') if body==b'localtime' else None
    return kind==b'N1',int(ident,16),body.decode('ascii')

def token(seq):
    # At most one receive block. Check the exact 64-bit request sequence
    # and the low 16 bits of its checksum, framed by two control bytes.
    request=frame('B1',seq,'ready')
    crc=int(request[-9:-1],16)
    return b'\x1c'+seq.to_bytes(8,'big')+(crc&65535).to_bytes(2,'big')+b'\x1d'

CHECK='  Checking the local chat connection...'
DOWN='  No local reply. Check the chat service.'
UP='  Local service replied. Ask to test the model.'
IDLE='  Enter sends   Up recalls   PgUp / PgDn scroll  '
BUSY='  Waiting for reply  Esc stops'
PREVIEW='This test reply will stall.'
ERROR='Local link error. Try again.'
PROMPTS=('status','speed','retry','speed','test','speed')
BAD_MODEL='Invalid model output.'
TITLE='Assistant  /  Local chat'
HELPTEXT='  Ask a question'

class Fixture:
    def __init__(self, tx, rx, run, source):
        self.fds=[(fd,run/name) for fd,name in zip((tx,rx),('chat.in','chat.out'))]
        self.tx=tx; self.rx=rx
        self.last=self.pending_at=self.gate_at=self.number=self.finished=0
        self.escape=self.rejected=self.hello=False
        self.clocks=self.count=self.pre=self.attempt=self.controls=0
        self.waiting=None
        self.ready=False
        self.keys=[]
        self.sent=0
        self.reader=b''
        self.answers={}
        self.transfers=[]
        self.confirmed_key_at=0
        self.old=None
        self.cancel_at=None
        self.waited=None
        self.title=False
        self.records=[]
        art=(source/'desktop/text/src/font.rs').read_text()
        self.font={chr(32+i):''.join(json.loads(row)) for i,row in enumerate(
            re.findall(r'^    (\["[.#]{5}".*?\]),',art,re.M))}
        assert len(self.font)==95 and len(set(self.font.values()))==95
        self.check()

    def check(self):
        for fd,path in self.fds:
            st=os.fstat(fd)
            assert stat.S_ISFIFO(st.st_mode) and st.st_uid==os.getuid() and st.st_nlink==1
            assert stat.S_IMODE(st.st_mode)==0o600 and os.path.samestat(st,path.lstat())

    def write(self,b):
        assert 0<len(b)<=13 and os.write(self.tx,b)==len(b)

    def block(self):
        msg=self.encoded[:12]
        self.encoded=self.encoded[len(msg):]
        self.write((b'' if self.started else b'\n')+msg)
        self.started=True

    def send(self,kind,num,text,role):
        assert self.waiting is None and role in ('sync','stall','fresh','broken','invalid')
        self.waiting=role
        self.pending_at=time.monotonic()
        self.encoded=frame(kind,num,text)
        if role=='broken':
            # Only the checksum changes. The sender must observe REJECT.
            last=b'1' if self.encoded[-2:-1]==b'0' else b'0'
            self.encoded=self.encoded[:-2]+last+b'\n'
        self.started=False
        self.block()

    def control(self,b,seq,tick):
        if b==26:
            assert self.waiting is None and self.finished==1 and self.escape and not self.cancel_at
            self.cancel_at=(seq,tick)
            self.ready=False
            print('CHAT stopped',seq,tick,flush=True)
            return
        assert self.waiting is not None, ('unexpected control',b,seq)
        self.controls+=1
        if self.encoded:
            assert b==6, ('missing credit',b,seq)
            self.block()
            return
        role=self.waiting
        assert b==(21 if role in ('broken','invalid') else 4),('finish status',role,b,seq)
        self.waiting=None
        if role=='sync':
            self.clocks+=1
        else:
            self.finished+=1
            assert self.number==self.finished
            if role=='stall':self.waited=(seq,tick)
            if role=='broken':self.rejected=True
            print('CHAT completed',self.finished,role,seq,tick,'control',b,flush=True)
        self.transfers.append((role,seq,tick))

    def request(self,line,seq,sample):
        req=parse(line)
        assert req and self.waiting is None, ('bad request',len(line),seq)
        reset,num,text=req
        assert num>self.last
        self.last=num
        if reset=='barrier':
            self.attempt+=1
            assert not self.ready and self.attempt<=4
            self.gate_at=seq
            if self.attempt==4:
                assert self.cancel_at and self.old
                self.write(token(self.old))
                print('CHAT stale handshake delivered',seq,flush=True)
            return
        assert self.ready, ('crossed barrier without matching reply',seq)
        if reset is None:
            day=time.time_ns()%(86400*10**9)
            self.send('R1',num,f'{day:014d}','sync')
            return
        assert self.number==self.finished and self.number<6
        assert text==PROMPTS[self.number] and reset==(self.number<2),('question',self.number,num,reset,len(text))
        self.number+=1
        print('CHAT received',self.number,num,seq,'first',reset,flush=True)
        if self.number==1:
            self.send('P1',num,PREVIEW,'stall')
        elif self.number==3:
            self.send('R1',num,'This damaged reply must never display.','broken')
        else:
            tick,at,u,v=sample
            assert tick>0 and 20000<=u<=480000 and abs(v)<=160
            a,b,word=self.probe.ask(tick,u,self.number)
            if self.number==5:
                assert word=='invalid'
                self.send('E1',num,BAD_MODEL,'invalid')
                return
            answer=f'Tick {tick}: {v} mm/s. Bins {a} to {b}: {word}.'
            assert len(answer)<=49
            self.answers[self.number]=answer
            self.records.append((self.number,tick,at,u,v))
            self.send('R1',num,answer,'fresh')

    def poll(self,seq,sample):
        self.check()
        assert not self.waiting or time.monotonic()-self.pending_at<3, ('peer timeout',self.waiting,seq)
        try:data=os.read(self.rx,4096)
        except BlockingIOError:data=b''
        self.count+=len(data)
        assert self.count<100000
        for b in data:
            if not self.hello:
                self.pre+=1
                assert self.pre<=65536
                self.reader=(self.reader+bytes([b]))[-len(HELLO):]
                if self.reader==HELLO:
                    self.hello=True;self.reader=b''
                continue
            if b in (4,6,21,24,26):
                assert not self.reader
                self.control(b,seq,sample[0])
            elif b==10:
                if self.reader:self.request(self.reader,seq,sample)
                self.reader=b''
            else:
                assert 32<=b<127 and len(self.reader)<224
                self.reader+=bytes([b])
        if not self.ready and ((self.attempt==3 and not self.cancel_at and seq>=650) or
                              (self.attempt==4 and seq>=self.gate_at+20)):
            self.write(token(self.last))
            self.old=self.last
            self.title=False
            self.ready=True
            print('CHAT matched handshake',self.attempt,seq,flush=True)

    def picture(self,buf,seq):
        assert len(buf)==3072016 and buf[:16]==b'P6\n1280 800\n255\n'
        # Positive proof of the active title and its background before any keys.
        for i,ch in enumerate(TITLE):
            mask=self.font[ch]
            for y in range(8):
                p=16+3*(1280*(43+y*2)+519+i*16)
                for x in range(5):
                    color=(244,246,250) if mask[y*5+x]=='#' else (38,108,196)
                    assert tuple(buf[p+6*x:p+6*x+3])==color, ('focus',seq,i,y,x)
        self.title=True

    def drive(self,vm,seq):
        if not self.title or self.waiting or not self.ready or not self.clocks:return
        now=time.monotonic()
        if self.finished==1 and not self.escape:
            if seq>=895 and seq>=self.waited[0]+100:
                self.escape=True
                self.keys=['esc']
            else:return
        if not self.keys and self.number==self.finished and self.number<6:
            if self.number==1 and (not self.cancel_at or self.clocks<2):return
            if seq >= (716,1020,1300,1520,1700,1870)[self.number] and self.sent==self.number:
                self.keys=list(PROMPTS[self.number])+['ret']
                self.sent+=1
        if self.keys and now>=self.confirmed_key_at:
            key=self.keys.pop(0)
            assert key in ('esc','ret') or (key.isascii() and key.islower() and len(key)==1)
            vm.command("send-key",keys=[{"type":"qcode","data":key}],**{"hold-time":35})
            self.confirmed_key_at=now+.125
            if key in ('ret','esc'):
                print('CHAT key',key,'turn',self.sent,'frame',seq,flush=True)

    def verify(self,joints):
        self.check()
        print("CHAT totals",self.attempt,self.clocks,self.finished,self.rejected,self.controls,flush=True)
        assert self.hello and self.ready and self.attempt==4 and self.clocks>=3
        assert self.sent==self.finished==self.number==6 and self.rejected
        assert not self.keys and not self.reader and self.waiting is None
        assert [t[0] for t in self.transfers if t[0]!='sync']==['stall','fresh','broken','fresh','invalid','fresh']
        assert [r[0] for r in self.records]==[2,4,6]
        for num,tick,at,u,v in self.records:
            assert joints[tick]==(at,u,v)
            print("CHAT sample",num,tick,"at",at,"position_um",u,"mm_s",v)
        start,a=self.waited
        end,b=self.cancel_at
        nmove=sum(1 for i in range(a+1,b+1) if joints[i][2])
        self.probe.audit(joints,a,b)
        assert end-start>=100 and b-a>=720 and nmove>=100 and joints[b][0]-joints[a][0]>=3_000_000_000
        print("CHAT_STALL camera_span",end-start,"releases",b-a,"moving",nmove,
              "elapsed_ns",joints[b][0]-joints[a][0],"stale_gate=held rejected_crc=1 recovered=1",flush=True)
