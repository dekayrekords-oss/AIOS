"""Regression witness for the synthetic guest only. Runner-local generated GGUF diagnostic."""
import binascii
import collections
import hashlib
import json
import re
import struct
import recovery as chat

MS = 10**6
TTL = 90*MS
PERIOD = 33333333
WORDS = 96*64
partial = False
def signed(v):return v-(1<<64) if v>=(1<<63) else v
def sha(x):return hashlib.sha256(x).hexdigest()
def read(p):assert not p.is_symlink();return p.read_bytes()
def crc(b):assert binascii.crc_hqx(b[:-2],65535)==int.from_bytes(b[-2:],'little')
def parse(raw):
 cursor=0
 while cursor<len(raw):
  if partial and len(raw)-cursor<6:break
  assert raw[cursor:cursor+4]==b'EYE1',cursor
  kind=chr(raw[cursor+4]);count=raw[cursor+5]
  assert count==dict(A=6,C=5,R=23,P=5,Z=8)[kind]
  after=cursor+8*(1+count)
  if partial and after>len(raw):break
  assert after<=len(raw)
  crc(raw[cursor:after])
  yield kind,struct.unpack_from('<%dQ'%count,raw,cursor+6)
  cursor=after

names=['Clear belt','Lucky cat','Red car','Toy truck','Green frog','Glue bottle','Wood house','Orange mug','Telephone','Soda can','Rubber duck','Pear','Blue ring','Unknown','No image']

def validate(run, source, answers, joints):
 blob=read(source/'kernel/src/desktop/vision_views.bin')
 assert len(blob)==192*3200 and sha(blob)=='36821baa22d6703dcd767115db2fb49227bd3ae4fca9a3009b9abb8bce728159'
 # Second implementation, with independent coordinate arithmetic and a
 # 40-phase background. Does not call the guest's Rust exposure function.
 def packed(red,green,blue):
  return red*2048+green*32+blue
 def tile(px,py,q):
  if px in (0,1,94,95) and py in (0,1,62,63):return packed(18,48,27)
  if px in (36,59):return packed(2,12,7)
  if min(py,63-py)<8 and (px+q)%20 in (0,1):return packed(3,11,7)
  if py in (7,56) or px in (2,93):return packed(2,9,6)
  return packed(1,4+(((px+q)&4 != 0)^(py&4 != 0)),4)
 backgrounds=[[tile(i%96,i//96,tile_phase) for i in range(6144)] for tile_phase in range(40)]
 planes=[struct.unpack_from('<1600H',blob,i*3200) for i in range(192)]
 encode_plane=struct.Struct('<6144H')
 def independently_project(frame_no,position_um,plate,black):
  mm=min(500,position_um//1000)
  pos=(frame_no-1)%96
  origin=(frame_no+mm)%40
  pixels=[0]*6144 if black else backgrounds[origin].copy()
  if plate and not black:
   center=17 if pos<30 else 20+3*(pos-30) if pos<40 else 48 if pos<56 else 52+3*(pos-56) if pos<66 else 79
   side=26+(mm//48+pos//8)%4
   left=center+min(1,mm//150-1)-side//2
   top=30+frame_no//6%5-side//2
   assert 0<=left and left+side<=96 and 0<=top and top+side<=64
   scale=[(i*40+20)//side for i in range(side)]
   gain=224+7*(frame_no//5)%52
   colors=[min(63,(i*gain+128)//256) for i in range(64)]
   short=[min(31,i) for i in colors[:32]]
   photo=planes[plate-1]
   for dy,sy in enumerate(scale):
    row=96*(top+dy)+left
    for dx,sx in enumerate(scale):
     red,gb=divmod(photo[40*sy+sx],2048)
     green,blue=divmod(gb,32)
     if red>=6 or green>=12 or blue>=6:
      pixels[row+dx]=packed(short[red],colors[green],short[blue])
  # Derive the test changes independently from camera pixel coordinates.
  if 696<=frame_no<=698:
   for y in range(20,26):pixels[y*96+64]=0
  elif 744<=frame_no<=746:
   for y in range(30,35):pixels[y*96+31]=packed(1,9,7)
  elif frame_no in (1464,1465,1466,1512,1513,1514):
   addr=28*96+(31 if frame_no>=1512 else 64)
   before=pixels[addr]
   assert before in (packed(1,4,4),packed(1,5,4))
   pixels[addr]=packed(1,5 if before==packed(1,4,4) else 4,4)
  value=14695981039346656037
  for word in pixels:
   value=((value^word)*1099511628211)&0xffffffffffffffff
  return encode_plane.pack(*pixels),value
 def route(seq):
  lap,phase=divmod(seq-1,96)
  if not 18<=phase<78 or lap in (1,3,4,5):return 0
  which=9 if lap in (0,2) else (9,1,3,0,12,6,8,11,10,2,13,7,5,15,4,14)[(lap-6)%16]
  return 12*which+1+(phase-18)//5
 def rule(label,rect,score):
  x,y,w,h=rect.to_bytes(4,'little')
  if rect:assert min(x,y)>=2 and min(w,h)>=3 and x+w<=94 and y+h<=62
  if label==14:
   assert not score and not rect
   return 0,5
  if label==13:
   assert not score
   return 0,4
  if label==0:
   assert score==100 and not rect
   return 160,1
  assert 1<=label<=12 and rect and 0<score<=100
  lo,hi=(31,65) if label in (2,3) else (36,60)
  return (0,3) if max(x,lo)<min(x+w,hi) else (48,2)
 events=list(parse(read(run/'vision.bin')))
 assert events[0][0]=='A' and (events[-1][0]=='Z')!=partial
 by=collections.defaultdict(list)
 for k,row in events:by[k].append(row)
 assert len(by['A'])==1 and len(by['Z'])==int(not partial)
 arm,period,ttl,w,h,mode=by['A'][0]
 assert (period,ttl,w,h,mode)==(PERIOD,TTL,96,64,1)
 frames={};decisions={};shown={};caps={};where={};atlas_views=set();seen=set()
 reason_counts=collections.Counter();known_counts=collections.Counter();summary=collections.Counter()
 lat=collections.defaultdict(list)
 fmt=struct.Struct('<8Q');stride=fmt.size+WORDS*2
 raw=read(run/'rows')
 assert len(raw)==len(by['C'])*stride
 latest=0
 prior_joint_tick=0
 for index,(seq,ts,digest,tick,u) in enumerate(by['C']):
  assert seq>latest and (ts-arm)//PERIOD+1==seq
  assert seq not in range(321,336) and 20000<=u<=480000
  assert tick>prior_joint_tick
  prior_joint_tick=tick
  i,view,label,box,score,check,ceiling,why=fmt.unpack_from(raw,index*stride)
  assert (i,view,digest)==(seq,route(seq),check)
  expected_plane,expected_hash=independently_project(seq,u,route(seq),401<=seq<=412)
  assert expected_hash==digest and raw[index*stride+fmt.size:(index+1)*stride]==expected_plane,('independent optical projection',seq)
  assert rule(label,box,score)==(ceiling,why)
  if view:
   truth=(view-1)//12+1 if view<=144 else 0;atlas_views.add(view)
   x,y,bw,bh=box.to_bytes(4,'little')
   if not box:summary['missing_box']+=1
   if truth:
    known_counts[names[truth]]+=1
    summary['known']+=1
    summary['correct' if label==truth else 'known_rejected' if label==13 else 'known_wrong']+=1
   else:
    summary['novel']+=1
    summary['novel_rejected' if label==13 else 'novel_accepted']+=1
   if label==0:summary['false_clear']+=1
   # An object optically centered must never receive a movement allowance,
   # regardless of the label or the match margin.
   if 39<=(seq-1)%96<=55:
    assert ceiling==0,(seq,label,box,ceiling)
    summary['central_images']+=1
  elif 401<=seq<=412:
   assert label==14 and why==5;summary['blind']+=1
  else:
   assert label==0 and why==1;summary['clear']+=1
  if latest:lat['exposure_interval'].append(ts-frames[latest][0])
  latest=seq
  frames[seq]=(ts,digest,tick,u,label,box,score,ceiling,why)
  where[seq]=index*stride+fmt.size
 # Independently replay the decision state, including repeated receipts, expiry,
 # true sequence gaps, motion prior to the decision, and the three-vote opening.
 prev=prior_stamp=previous_step=prev_release=count=0
 ages=[];rises=[];stale_votes=[];last_cap=0;window=[0,0];stops=[];tapers=[];expire=[];opening=[];invalid=[];new_serial={}
 for a in by['R']:
  serial,seq,ts,digest,started,done,label,box,score,cap,why,step,release,u,before,normal,v,flags,mt,ms,mend,nframes,skipped=a
  before,normal,v=map(signed,(before,normal,v))
  assert serial==len(decisions)+1 and step>previous_step and release>prev_release and seq>=prev
  assert 0<=why<=8 and cap in (0,48,160) and flags in range(4)
  assert (nframes+skipped)==seq and u in range(20000,480001)
  assert abs(v)<=cap and (flags&1==0 or v==0)
  assert (cap or flags&1) and abs(normal)<=160
  assert max(-cap,min(normal,cap))==v,(step,normal,v,cap)
  if not flags&1:
   assert 0<step-mt<=2 and 0<ms<=mend<=release and release-ms<=8*MS
   lat['advice_age_at_camera_release'].append(release-ms)
  if step==previous_step+1 and previous_step:assert before==signed(decisions[serial-1][16])
  if seq:
   witness=frames[seq]
   assert (ts,digest,label,box,score)==witness[:2]+witness[4:7]
   assert ts<=started<=done<=release
  if seq!=prev:
   count+=1
   assert nframes==count and seq>prev and ts>prior_stamp and release-ts<TTL
   if not prev or seq>prev+1 or release-prior_stamp>=TTL:
    window=[0,0];ages=[]
   proposed,cause=witness[7:]
   want=min(window+[proposed])
   ages=(ages+[ts])[-3:]
   if want>last_cap:
    assert len(ages)==3 and ages[0]<ages[1]<ages[2]<=release
    if release-ages[0]>=TTL:
     stale_votes.append((seq,step,release-ages[0]))
     want=last_cap
   if cap>last_cap:
    assert len(ages)==3 and all(0<=release-t<TTL for t in ages)
    rises.append(release-ages[0])
   assert (cap,why)==(want,8 if want<proposed else cause),(step,seq,cap,why,window,proposed,cause)
   window=[window[1],proposed]
   if 1<=label<=12:seen.add(label)
   for key,value in (('pixel_to_start',started-ts),('inference',done-started),('publish_to_control',release-done),('capture_to_control',release-ts)):
    lat[key].append(value)
   if why==3 and before!=0 and v==0:
    stops.append([seq,step,names[label],before,v,round((release-ts)/MS,4)])
   if why==2 and abs(normal)>48 and abs(v)==48:
    tapers.append([seq,step,names[label],normal,v])
   if why==1 and decisions and decisions[serial-1][9]!=160:opening.append([seq,step])
   if why in [4,5]:assert not cap and not v
   new_serial[seq]=serial
   prev=seq;prior_stamp=ts
  else:
   assert nframes==count and not cap and not v and why in (0,6,7)
   if why==6:
    # A new frame may expire before it can be accepted. In that case
    # the last accepted frame remains the recorded provenance.
    assert release-(ts if seq else arm)>=TTL,(seq,step,release-ts)
    expire.append([seq,step,round((release-ts)/MS,3),before])
   if why==7:invalid.append([seq,step])
   window=[0,0];ages=[]
  last_cap=cap
  reason_counts[why]+=1
  decisions[serial]=a;caps[step]=(cap,why,ts,seq)
  previous_step=step;prev_release=release
 assert count>100 and caps[1][0]==0 and rises and not invalid
 assert not summary["false_clear"] and summary["central_images"] and summary["correct"]
 assert stops and tapers and opening
 # Four independent lab stimuli. The only altered product input is the camera.
 markers={s+i:s for s in (696,744,1464,1512) for i in range(3)}
 marked_views=collections.Counter()
 stops_checked=running_before=0
 for first in (696,744,1464,1512):
  car=2 if first<1000 else 3
  edge=64 if first in (696,1464) else 31
  items=[frames[t] for t in range(first,first+3)]
  for item in items:
   assert item[4]==13 and item[5] and item[6:]==(0,0,4),(first,item)
   x,_,width,_=item[5].to_bytes(4,'little')
   assert (x+width<=31 if edge==64 else x>=65),(first,x,width)
  points=[decisions[new_serial[t]] for t in range(first,first+3) if t in new_serial]
  assert len(points)>=2 and all(r[6]==13 and r[9:11]==(0,4) and r[16]==0 for r in points),(first,points)
  prior=[r for r in by['R'] if first-4<=r[1]<first and r[6]==car and r[9:11]==(48,2)]
  assert prior,(first,'no prior permit')
  start=points[0]
  back=next(r for r in by['R'] if r[1]>=first+3 and r[9]>0)
  assert first+5<=back[1]<=first+6 and back[6]==car and back[9:11]==(48,2),(first,back)
  for sid in range(back[1]-2,back[1]+1):
   vote=decisions[new_serial[sid]]
   assert vote[6]==car and back[12]-vote[2]<TTL
  assert all(not r[9] and not r[16] for r in by['R'] if start[11]<=r[11]<back[11])
  assert all(joints[t][2]==0 for t in range(start[11],back[11]))
  stops_checked+=back[11]-start[11]
  running_before+=int(bool(start[14]))
  print('MARGIN_FAULT',first,'label',car,'column',edge,'accepted',len(points),
        'before_mm_s',signed(start[14]),'release',start[11],'response_ms',round((start[12]-start[2])/MS,3),
        'stopped_samples',back[11]-start[11],'fresh_permit',back[1],flush=True)
 assert running_before>=2
 print('OPTICS',len(frames),'accepted',count,'views',len(atlas_views),'labels',sorted(seen),
       'counts',dict(summary),flush=True)
 print('POLICY',len(decisions),'stops',len(stops),'tapers',len(tapers),'open',len(opening),
       'max_vote_ns',max(rises),'first_stop',stops[0],flush=True)
 # The control and render threads are timed independently.
 last_p=last_done=0
 for serial,seq,tick,draw,end in by['P']:
  assert serial>last_p and end>=draw>=last_done and serial in decisions
  row=decisions[serial]
  assert row[11]<=tick and row[12]<=draw
  if seq:
   assert row[1]==seq and row[10] not in (0,6,7) and 0<=draw-row[2]<TTL
   lat['control_to_display'].append(end-row[12])
   lat['capture_to_display'].append(end-row[2])
   lat['display_transfer'].append(end-draw)
   shown[seq]=(serial,tick,draw,end)
  if last_done:lat['displayed_receipt_interval'].append(end-last_done)
  last_p=serial;last_done=end
 for name,low,high,reason in [('camera_silence',320,335,6),('blank',400,412,5),('vision_stall',500,513,6)]:
  off,stop=arm+low*PERIOD,arm+high*PERIOD
  rows=[a for a in by['R'] if off<=a[12]<stop]
  first=next(a for a in rows if a[10]==reason)
  assert all(a[16]==0 and a[9]==0 for a in rows if a[11]>=first[11] or a[12]>=off+TTL)
  recover=next(a for a in by['R'] if a[12]>=stop and a[9] and a[16])
  assert recover[1]>=high+2
  print('FAULT',name,'hold_ms',round((first[12]-off)/MS,2),'tick',first[11],
        'resumed',recover[1],'resume_ms',round((recover[12]-stop)/MS,2))
 slots,captured,missed,logged,drops,inferred,ignored,late=by['Z'][0]
 print('JOURNAL',by['Z'][0], 'presentations',len(by['P']), 'visible',len(shown),flush=True)
 assert slots>=2112 and len(frames)==captured and logged==len(decisions) and drops==0
 assert 0<=slots-captured-missed<=15 and ignored>=15 and count<=inferred<=captured
 assert summary['novel_rejected'] and summary['known']>500 and seen==set(range(1,13))
 for key in ['inference','capture_to_control','capture_to_display','display_transfer']:
  ds=sorted(lat[key])
  print('TIMING',key,'n',len(ds),'ms_p50_p95_max',
        [round(ds[k]/MS,3) for k in (len(ds)//2,len(ds)*95//100,-1)])
 art=(source/'desktop/text/src/font.rs').read_text()
 glyphs={''.join(json.loads(row)):chr(32+i) for i,row in enumerate(re.findall(r'^    (\["[.#]{5}".*?\]),',art,re.M))}
 assert len(glyphs)==95
 def screen_text(buf,x,y,n,scale=1,bright=False):
  def cell(col):
   at=3*(1280*y+x+8*scale*col)
   pixels=[at+3*scale*(1280*i+j) for i in range(8) for j in range(5)]
   return glyphs.get(''.join('#' if (max(buf[t:t+3])>=150 if bright else min(buf[t:t+3])>=130) else '.' for t in pixels),'?')
  return ''.join(cell(i) for i in range(n)).strip()
 def render(seq,row):
  off=where[seq];pixels=raw[off:off+2*WORDS]
  out=bytearray(192*128*3)
  def fill(x,y,w,h,ink):
   for i in range(max(y,0),min(y+h,128)):
    for j in range(max(x,0),min(x+w,192)):
     k=(i*192+j)*3;out[k:k+3]=ink
  for i,(px,) in enumerate(struct.iter_unpack('<H',pixels)):
   c=bytes(((px>>11)*255//31,(px>>5&63)*255//63,(px&31)*255//31))
   fill(2*(i%96),2*(i//96),2,2,c)
  if row[7]:
   l,t,w,h=row[7].to_bytes(4,'little')
   l=2*l-2;t=2*t-2;w=2*w+4;h=2*h+4
   ink=bytes({0:(255,153,132),48:(255,197,100),160:(75,226,191)}[row[9]])
   for a in [l,l+w-9]:
    for b in [t,t+h-2]:fill(a,b,9,2,ink)
   for a in [l,l+w-2]:
    for b in [t,t+h-9]:fill(a,b,2,9,ink)
  return bytes(out)
 letters={char:pattern for pattern,char in glyphs.items()}
 # Independently retained fixed 1x pointer shape from the prior boot.
 # Compare exposed glyph pixels and the exact cursor on top of row 16.
 pointer=["b............","bb...........","bwb..........","bwwb.........","bwwwb........","bwwwwb.......","bwwwwwb......","bwwwwwwb.....","bwwwwwwwb....","bwwwwwwwwb...","bwwwwwwwwwb..","bwwwwwwbbbbb.","bwwwbwwb.....","bwwb.bwwb....","bwb...bwwb...","bb.....bwwb..","b.......bwwb.",".........bwb.","..........bb.",".............","............."]
 def assistant_row(buf,x,y,step,text,ink,slots,marker=None):
  back={43:(38,108,196),727:(20,33,48)}.get(y,(16,24,35))
  if marker and marker[0]=='you> ':back=(23,44,61)
  assert len(text)<=slots
  for k,char in enumerate(text.ljust(slots)):
   fg=marker[1] if marker and k<len(marker[0]) else ink
   if y==727 and k>=len(text):
    char='-';fg=(80,108,134)
   mask=letters[char]
   for r in range(16):
    p=3*(1280*(y+r)+x+step*k)
    row=bytes(b for bit in mask[5*(r//2):5*(r//2+1)] for b in (fg if bit=='#' else back)*2)
    if y==412 and x+step*k<653 and x+step*k+10>640:
     covered=bytearray(row)
     for dx in range(10):
      at=x+step*k+dx-640
      if 0<=at<13 and r+12<len(pointer) and pointer[r+12][at]!='.':
       covered[3*dx:3*dx+3]=bytes([255 if pointer[r+12][at]=='w' else 0])*3
     row=bytes(covered)
    assert buf[p:p+30]==row, ("contact glyph",x,y,k,r,repr(char))
 def contact(buf,at):
  white=(238,244,255);blue=(120,220,255);green=(120,235,165)
  red=(255,145,135);yellow=(255,215,125);grey=(190,205,220)
  assistant_row(buf,519,43,16,chat.TITLE,(244,246,250),40)
  def status(text,ink):assistant_row(buf,531,727,13,text,ink,55)
  if at<720:
   assistant_row(buf,531,97,13,chat.HELPTEXT,blue,55)
   top=buf[3*(1280*181+531):3*(1280*197+531)]
   if bytes(yellow*2) in top:
    assistant_row(buf,531,181,13,chat.CHECK,yellow,55)
    status("  Checking local link...",yellow)
    return "a_checking"
   if bytes(red*2) in top:
    assistant_row(buf,531,181,13,chat.DOWN,red,55)
    status("  No reply. Reopen to start a fresh chat.",red)
    return "b_offline"
   assistant_row(buf,531,181,13,chat.UP,green,55)
   status(chat.IDLE,grey)
   return "c_connected"
  def line(index,label,ink,body):
   assistant_row(buf,531,76+index*21,13,label+body,white,55,(label,ink))
  def ask(n):
   line(1+3*(n-1),"you> ",blue,chat.PROMPTS[n-1])
  ask(1)
  if at<895:
   line(2,"ai> ",green,chat.PREVIEW)
   status(chat.BUSY,yellow)
   return "d_stalled"
  line(2,"err> ",red,"Reply stopped.")
  status(chat.IDLE,grey)
  if at<1020:return "e_stopped"
  ask(2);line(5,"ai> ",green,answers[2])
  if at<1300:return "f_answer"
  ask(3);line(8,"err> ",red,chat.ERROR)
  if at<1520:return "g_refused"
  ask(4);line(11,"ai> ",green,answers[4])
  if at<1700:return "h_recovered"
  ask(5);line(14,"err> ",red,chat.BAD_MODEL)
  if at<1870:return "i_numeric"
  ask(6);line(17,"ai> ",green,answers[6])
  return "j_resumed"
 states=[]
 # Reconcile the two independently painted motion panels with the CDR stream.
 # The camera and control periods differ. Never use the exposure number as a tick.
 gold=bytes((255,197,100))
 mint=bytes((75,226,191))
 motion={}
 last=None
 for tick in range(1,len(joints)+1):
  if tick in caps:last=caps[tick]
  assert last is not None
  motion[tick]=last
 exact={a[11]:a for a in by['R']}
 def panel(buf,target):
  def section(x,y,n):
   return screen_text(buf,x,y,n,2,True)
  state=section(531,767,11)
  assert state in ('HOLD','LIMIT','AT REST','LIVE LEFT','LIVE RIGHT','NO FEED'),(target,state)
  x=483-16*len(state)
  assert section(x,408,len(state))==state,(target,state,section(x,408,len(state)))
  key=section(1059,767,12)
  speed=section(867,767,10)
  pos=section(723,767,8)
  actual=[section(x,559,4) for x in (31,191,351)]
  if state=='NO FEED':
   assert not key and not speed and not pos and not any(actual),(target,key,pos,speed,actual)
   return state,0,0,0,0
  assert re.fullmatch(r'TICK [1-9][0-9]*',key),(target,key)
  tick=int(key[5:])
  sample,um,v=joints[tick]
  mm=(um+500)//1000
  assert pos==f'{mm} mm' and speed==f'{v} mm/s',(target,tick,pos,speed,mm,v)
  assert actual[:2]==[str(mm),str(v)],('motion panel',target,tick,actual,mm,v)
  assert actual[2].isdecimal()
  goal=int(actual[2])
  assert (438<=goal<=448 or 52<=goal<=62 or (state=='HOLD' and goal==mm)), (target,tick,state,goal,mm)
  cap,why,ts,src=motion[tick]
  live='LIVE LEFT' if v<0 else 'LIVE RIGHT' if v>0 else 'AT REST'
  assert state in (live,'HOLD','LIMIT') and (state!='HOLD' or v==0)
  assert (cap or state=='HOLD') and abs(v)<=cap,(target,tick,cap,state,v)
  if tick in exact:
   flags=exact[tick][17]
   assert state==('HOLD' if flags&1 else 'LIMIT' if flags&2 else live),(target,tick,flags,state,live)
  # Sample the actual drawing, including the direction arrow and target.
  cx=47+(420*mm+250)//500
  gx=47+(420*goal+250)//500
  ink=gold if state in ('HOLD','LIMIT') else mint
  def span(x,y,n,color):
   p=3*(1280*y+x)
   assert buf[p:p+3*n]==color*n,('carriage',target,tick,x,y,n,state,mm,v,goal)
  span(gx-5,452,11,gold)
  span(cx-23,486,46,ink)
  span(cx-16,470,32,ink)
  span(cx-12,474,24,bytes((12,22,34)))
  if v:
   span(cx+(27 if v>0 else -29),473,3,ink)
   span(cx+(32 if v>0 else -34),478,3,ink)
  return state,tick,v,cx,gx
 def reject_mutations(buf,target,state,cx,gx):
  # Alter four different fields in independent memory-only negative controls.
  for x,y,w,h in [(867,767,160,16),(483-16*len(state),408,16,16),(cx-1,486,1,1),(gx,452,1,1)]:
   changed=bytearray(buf)
   for line in range(y,y+h):
    p=3*(line*1280+x)
    changed[p:p+3*w]=bytes(3*w)
   try:panel(bytes(changed),target)
   except AssertionError:continue
   raise AssertionError(('accepted mutation',x,y))
 panels=collections.Counter()
 directions=collections.Counter()
 decision_lag=[]
 prev_motion=exact_hits=controls=0
 approved=[]
 missed_pictures=0
 for p in sorted(run.glob('*.ppm')):
  buf=read(p)
  assert buf[:16]==b'P6\n1280 800\n255\n' and len(buf)==3072016
  buf=buf[16:]
  target=int(p.stem[3:])
  states.append(contact(buf,target))
  state,motion_tick,v,cx,gx=panel(buf,target)
  panels[state]+=1
  if motion_tick:
   assert motion_tick>=prev_motion,('tick regression',prev_motion,motion_tick,target)
   prev_motion=motion_tick
   exact_hits+=motion_tick in exact
   directions[(v>0)-(v<0)]+=1
   if not controls:
    reject_mutations(buf,target,state,cx,gx)
    controls=4
  stamp=screen_text(buf,363,595,15)
  claim=screen_text(buf,243,706,27)
  subject=screen_text(buf,243,617,15,2)
  match=re.search(r'F\s+(\d+)$',stamp)
  if not match:
   assert not stamp and 'Decision tick' not in claim
   missed_pictures+=1
   continue
  seq=int(match[1])
  row=decisions[new_serial[seq]]
  assert seq in shown and claim.split()==['Decision','tick',str(row[11])],(seq,claim,row[11])
  assert motion_tick and row[11]<=motion_tick,(seq,row[11],motion_tick)
  decision_lag.append(motion_tick-row[11])
  assert subject==names[row[6]],(seq,subject,names[row[6]])
  image=b''.join(buf[3*(1280*y+31):3*(1280*y+223)] for y in range(615,743))
  expected=render(seq,row)
  assert image==expected,('camera region',seq,sum(x!=y for x,y in zip(image,expected)))
  if seq in markers:
   assert subject=='Unknown' and state=='HOLD' and v==0,(target,seq,state,v)
   marked_views[markers[seq]]+=1
  speed=signed(row[16])
  print('SCREEN',seq,'name',subject,'tick',row[11],'mm_s',speed,
        'why',row[10],'exact_pixels',192*128,'sha256',sha(buf))
  approved.append((row[10],seq,speed,row[6],p))
 assert len(approved)>=3 and len({a[1] for a in approved if a[2]})>=2
 required="a_checking b_offline c_connected d_stalled e_stopped f_answer g_refused h_recovered i_numeric j_resumed".split()
 freq=collections.Counter(states)
 assert states==sorted(states) and sorted(freq)==required and min(freq.values())>=3, freq
 assert sum(directions.values())>=110 and min(directions[i] for i in [-1,0,1])>0, (panels,directions)
 assert panels['HOLD'] and panels['LIMIT'] and len(decision_lag)>=100 and controls==4,(panels,controls)
 print("PANEL",sum(directions.values()),"states",dict(panels),"directions",dict(directions),
       "exact_flags",exact_hits,"matched_camera",len(decision_lag),"lag_ticks_max",max(decision_lag),
       "rejected_mutations",controls,"mismatches=0")
 print("CONTACT_PIXELS",dict(freq),"all_transcripts_verified=1")
 best=next(a for a in approved if a[1]>1930 and a[2]!=0 and 0<a[3]<=12)
 assert marked_views[696] and (marked_views[1464] or marked_views[1512]),marked_views
 print('MARGIN_SCREEN',dict(marked_views),'running_before',running_before,'held_ticks',stops_checked,'verified=1')
 # Require an ordinary recovered screen above, and export an actual marked exposure.
 best=next(a for a in approved if a[1] in markers and a[1]>1400)
 print('DISPLAY',len(approved),'unavailable',missed_pictures,'selected',best[1])
 return read(best[4])[16:]
