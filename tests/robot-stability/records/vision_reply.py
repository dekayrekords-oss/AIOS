"""AIOS host companion. One local CPU model, two independent prompt slots.

No network, hardware, tools, persistent transcripts or robot command route.
The virtual COM2 worker owns all responses and acknowledged chat history.
"""
import hashlib, datetime, os, time, threading, subprocess as sp, tempfile, select, re, zlib, stat, unicodedata
from pathlib import Path

HELLO = b'\x02AIOS.LocalChat/2\x03'
WIDTH = 12
MAX_REPLY = 768
MAX_REQUEST = 192
SYSTEM = ("You are the helpful offline AIOS desktop assistant, using a local Qwen3.5 4B model. "
          "Answer only what was asked in one or two short sentences, at most 45 words. "
          "Leave out tangents. Say when unsure. Use plain English, ASCII, no markup. "
          "You have no access to the internet, files or controls. Never claim to perform actions.")
class Cancelled(Exception):
    pass
class Failed(Exception):
    pass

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

def escape(text):
    return text.replace('<|','< |').replace('|>','| >').replace('<think>', '< think >').replace('</think>','< /think >')

def template(context, question):
    # Upper bound before tokenization, including adversarial punctuation.
    tail = ''
    for q,a in reversed(context[-3:]):
        pair = '<|im_start|>user\n'+escape(q)+'<|im_end|>\n<|im_start|>assistant\n'+escape(a)+'<|im_end|>\n'
        if len(pair)+len(tail)>1024:break
        tail=pair+tail
    s = ('<|im_start|>system\n'+SYSTEM+'<|im_end|>\n'+tail+
         '<|im_start|>user\n'+escape(question)+'<|im_end|>\n<|im_start|>assistant\n<think>\n\n</think>\n\n')
    if len(s)>1850:raise Failed("Question too long. Try a shorter question.")
    return s.encode('ascii')

def clean(raw):
    s=raw.decode('utf-8','replace').strip()
    # Only the final answer is displayable. Never forward model control tokens.
    if '</think>' in s:s=s.rsplit('</think>',1)[-1]
    if '<think' in s or '<|im_start|>' in s:raise Failed("Model did not finish. Please rephrase.")
    s=s.split('<|im_end|>',1)[0].split('<|endoftext|>',1)[0].split('[end of text]',1)[0]
    s=s.translate(str.maketrans({'’':"'",'‘':"'",'”':'"','“':'"','–':'-','—':' - ','°':' degrees ',
                                '×':' x ','÷':' / ','²':'^2','−':'-','…':'...','→':' -> ','≤':'<=','≥':'>='}))
    s=unicodedata.normalize('NFKD',s)
    s=''.join(c for c in s if not unicodedata.combining(c))
    s=' '.join(s.split())
    s=''.join(c if 32<=ord(c)<127 else '?' for c in s).strip()
    if not s or not s.strip('? '):raise Failed("Model returned no readable text. Please rephrase.")
    if len(s)>MAX_REPLY:s=s[:MAX_REPLY-3].rsplit(' ',1)[0]+'...'
    return s

def preview(raw):
    # Restrict the live part to complete words in a plain answer. Withhold
    # model tag fragments, all text inside reasoning markers and final sentinels.
    if b'</think>' in raw:raw=raw.rsplit(b'</think>',1)[1]
    tail=raw.lstrip()
    if b'<' in tail or b'>' in tail or b'[' in tail or b']' in tail:return ''
    chunk=re.split(rb'\s+\S*$',tail,maxsplit=1)
    if len(chunk)<2:return ''
    try:
        chunk[0].decode('utf-8','strict')
        text=clean(chunk[0])
    except (UnicodeError, Failed):return ''
    return text if len(text)<=MAX_REPLY-16 else ''

USER=b'<|im_start|>user\n'
SUFFIX=b'<|im_end|>\n<|im_start|>assistant\n<think>\n\n</think>\n\n'
BOUNDARY=b'<|im_end|>\n'+USER
MAX_AGE=120.0
# Public conversation history and the transient sensor prompts have
# different contents. Never let a chat turn inherit the latter.
# Classifiers start with exactly one fixed role. No previous chat messages
# or velocities can influence a later reading. Every request resubmits the complete seed.
SENSOR_ROLE="Classify a simulated slide's exact integer velocity in mm/s. For negative values answer Left. For positive values answer Right. For zero answer Stopped. Never round. Output only one word."
SENSOR_SEED=('<|im_start|>system\n'+SENSOR_ROLE+'<|im_end|>\n').encode('ascii')
# Slot one precomputes only fixed instructions. The suffix after the
# assistant boundary is the signed observation, never a direction label,
# conversation text, an earlier completion or data from the user.
SENSOR_PREFIX=(SENSOR_SEED+USER+
    b'Write the exact velocity followed by a colon and its one-word direction. Example format: +4: Right'+SUFFIX)
def sensor_seed():
    return SENSOR_PREFIX,0

def sensor_payload(observation):
    insist(type(observation) is tuple and len(observation)==4)
    sensor_line(observation)
    speed=observation[3]
    signed=(f'{speed:+d}' if speed else '0').encode('ascii')
    return SENSOR_PREFIX+signed+b':'

CONTEXT_LIMIT=3072
def space_for(question_bytes):
    # ASCII seed and inputs are budgeted pessimistically at one token per
    # byte plus prompt boundaries, the 144-token output cap and margin.
    return len(USER)+len(question_bytes)+len(SUFFIX)+len(BOUNDARY)+192
# Printable text is framed identically to the offline CLI predecessor.

def user_line(question):
    if type(question)!=str or not 0<len(question)<=MAX_REQUEST or not question.strip() or not question.isascii() or not question.isprintable():
        raise Failed('Only printable single-line questions are supported.')
    q=escape(question)
    # Preserve exact printable questions used by the CLI baseline.
    if q.lstrip().startswith(('/', '\\')): q=' '+q
    if q.rstrip().endswith(('/', '\\')): q+=' .'
    return q.encode('ascii')+b'\n'

def context(history):
    tail=b'';count=0
    for q,a in reversed(history[-3:]):
        pair=USER+user_line(q)+SUFFIX+escape(a).encode('ascii')+b'<|im_end|>\n'
        if len(pair)+len(tail)>1024:break
        tail=pair+tail;count+=1
    return ('<|im_start|>system\n'+SYSTEM+'<|im_end|>\n').encode('ascii')+tail,count

def checked_preview(verify,emit,ledger=None):
    """Overlap a read-only model check with sending one verified ROS snapshot.
    The bridge stays the only COM2 writer. No inference until both finish.
    """
    outcome=[]
    def task():
        before=time.monotonic_ns()
        try:
            verify()
            exc=None
        except BaseException as e:
            exc=e
        outcome.append((before,time.monotonic_ns(),exc))
    worker=threading.Thread(target=task,name='local-model-integrity',daemon=False)
    worker.start()
    try:
        sent=time.monotonic_ns()
        emit()
        received=time.monotonic_ns()
    finally:
        worker.join()
    if not outcome:raise Failed('Local model verification interrupted.')
    start,finish,problem=outcome[0]
    if ledger is not None:
        ledger['verify_ns']=finish-start
        ledger['sensor_and_verify_ns']=max(0,min(received,finish)-max(sent,start))
        ledger['joint_ready_ns']=max(received,finish)-min(start,sent)
    if problem is not None:raise problem

import json, socket, http.client, queue

# This pinned macOS build uses one pathname bound by the worker. Restrict the
# process environment, the IPC directory and every connection independently.
# No HTTP client URL, resolver, proxy, fallback port, route or request header
# comes from the guest. No service may be reused across conversations.
def insist(ok):
    if not ok:raise Failed('Local assistant returned an invalid response. Please retry.')

def checked_dir(path):
    st=path.lstat()
    insist(path.resolve()==path and stat.S_ISDIR(st.st_mode)
           and stat.S_IMODE(st.st_mode)==0o700 and st.st_uid==os.getuid())
    return st.st_dev,st.st_ino

def server_args(root,program,weights,channel=0):
    insist(type(channel) is int and channel in (0,1))
    path=root/'m.sock'
    insist(root==root.resolve() and path.is_absolute() and str(path).isascii()
           and len(os.fsencode(path))<=103 and ',' not in str(path) and not os.path.lexists(path))
    flags=['--offline','--host',str(path),'--no-webui','--no-agent','--no-ui-mcp-proxy',
           '--no-models-autoload','--no-slots','--no-mmproj','--no-jinja','--log-disable',
           '--device','none','-ngl','0','--no-op-offload','--no-kv-offload','--no-warmup','--no-repack',
           '--no-context-shift','--threads-http','2','-t','2','-tb','2','--poll','0','--poll-batch','0','-b','256','-ub','128',
           '-c',str(1024 if channel else CONTEXT_LIMIT),'--parallel',str(2 if channel else 1),'--no-kv-unified','--cache-ram','0',
           '--no-cache-idle-slots','--ctx-checkpoints','4','--cache-prompt',
           '-n','144','--temp','0','--seed','1234']
    return path,[str(program),'-m',weights,*flags]

def close_ipc(root,identity,socket_id):
    """After reaping, clean up only this worker's attested IPC objects."""
    insist(root.parent==Path(__file__).parent and re.fullmatch(r'w-[a-z0-9_]{8}',root.name))
    insist(checked_dir(root)==identity)
    fd=os.open(root,os.O_RDONLY|os.O_NOFOLLOW|os.O_DIRECTORY)
    try:
        st=os.fstat(fd)
        insist((st.st_dev,st.st_ino)==identity)
        names=os.listdir(fd)
        if names:
            insist(names==['m.sock'] and socket_id is not None)
            current=os.stat('m.sock',dir_fd=fd,follow_symlinks=False)
            insist(stat.S_ISSOCK(current.st_mode) and current.st_nlink==1
                 and current.st_uid==os.getuid() and not current.st_mode&0o077
                 and (current.st_dev,current.st_ino)==socket_id)
            os.unlink('m.sock',dir_fd=fd)
        insist(not os.listdir(fd) and checked_dir(root)==identity)
        os.rmdir(root)
    finally:
        os.close(fd)

class Endpoint:
    def __init__(self,root,common,channel):
        self.channel=channel
        self.root=root;self.identity=checked_dir(root)
        self.weights=common['model']['model']
        self.path,cmd=server_args(root,common['SERVER31'],self.weights,channel)
        common['server31']()
        self.stop=threading.Event()
        self.socket_id=None;self.peer_id=None
        self.proc=sp.Popen(cmd,cwd=root,env=common['model_env'](root),
                           stdin=sp.DEVNULL,stdout=sp.DEVNULL,stderr=sp.DEVNULL,
                           start_new_session=True,close_fds=True)

    def check(self):
        insist(not self.stop.is_set() and self.proc.poll() is None and checked_dir(self.root)==self.identity)
        st=self.path.lstat()
        insist(stat.S_ISSOCK(st.st_mode) and st.st_uid==os.getuid() and st.st_nlink==1
               and not st.st_mode&0o077 and self.path==self.path.resolve())
        ident=st.st_dev,st.st_ino
        if self.socket_id is None:self.socket_id=ident
        insist(self.socket_id==ident)

    def open(self):
        self.check()
        s=socket.socket(socket.AF_UNIX,socket.SOCK_STREAM)
        try:
            s.settimeout(.75)
            s.connect(os.fspath(self.path))
            # macOS <sys/un.h> SOL_LOCAL / LOCAL_PEERPID.
            insist(s.getsockopt(0,2)==self.proc.pid)
            self.check()
            self.peer_id=self.socket_id
            return s
        except BaseException:
            s.close()
            raise

def decode_json(wire):
    def pairs(items):
        out={}
        for k,v in items:
            insist(k not in out);out[k]=v
        return out
    def fail(_):
        raise Failed('Unreadable local response.')
    x=json.loads(wire.decode('utf-8','strict'),object_pairs_hook=pairs,parse_constant=fail)
    insist(type(x) is dict)
    return x

def contract(o,slot,prompt,weights,priming,partial=False):
    discarded=False
    fixed_sensor=(priming and not partial and slot==1 and
                  prompt==SENSOR_PREFIX.decode('ascii'))
    if partial or fixed_sensor:
        # This build samples once even on zero-predict prefill. Only
        # work counters leave this function. Ignore the transient
        # sample without changing the supplied prefix.
        insist(priming and (slot==0 or fixed_sensor) and type(o.get('content')) is str)
        if o['content']:
            insist(o.get('stop_type')=='limit' and len(o['content'].encode('utf-8'))<=(1 if fixed_sensor else 128))
            discarded=True
            o=dict(o,content='')
    insist(o.get('stop') is True and o.get('truncated') is False
           and type(o.get('id_slot')) is int and o['id_slot']==slot
           and type(o.get('index')) is int and o['index']==0
           and o.get('model')==weights and o.get('prompt')==prompt
           and o.get('content')=='' and o.get('stop_type') in (('limit','eos') if priming else ('eos',)))
    stats=o['timings'];cfg=o['generation_settings']
    insist(cfg['temperature']==0 and type(cfg.get('n_predict')) is int
           and cfg['n_predict']==(0 if priming else 144))
    if priming:insist(o.get('tokens')==[] and o.get('tokens_predicted')==1)
    vals=[stats['cache_n'],stats['prompt_n'],stats['predicted_n'],
          o['tokens_predicted'],o['tokens_evaluated'],o['tokens_cached']]
    insist(all(type(v) is int and 0<=v<=CONTEXT_LIMIT for v in vals))
    cache,read,tokens,predicted,total,stored=vals
    insist(0<tokens==predicted<=144 and cache+read==total and read>0 and total<=len(prompt)+16)
    insist(stored==total+predicted-1)
    return dict(cached=cache,read=read,generated=predicted,evaluated=total,slot=slot,discarded=discarded)

def stream_frames(response,slot,prompt,weights,emit):
    # The streaming API marks partial slot IDs -1. There is one private
    # connection per request. The final envelope must bind the exact slot,
    # prompt, model, timing counts, stop cause and transcript length.
    used=0;count=0;total=None;terminal=None;body=bytearray()
    while True:
        line=response.readline(32769)
        if not line:break
        used+=len(line)
        insist(len(line)<=32768 and used<=128*1024 and line.endswith(b'\n'))
        if line in (b'\r\n',b'\n'):continue
        insist(line.startswith(b'data: ') and terminal is None)
        item=decode_json(line[6:])
        if item.get('stop') is True:
            terminal=contract(item,slot,prompt,weights,False)
            insist(count==terminal['generated'] and total==terminal['evaluated'])
            continue
        insist(item.get('stop') is False and type(item.get('id_slot')) is int
               and item['id_slot'] in (-1,slot) and type(item.get('index')) is int and item['index']==0
               and type(item.get('content')) is str)
        n=item['tokens_predicted'];evaluation=item['tokens_evaluated']
        insist(type(n) is int and count<n<=144 and type(evaluation) is int
               and 0<evaluation<=len(prompt)+16 and total in (None,evaluation))
        count=n;total=evaluation
        body.extend(item['content'].encode('utf-8','strict'))
        insist(len(body)<=16384)
        if item['content']:emit(bytes(body))
    insist(terminal is not None and 0<len(body)<=16384)
    return bytes(body),terminal

def history_parts(target,previous):
    """Only split speculative replay text. A question is always submitted whole."""
    base=context([])[0].decode('ascii')
    insist(target.startswith(base) and len(target)<=CONTEXT_LIMIT-192)
    if target==base:return [target]
    # Retain full template tags. Cut before the following word or tag,
    # keeping the old prefix byte-identical on the next request.
    point=len(base)
    if previous:
        for i,(x,y) in enumerate(zip(target,previous)):
            if x!=y:break
            point=max(point,i+1)
    parts=[]
    while point+62<len(target):
        end=point+62
        start=max(point+20,end-26)
        cut=max(target.rfind(symbol,start,end+1) for symbol in (' ','\n','<|im_','<think>','</think>'))
        if cut<=point:cut=end
        # A long unbroken word can be cut anywhere except inside a marker.
        for tag in ('<|im_start|>','<|im_end|>','<think>','</think>'):
            tag_start=target.rfind(tag,max(0,cut-len(tag)+1),cut+len(tag))
            if tag_start<cut<tag_start+len(tag) and tag_start>=0:cut=tag_start
        insist(point<cut<=end)
        parts.append(target[:cut]);point=cut
    parts.append(target)
    return parts

# The COM2 thread owns the process and history. Only a bounded reader can
# block on the model, and cancellation interrupts that reader's own socket.
class Transfer:
    def __init__(self,endpoint,slot=None,prompt=None,prime=False,prior=None):
        self.endpoint=endpoint;self.slot=slot;self.prime=prime
        if slot is None:
            insist(prompt is None and not prime)
        else:
            insist(type(slot) is int and slot in (0,1) and type(prompt) is bytes
                   and 0<len(prompt)<=CONTEXT_LIMIT-192 and prompt.isascii())
            insist(slot==endpoint.channel)
            if slot==1:
                if prime:insist(prompt==SENSOR_PREFIX)
                else:
                    insist(prompt.startswith(SENSOR_PREFIX))
                    suffix=prompt[len(SENSOR_PREFIX):]
                    insist(re.fullmatch(rb'(?:0|[+-][1-9][0-9]{0,2}):',suffix) is not None)
                    insist(-160<=int(suffix[:-1])<=160)
        self.prompt=prompt.decode('ascii') if prompt else None
        self.previous=prior.decode('ascii') if prior else ''
        self.yield_now=threading.Event()
        self.error=None;self.result=None
        self.samples=queue.Queue(maxsize=145)
        self.done=threading.Event()
        self.lock=threading.Lock();self.socket=None
        self.start=time.monotonic()
        self.thread=threading.Thread(target=self._work,daemon=False,name='aios-local-'+str(slot))
        self.thread.start()

    def interrupt(self):
        with self.lock:
            if self.socket:
                try:self.socket.shutdown(socket.SHUT_RDWR)
                except OSError:pass

    def _transaction(self,part=None):
        payload=self.prompt if part is None else part
        end=self.endpoint
        with end.open() as s:
            with self.lock:
                insist(not end.stop.is_set())
                self.socket=s
            try:
                if self.slot is None:
                    raw=b'GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n'
                    s.settimeout(4)
                else:
                    wire=json.dumps(dict(prompt=payload,id_slot=self.slot,stream=not self.prime,
                             temperature=0,seed=1234,n_predict=0 if self.prime else 144,
                             cache_prompt=True),ensure_ascii=True).encode('ascii')
                    raw=(b'POST /completion HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n'
                         b'Connection: close\r\nContent-Length: '+str(len(wire)).encode()+b'\r\n\r\n'+wire)
                    s.settimeout(45)
                s.sendall(raw)
                with http.client.HTTPResponse(s) as r:
                    r.begin()
                    if self.slot is None:
                        if r.status==503:return None
                        insist(r.status==200 and decode_json(r.read(1025))=={'status':'ok'})
                        return True
                    insist(r.status==200)
                    if self.prime:
                        data=r.read(32769);insist(len(data)<=32768)
                        return contract(decode_json(data),self.slot,payload,end.weights,True,payload!=self.prompt)
                    return stream_frames(r,self.slot,self.prompt,end.weights,self.samples.put_nowait)
            finally:
                with self.lock:self.socket=None

    def _prepare(self):
        parts=history_parts(self.prompt,self.previous) if self.slot==0 else [self.prompt]
        proof={};n=read=longest=top=dropped=0
        self.prepared=''
        for part in parts:
            insist(not self.endpoint.stop.is_set())
            # A foreground request gets the next graph after a bounded
            # chunk. Never wait for the entire old conversation to finish.
            if n and self.yield_now.is_set():break
            before=time.monotonic_ns()
            proof=self._transaction(part)
            longest=max(longest,time.monotonic_ns()-before)
            read+=proof['read'];n+=1;top=max(top,proof['read'])
            dropped+=int(proof['discarded'])
            self.prepared=part
        return dict(proof,steps=n,dropped=dropped,total_read=read,peak_read=top,longest_ns=longest,
                    full=self.prepared==self.prompt,planned=len(parts))

    def _work(self):
        try:
            if self.slot is None:
                while time.monotonic()-self.start<40 and not self.endpoint.stop.is_set():
                    insist(self.endpoint.proc.poll() is None)
                    try:
                        if self._transaction():self.result=True;break
                    except (FileNotFoundError,ConnectionRefusedError):pass
                    self.endpoint.stop.wait(.05)
                if not self.result:raise Failed('Local model startup timed out.')
            elif self.prime:
                self.result=self._prepare()
            else:
                self.result=self._transaction()
        except BaseException as e:
            self.error=type(e).__name__
        finally:
            self.finished=time.monotonic()
            self.done.set()

    def take(self,guard):
        while not self.done.wait(.02):guard()
        self.thread.join()
        guard()
        if self.error or self.result is None:raise Failed('Local model stream stopped. Please retry.')
        return self.result

# An explicit joint request has two independently validated inputs.
# No speaker, chat text, completed prediction or future sample can supply
# the current velocity. Only the Bridge owns COM2 and the delivery ACK.
JOINT_PREFIX='robot status and '
def parallel_question(text):
    user_line(text)
    if not text.lower().startswith(JOINT_PREFIX):return None
    rest=text[len(JOINT_PREFIX):].strip()
    if not rest:raise Failed('Add a question after robot status and.')
    user_line(rest)
    return rest

class ParallelReading:
    def __init__(self,sim,obs,emit):
        self.sim=sim
        self.emit=emit
        self.obs=obs
        self.prompt=sensor_payload(obs)
        self.report=None

    def confirm(self,model,record,guard):
        # Slot 0 keeps streaming into its own bounded queue while this
        # independent terminal proof is checked. No application locks.
        raw,stats=model._join('reading',guard)
        insist(stats['slot']==1 and not stats['discarded'])
        if not re.fullmatch(rb'\s*(left|right|stopped)[.!]?\s*',raw,re.IGNORECASE):
            raise Failed('Unclear direction from Qwen. Try asking again.')
        answer=raw.decode('ascii').strip()
        model._lane(1).check()
        model.common['check_model']()
        guard()
        checked={}
        report=classify_report(self.sim,self.obs,answer,checked)
        # A reading can age out during inference. Only a historical
        # statement is permitted. The simulator's lamp retains the
        # freshness result until the next request or a delivery failure.
        if not checked['fresh']:
            report=sensor_line(self.obs)+f" Past reading. Qwen checked its direction {checked['age_ns']//1_000_000} ms after receipt. See live panel."
        record['classification']=checked['classification']
        guard()
        self.emit(report)
        self.report=report
        if model.ledger:
            record['paired']=dict(checked,observation=self.obs,raw_direction=answer,
                prompt_sha=hashlib.sha256(self.prompt).hexdigest(),inference=stats,
                report=report,confirmed_ns=time.monotonic_ns())
        guard()

    def ordinary_part(self,answer):
        insist(self.report is not None)
        prefix=self.report+' Answer: '
        insist(answer.startswith(prefix) and len(answer)>len(prefix))
        return answer[len(prefix):]

    def compose(self,words,preview=False):
        insist(self.report is not None)
        prefix=self.report+' Answer: '
        room=MAX_REPLY-len(prefix)
        insist(room>=64)
        if preview and len(words)>room-3:return None
        if len(words)>room:words=words[:room-3]+'...'
        return prefix+words

class LocalModel:
    """Single owner. Dedicated local CPU processes for chat and signed observation."""
    def __init__(self,common,private):
        self.common=common;self.private=private;self.auto=bool(common.get('PRELOAD_LOCAL_MODEL',False))
        self.private_key=checked_dir(private) if private is not None else None
        self.child=self.endpoint=self.reader=None;self.history=[];self._facts=[];self.staged=None
        self.ledger=False;self.ends=[];self.prefill=[];self.jobs={};self.prepared={}
        self.sessions=self.turns=self.prefetches=0;self.idle_seconds=MAX_AGE;self.since=0.
        self.ready=self.fresh=self.want=False;self.want_prime=True

    def prompt_context(self):
        """Keep the public replay window. Shorten only its verified samples."""
        public,count=context(self.history)
        if not count or not self._facts:return public,count
        turns=[]
        for pair in self.history[-count:]:
            # An equal string or a repeated question has no provenance.
            fact=next((short for owned,short in self._facts if owned is pair),None)
            turns.append((pair[0],fact) if fact else pair)
        seed,used=context(turns)
        if used!=count or len(seed)>=len(public):return public,count
        return seed,count
    def request_preload(self):
        if self.auto and not self.history and not self.child:
            self.since=time.monotonic();self.want=True

    def _endpoint(self,channel):
        base=Path(__file__).parent
        insist(checked_dir(base)==tuple(self.common['RECORDS_IDENTITY']))
        root=Path(tempfile.mkdtemp(dir=base,prefix='w-'))
        identity=checked_dir(root)
        try:return Endpoint(root,self.common,channel)
        except BaseException:
            close_ipc(root,identity,None)
            raise

    def _boot(self):
        insist(self.child is None and self.reader is None and not self.jobs)
        try:
            self.endpoint=self._endpoint(0)
            self.child=self.endpoint.proc
            self.sessions+=1;self.turns=0;self.fresh=True
            # Authenticate the first endpoint as soon as it binds, even
            # if creation of the second process fails partway through.
            self.jobs['boot']=Transfer(self.endpoint)
            self.reader=self._endpoint(1)
            insist(self.reader.proc.pid!=self.child.pid)
            self.jobs['sensor_boot']=Transfer(self.reader)
        except BaseException:
            self.retire('partial_start',True)
            raise

    def _lane(self,slot):
        ep=self.reader if slot==1 else self.endpoint
        insist(ep is not None and slot in (0,1) and slot==ep.channel)
        return ep

    def _join(self,key,guard):
        task=self.jobs[key]
        result=task.take(guard)
        del self.jobs[key]
        if key in ('boot','sensor_boot'):
            self.ready='boot' not in self.jobs and 'sensor_boot' not in self.jobs
        elif key in (0,1):
            self.prepared[key]=task.prepared.encode('ascii')
            self.prefetches+=1
            if self.ledger:
                self.prefill.append(dict(result,worker=self.sessions,
                     duration_ms=round(1000*(task.finished-task.start),3),
                     completed_ns=int(1e9*task.finished),
                     seed=hashlib.sha256(self.prepared[key]).hexdigest()))
        return result

    def maintain(self):
        # Called only on empty input. Each slot has at most one background
        # request, n_predict=0, and no assistant response can come from it.
        if not self.auto or self.staged:return
        if time.monotonic()-self.since>=self.idle_seconds:
            self.want=False
            return
        try:
            if self.want and not self.child:
                self.want=False
                if os.getloadavg()[0]>=8:return
                self.common['check_model']()
                self._boot()
            if not self.child:return
            insist(self.child.poll() is None and self.reader.proc.poll() is None)
            for k,t in list(self.jobs.items()):
                if t.done.is_set():self._join(k,lambda:None)
                elif time.monotonic()-t.start>=45:raise Failed('Local model timed out.')
            if not self.want_prime or os.getloadavg()[0]>=8:return
            # The sensor slot gets one immutable system instruction. The
            # public slot may additionally see confirmed historical readings.
            wanted=[self.prompt_context()[0],SENSOR_PREFIX]
            for k,seed in enumerate(wanted):
                if ('boot','sensor_boot')[k] in self.jobs:continue
                self._lane(k).check()
                if k not in self.jobs and self.prepared.get(k)!=seed:
                    self.jobs[k]=Transfer(self._lane(k),k,seed,True,self.prepared.get(k))
            self.want_prime=not self.ready or any(k in self.jobs and self.jobs[k].prompt!=seed.decode('ascii')
                                for k,seed in enumerate(wanted))
        except (OSError,ValueError,AssertionError,RuntimeError,Failed):
            self.retire('preload_error',True)

    def retire(self,why,force=False):
        self.staged=None;self.ready=False;self.fresh=False;self.want=False;self.want_prime=True
        self.prepared.clear()
        lanes=[ep for ep in (self.endpoint,self.reader) if ep is not None]
        if not lanes:return
        # Reap every exact owned child even if an earlier endpoint fails
        # verification. Never remove a socket from a different namespace.
        failures=[]
        for ep in lanes:
            try:
                if ep.peer_id is None and ep.proc.poll() is None and ep.path.exists():
                    try:
                        with ep.open():pass
                    except (OSError,Failed):pass
            except BaseException as exc:failures.append(exc)
            ep.stop.set()
        for job in self.jobs.values():
            try:job.interrupt()
            except BaseException as exc:failures.append(exc)
        for ep in lanes:
            try:
                if ep.proc.poll() is None:ep.proc.terminate()
            except BaseException as exc:failures.append(exc)
        for ep in lanes:
            try:
                try:ep.proc.wait(timeout=4)
                except sp.TimeoutExpired:ep.proc.kill();ep.proc.wait()
            except BaseException as exc:
                failures.append(exc)
                if ep.proc.poll() is None:
                    try:ep.proc.kill();ep.proc.wait(timeout=4)
                    except BaseException as fatal:failures.append(fatal)
        for job in self.jobs.values():job.thread.join()
        self.jobs.clear()
        ended=[]
        for ep in lanes:
            cleared=False
            try:
                insist(ep.proc.returncode is not None)
                close_ipc(ep.root,ep.identity,ep.peer_id)
                cleared=True
            except BaseException as exc:failures.append(exc)
            # If a process died before authenticating its socket, do
            # not unlink an unidentified entry. Preserve and report it.
            ended.append(dict(channel=ep.channel,pid=ep.proc.pid,exit=ep.proc.returncode,
                              ipc_released=cleared,retained=None if cleared else ep.root.name))
        if self.ledger:
            self.ends.append(dict(pid=lanes[0].proc.pid,worker=self.sessions,exit=lanes[0].proc.returncode,
                reason=why,turns=self.turns,readers=len(self.jobs),ipc_released=all(e['ipc_released'] for e in ended),channels=ended))
        self.child=self.endpoint=self.reader=None;self.turns=0
        if failures:
            # Interactive sessions keep no chat ledger. Preserve only the
            # endpoint disposition, with no prompt, answer or sensor data.
            if self.private_key is not None:
                insist(checked_dir(self.private)==self.private_key)
                fd=os.open(self.private,os.O_RDONLY|os.O_NOFOLLOW|os.O_DIRECTORY)
                try:
                    st=os.fstat(fd)
                    insist((st.st_dev,st.st_ino)==self.private_key)
                    name='ipc-failure-%d-%d.json'%(self.sessions,time.monotonic_ns())
                    flags=os.O_WRONLY|os.O_CREAT|os.O_EXCL|os.O_NOFOLLOW
                    with os.fdopen(os.open(name,flags,0o600,dir_fd=fd),'w') as note:
                        json.dump({'channels':ended},note,sort_keys=True,separators=(',',':'))
                        note.flush();os.fsync(note.fileno())
                finally:os.close(fd)
            raise failures[0]

    def reset(self):
        try:
            self.retire('new_chat')
        finally:
            self.history.clear()
            self._facts.clear()

    def begin_context(self):
        # Keep an unused warm worker only if it has no conversation state.
        if not (self.fresh and not self.history and not self._facts and not self.staged):
            self.reset()

    def release_if_idle(self):
        if self.child and not self.staged and time.monotonic()-self.since>=self.idle_seconds:
            self.retire('idle')

    def generate(self,reset,question,stop,record,cancel,publish=None,early_reading=None,observation=None,alongside=None,eye_sample=None):
        origin_ns=time.monotonic_ns();start=time.monotonic()
        def guard():
            if stop.is_set() or cancel():raise Cancelled()
            if time.monotonic()-start>65:raise Failed('Local model timed out. Try a shorter question.')
        try:
            if reset:self.begin_context()
            guard()
            insist(not self.staged)
            self.want=False
            line=user_line(question)
            if 0 in self.jobs:self.jobs[0].yield_now.set()
            sensor=observation is not None
            slot=int(sensor)
            seed,count=sensor_seed() if sensor else self.prompt_context()
            if eye_sample is not None:
                eyes=self.common["eyes"]
                insist(not sensor and alongside is None and publish is None and early_reading is None)
                insist(question==eyes["question_for"](eye_sample))
                seed,count=eyes["SEED"],0
            if sensor:
                insist(early_reading is not None and question==observation_prompt(observation))
            elif alongside is not None:
                insist(type(alongside) is ParallelReading and early_reading is not None and publish is not None)
            else:insist(early_reading is None)
            insist(not sensor or alongside is None)
            if early_reading is None:self.common['check_model']()
            else:checked_preview(self.common['check_model'],early_reading,record if self.ledger else None)
            guard()
            if self.child and (self.child.poll() is not None or self.reader.proc.poll() is not None or time.monotonic()-self.since>=self.idle_seconds):
                self.retire('refresh')
            if not self.child:self._boot()
            self.fresh=False
            insist(0<len(seed)+32<=CONTEXT_LIMIT-space_for(line))
            primary=self._lane(slot)
            record.update(pid=self.child.pid,worker=self.sessions,backend_pid=primary.proc.pid,
                          reading_pid=self.reader.proc.pid,previous_turns=count,input_bytes=len(line))
            if self.ledger:
                public,kept=context(self.history)
                record.update(context_reserve=space_for(line),context_before=len(seed)+32,
                              seed_bytes=len(seed),public_bytes=len(public),kept_turns=count,
                              available_turns=kept,sensor_slot=sensor,
                              seed_digest=hashlib.sha256(seed).hexdigest(),
                              seed_savings=0 if sensor else len(public)-len(seed))
            # Independent readiness. A cold public worker or a previous
            # history chunk must never hold up the signed check, and a
            # pending signed startup must never stall an ordinary answer.
            def available(which):
                for key in (('boot','sensor_boot')[which],which):
                    waiting=self.jobs.get(key)
                    if waiting is None:continue
                    if not waiting.done.is_set():return False
                    self._join(key,guard)
                self._lane(which).check()
                return True
            prompt=sensor_payload(observation) if sensor else seed+USER+line+SUFFIX
            task=reading=None
            while True:
                guard()
                if alongside is not None and reading is None and available(1):
                    reading=self.jobs['reading']=Transfer(self.reader,1,alongside.prompt)
                    if self.ledger:record['reading_submit_ns']=time.monotonic_ns()
                if task is None and available(slot):
                    guard()
                    record['prefetched']=self.prepared.get(slot)==seed
                    task=self.jobs['answer']=Transfer(primary,slot,prompt)
                    if self.ledger:
                        record.update(model_submit_after_generate_ns=time.monotonic_ns()-origin_ns,
                                      prompt_sha=hashlib.sha256(prompt).hexdigest(),slot=slot)
                if task is not None and (alongside is None or reading is not None):break
                if reading is not None and reading.done.is_set() and alongside.report is None:
                    # The result may even be ready while public boot or
                    # prefill is still pending. Publish only after checking.
                    alongside.confirm(self,record,guard)
                if task is not None and task.done.is_set() and task.error:
                    self._join('answer',guard)
                stop.wait(.006)
            if alongside is not None and alongside.report is None:
                guard()
                alongside.confirm(self,record,guard)
            sent='';last=0;previews=0
            while True:
                guard()
                try:raw=task.samples.get(timeout=.012)
                except queue.Empty:
                    if task.done.is_set() and task.samples.empty():break
                    continue
                when=time.monotonic()
                if self.ledger:record.setdefault('first_token_ns',time.monotonic_ns()-origin_ns)
                if publish is not None and previews<10 and when-last>=.32:
                    bit=preview(raw)
                    if len(bit)>=len(sent)+12 and bit.startswith(sent):
                        visible=alongside.compose(bit,True) if alongside is not None else bit
                        if visible is None:continue
                        publish(visible);last=time.monotonic();previews+=1;sent=bit
                        record['previews']=previews+(2 if alongside is not None else 0)
                        record.setdefault('first_visible_s',round(last-start,3))
            raw,stats=self._join('answer',guard)
            finished=clean(raw)
            insist(finished.startswith(sent))
            if alongside is not None:
                if self.ledger:record['paired']['ordinary']=finished
                finished=alongside.compose(finished)
            primary.check()
            if alongside is not None:self._lane(1).check()
            self.common['check_model']()
            guard()
            if self.ledger:record.update(inference=stats)
            record.update(complete=True,warm=stats['cached']>0,seconds=round(time.monotonic()-start,3))
            self.staged=(question,finished,True,observation)
            return finished
        except BaseException as exc:
            self.retire('cancel' if isinstance(exc,Cancelled) else 'aborted',True)
            record['seconds']=round(time.monotonic()-start,3)
            if self.ledger and self.ends and self.ends[-1]['pid']==record.get('pid'):
                record['exit']=self.ends[-1]['exit']
            raise

    def commit(self,q,a,*,verified_age_ns=None):
        # Only after the guest has acknowledged the final frame.
        pair=(q,a)
        self.history=(self.history+[pair])[-3:]
        self._facts=[(key,val) for key,val in self._facts if any(key is p for p in self.history)]
        staged=self.staged
        if staged and staged[3] is not None:
            # Only the Bridge calls commit, after matching this observation
            # against the independent reader and receiving the final ACK.
            obs=staged[3]
            expect='left' if obs[3]<0 else 'right' if obs[3]>0 else 'stopped'
            if (direction_question(q) and staged[0]==observation_prompt(obs)
                    and a.startswith(sensor_line(obs)+' Qwen confirmed that reading ')
                    and re.fullmatch(expect+r'[.!]?',staged[1].lower()) and staged[2]):
                # The exact acknowledged answer must agree with the original
                # classifier receipt. Never reinterpret free-form chat as data.
                if (type(verified_age_ns) is int and 0<=verified_age_ns<2**63
                        and a==confirmed_line(obs,verified_age_ns)):
                    age_ms=verified_age_ns//1_000_000
                    fact=(f'Past simulated tick {obs[0]}: {obs[2]} mm, {expect} '
                          f'{abs(obs[3])} mm/s. Confirmed after {age_ms} ms.')
                    self._facts.append((pair,fact))
        self.turns+=1
        self.staged=None;self.since=time.monotonic()
        self.want_prime=True


# Only fixed simulation questions take a read-only sample. No chat text,
# parsed name, coordinate, or LLM token can change a motion target.
def direction_question(q):
    return ' '.join(q.lower().strip(' ?.!').split()) in {
        'which way is the robot moving','what direction is the robot moving',
        'which way is it moving','which way is the cart moving','robot direction',
        'is the robot moving left or right','what direction is the cart moving',
        'is the cart moving left or right','what direction is it moving',
        'where is the robot','where is the cart','how fast is the robot moving',
        'how fast is it moving','how fast is the cart moving','robot speed',
        'robot status','robot position','show robot status','which way is it going',
    }

def sensor_line(obs):
    seq,stamp,pos,speed=obs
    if type(seq) is not int or not 0<seq<2**32 or type(stamp) is not int or stamp<=0:
        raise Failed('Invalid observation time.')
    if type(pos) is not int or not 20<=pos<=480 or type(speed) is not int or not -160<=speed<=160:
        raise Failed('Invalid simulation reading.')
    v='stopped' if not speed else ('left' if speed<0 else 'right')+f' at {abs(speed)} mm/s'
    return f'Sensor tick {seq}: the simulated slide was at {pos} mm, {v}.'

def observation_prompt(obs):
    seq,stamp,pos,speed=obs
    sensor_line(obs)
    velocity=f'{speed:+d}' if speed else '0'
    prompt=f'Velocity: {velocity} mm/s'
    user_line(prompt)
    return prompt

def classify_report(sim,obs,output,record):
    # Only a single direction counts as an inference. Never fill a
    # missing/wrong prediction with a scripted answer or present it as live.
    m=re.fullmatch(r'\s*(left|right|stopped)[.!]?\s*',output.lower())
    if not m:raise Failed('Unclear direction from Qwen. Try asking again.')
    direction=m.group(1)
    result=sim.classify(obs[0],direction)
    if not result:raise Failed('Simulation sample expired. Try again.')
    age,correct,fresh=result
    record.update(classification=direction,age_ns=age,agrees=correct,fresh=fresh)
    if not correct:raise Failed('Direction did not match the sensor. No action taken.')
    return confirmed_line(obs,age)

def confirmed_line(obs,age):
    return sensor_line(obs)+f' Qwen confirmed that reading {age//1_000_000} ms after receipt. Snapshot only. Check the motion panel for the latest reading.'

class Bridge:
    """The two ends are 0600 named pipes in a fresh 0700 session folder."""
    def __init__(self,common,private,stack,audit=False):
        self.private=private
        self.model=LocalModel(common,private)
        self.sim=common.get('SIMULATION')
        self.eyes=common['eyes']
        self.eye=self.eyes['Eye'](private,stack)
        self.boot_profile={}
        self.audit=audit; self.model.ledger=audit
        self.new_panel=False
        self.stop=threading.Event()
        self.thread=threading.Thread(target=self._loop,name='aios-private-assistant',daemon=False)
        self.events=[];self.error=None;self.bad=0;self.sequence=0
        self.barriers=[];self.orphan_controls=0
        self.handshakes=0;self.pre_bytes=0;self.pre_lines=0;self.progress=None
        self.clocks=[];self.preamble=[];self.invalid=[];self.bindings={}
        for suffix in ('in','out'):
            path=private/('assistant.'+suffix)
            os.mkfifo(path,0o600)
            fd=os.open(path,os.O_RDWR|os.O_NONBLOCK|os.O_NOFOLLOW)
            stack.callback(os.close,fd)
            self.bindings[suffix]=(fd,path)
        self.to_guest=self.bindings['in'][0]
        self.from_guest=self.bindings['out'][0]
        self.check()

    def check(self):
        self.eye.check()
        for fd,p in self.bindings.values():
            st=os.fstat(fd)
            if not (stat.S_ISFIFO(st.st_mode) and stat.S_IMODE(st.st_mode)==0o600 and
                    st.st_nlink==1 and st.st_uid==os.getuid() and os.path.samestat(st,p.lstat())):
                raise RuntimeError('private pipe changed')
        if self.error:raise RuntimeError('local assistant stopped: '+self.error)

    def read(self,limit):
        while not self.stop.is_set():
            remaining=limit-time.monotonic()
            if remaining<=0:break
            try:
                if select.select([self.from_guest],[],[],min(remaining,.1))[0]:
                    return os.read(self.from_guest,1)
            except (InterruptedError,BlockingIOError):
                continue
        return None

    def _write(self,payload,limit):
        data=memoryview(payload)
        while data and not self.stop.is_set():
            remaining=limit-time.monotonic()
            if remaining<=0:return False
            try:
                if not select.select([],[self.to_guest],[],min(.05,remaining))[1]:continue
                count=os.write(self.to_guest,data)
            except (InterruptedError,BlockingIOError):
                continue
            if count<1:return False
            data=data[count:]
        return not data

    def send(self,msg):
        # The guest authorizes exactly one further block at a time.
        limit=time.monotonic()+6
        if not self._write(b'\n',limit):return False
        for i in range(0,len(msg),WIDTH):
            if not self._write(msg[i:i+WIDTH],limit):return False
            ack=self.read(min(limit,time.monotonic()+2.5))
            if ack in (b'\x18',b'\n'):
                self.model.reset()
                return False
            if ack==b'\x1a':return False  # Escape cancels only this turn.
            if i+WIDTH<len(msg):
                if ack!=b'\x06':return False
            else:
                return ack==b'\x04'
        return False

    def _remember(self,rec):
        self.progress=None
        if self.sim and not self.stop.is_set():
            if rec.get('kind')=='CANCEL':self.sim.state(3)
            elif not rec.get('delivered') or rec.get('kind')!='R1':self.sim.state(4)
            elif 'classification' not in rec:self.sim.state(2)
        # Interactive mode retains no words, per-prompt sizes, PIDs or text.
        if not self.audit:
            rec={k:rec[k] for k in ('kind','delivered') if k in rec}
            if len(self.events)>=48:del self.events[0]
        self.events.append(rec)

    def _snapshot(self):
        # A delayed delivery can miss a whole sensor period. Only the
        # assistant can wait. ask() checks the age under the simulator
        # lock, which is never held across select or a model request.
        until=time.monotonic_ns()+32_000_000
        for attempt in range(9):
            if attempt:
                remaining=until-time.monotonic_ns()
                if remaining<=0 or self.stop.is_set():return None
                if select.select([self.from_guest],[],[],min(remaining,4_000_000)*1e-9)[0]:return None
                if time.monotonic_ns()>=until or self.stop.is_set():return None
            value=self.sim.ask()
            if value is not None:return value
        return None

    def _answer(self,reset,seq,q):
        self.check()
        if seq<=self.sequence:
            self.bad+=1;return
        self.sequence=seq
        if reset=='barrier':
            # The same serial worker synchronously reaps the model and
            # completes the last transfer before it can reach this point.
            delivered=self._write(token(seq),time.monotonic()+2)
            if not self.audit and len(self.barriers)>=4:del self.barriers[0]
            self.barriers.append([seq,round(time.monotonic(),5) if self.audit else None,delivered])
            return
        if reset is None:
            # COM2 can carry one very specific non-chat request. Only send
            # local time of day. No date or location data is sent to AIOS.
            local=datetime.datetime.now().astimezone()
            day_ns=(local.hour*3600+local.minute*60+local.second)*10**9+local.microsecond*1000
            delivered=self.send(frame('R1',seq,f'{day_ns:014d}'))
            if not self.audit and len(self.clocks)>=4:del self.clocks[0]
            self.clocks.append([seq,local.isoformat() if self.audit else None,delivered])
            if delivered:
                self.model.release_if_idle()
                if self.new_panel:
                    self.model.request_preload();self.new_panel=False
            return
        self.new_panel=False
        received=time.monotonic_ns()
        rec=dict(sequence=seq,new_context=reset,bytes=len(q))
        if self.audit:rec['question']=q
        def publish(prefix):
            if not self.send(frame('P1',seq,prefix)):raise Cancelled()
            if self.audit:
                rec.setdefault('visible_prefixes',[]).append(prefix)
                self.progress=(seq,q,prefix)
        try:
            # N1 starts a new conversation even when its first sensor read
            # fails or its camera preview is canceled before generation.
            if reset:self.model.begin_context()
            question=q
            obs=alongside=None
            visual=self.eyes['interested'](q)
            seen=None
            second=None if visual else parallel_question(q)
            if second and not self.sim:raise Failed('No simulation reader. Try again.')
            if self.sim:
                self.sim.state(1)
                if visual:
                    seen=self.eye.ask(self.sim,self.stop)
                    if not seen:raise Failed("No fresh camera sample. Motion uses its own watchdog.")
                    question=self.eyes["question_for"](seen)
                    publish(self.eyes["initial"](seen))
                    if self.audit:
                        rec.update(vision=seen,model_question=question,previews=1,first_visible_s=round((time.monotonic_ns()-received)/1e9,5))
                elif second or direction_question(q):
                    obs=self._snapshot()
                    if obs is None:raise Failed('No fresh simulation sample. Try again.')
                    if second:
                        question=second
                        alongside=ParallelReading(self.sim,obs,publish)
                    else:
                        question=observation_prompt(obs)
                        if self.audit:rec.update(observation=obs,model_question=question)
            def immediate():
                submitted=time.monotonic_ns()
                prefix=sensor_line(obs)
                publish(prefix)
                if self.audit:
                    end=time.monotonic_ns()
                    rec.update(previews=1,sensor_receipt_ns=end-received,preview_start_ns=submitted-received,
                               sensor_transfer_ns=end-submitted,first_visible_s=round((end-received)/1e9,5))
            answer=self.model.generate(False,question,self.stop,rec,lambda: bool(select.select([self.from_guest],[],[],0)[0]),
                                       publish if not seen and (not obs or alongside) else None,immediate if obs else None,
                                       None if alongside else obs,eye_sample=seen,**({'alongside':alongside} if alongside else {}))
            if seen:
                raw=answer
                answer,confirmed=self.eyes["explain"](seen,raw)
                if self.audit:
                    rec.update(vision_model_reply=raw,vision_agrees=confirmed,vision_elapsed_ns=time.monotonic_ns()-seen["at_host_ns"])
                # Historical camera reply only. Motion reports have their own age checks.
                self.sim.state(2 if confirmed else 4)
                rec['classification']='camera sample'
            elif alongside:
                if self.audit:rec['previews']=len(rec['visible_prefixes'])
            elif obs:
                if self.audit:rec['raw_direction']=answer
                answer=classify_report(self.sim,obs,answer,rec)
            kind='R1'
        except Cancelled:
            rec.update(kind='CANCEL',delivered=False)
            self._remember(rec)
            return
        except Failed as e:
            answer=str(e);kind='E1'
        except Exception as e:
            answer='Local model unavailable. Check the launcher.'
            rec['fault']=type(e).__name__;kind='E1'
        self.check()
        if self.stop.is_set() or select.select([self.from_guest],[],[],0)[0]:
            self.model.retire('cancel',True)
            if self.audit and self.model.ends and self.model.ends[-1]['pid']==rec.get('pid'):
                rec['exit']=self.model.ends[-1]['exit']
            rec.update(kind='CANCEL',delivered=False)
            self._remember(rec)
            return
        rec.update(kind=kind,output_bytes=len(answer))
        if self.audit:rec['answer']=answer
        rec['delivered']=self.send(frame(kind,seq,answer))
        if rec['delivered'] and kind=='R1':
            # The two outputs share a display frame, not a prompt.
            # Retain only the ordinary question and the portion of its
            # reply the guest actually acknowledged, including clipping.
            if alongside:
                self.model.commit(question,alongside.ordinary_part(answer))
            else:
                self.model.commit(q,answer,verified_age_ns=rec.get('age_ns') if obs and rec.get('agrees') else None)
        elif self.model.child is not None:
            self.model.retire('unacknowledged',True)
        self._remember(rec)

    def _loop(self):
        try:
            # No guest data, actions or user prompt. Let the model loader
            # overlap firmware on an independently owned local process. If
            # under pressure, the normal later path remains available.
            if self.sim is not None and self.model.auto and not self.stop.is_set():
                self.boot_profile['request_ns']=time.monotonic_ns()
                self.model.request_preload()
                self.model.maintain()
                self.boot_profile.update(returned_ns=time.monotonic_ns(),spawned=bool(self.model.child))
            pending=bytearray();overflow=False
            while not self.stop.is_set():
                b=self.read(time.monotonic()+.25)
                if b is None:
                    if not self.stop.is_set() and not pending and not overflow:
                        self.model.maintain()
                    continue
                if not self.handshakes:
                    # Firmware uses the port as an output console before we
                    # acquire it. A framed guest greeting opens our parser.
                    self.pre_bytes+=1
                    if self.pre_bytes>65536:raise RuntimeError("missing guest handshake")
                    if b==b'\n':
                        if not overflow and bytes(pending)==HELLO:
                            self.handshakes=1;self.new_panel=True
                            self.boot_profile['greeting_ns']=time.monotonic_ns()
                            self.preamble.append(dict(before_hello=self.pre_bytes-len(HELLO)-2,lines=self.pre_lines))
                        else:self.pre_lines+=1
                        pending.clear();overflow=False
                    elif len(pending)<len(HELLO):pending.extend(b)
                    else:overflow=True
                    continue
                if b in (b'\x18',b'\x1a'):
                    pending.clear();overflow=False
                    if b==b'\x18':
                        self.new_panel=False
                        self.model.reset()
                elif b in (b'\x06',b'\x04',b'\x15') and not pending and not overflow:
                    # These are strictly transport controls. Count any
                    # strays explicitly and fail validation if one occurred.
                    self.orphan_controls+=1
                elif b==b'\n':
                    if not overflow and pending==HELLO:
                        self.model.reset()
                        self.handshakes+=1;self.new_panel=True
                        if self.sim:self.sim.state(0)
                    elif pending or overflow:
                        req=None if overflow else parse(bytes(pending))
                        if req:self._answer(*req)
                        else:
                            self.bad+=1
                            if len(self.invalid)<4:self.invalid.append(dict(length=len(pending),overflow=overflow,after=self.sequence))
                    pending.clear();overflow=False
                elif len(pending)<MAX_REQUEST+29:pending.extend(b)
                else:overflow=True
        except Exception as ex:self.error=type(ex).__name__
        finally:
            self.model.retire('shutdown',bool(self.model.staged))
            self.model.reset()

    def close(self):
        self.stop.set()
        if self.thread.ident is not None:self.thread.join()
        self.check()
