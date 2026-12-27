"""Reproduce all decisions from the local synthetic fit record."""
from pathlib import Path
import json

assert __debug__
d=Path.cwd()
def verify_fit():
 raw=[json.loads(line) for line in (d/'development.jsonl').read_text().splitlines()]
 obs=[r[1:] for r in raw if r[0]=='obs']
 assert len(raw)==len(obs)+12 and 12<=len(obs)<=448*8
 for cl,good,votes in obs:
  assert type(cl)==int and 0<=cl<12 and type(good)==bool
  assert len(votes)==5 and 0<=votes[-1]<=votes[0]<=48*255 and votes==sorted(votes,reverse=True)
  assert all(type(x)==int for x in votes)
 tab={(r[1],r[2]):r[3:] for r in raw if r[0]=='config'}
 assert set(tab)=={(k,q) for k in (1,3,5) for q in range(4)}
 ranked=[]
 for (k,qnt),line in tab.items():
  minimum=[]
  correct=miss=wrong=0
  qualified=True
  for i in range(12):
   hits=sorted(sum(scores[:k]) for label,good,scores in obs if label==i and good)
   assert hits
   cut=max(1,hits[len(hits)*qnt//100])
   minimum.append(cut)
   accepted=sum(x>=cut for x in hits)
   if accepted*100<len(hits)*95:qualified=False
   correct+=accepted
   miss+=len(hits)-accepted
   wrong+=sum(sum(scores[:k])>=cut for label,good,scores in obs if label==i and not good)
  qualified&=correct*100>=(miss+correct)*98
  assert line[:-1]==[minimum,correct,miss,wrong,qualified]
  if qualified:ranked.append((wrong,miss,k,qnt))
 wrong,miss,k,qnt=min(ranked)
 for p,line in tab.items():assert line[-1] is (p==(k,qnt))
 model=(d/'paired.bin').read_bytes()
 assert len(model)==32+48*46+12*36*512 and model[:8]==b'PAIR01'+bytes([k,qnt])
 assert [int.from_bytes(model[i:i+2],'little') for i in range(8,32,2)]==tab[(k,qnt)][0]
 for t in range(48):
  offset=32+46*t
  assert max(model[offset:offset+30:2])<24
 return dict(views=k,quantile=qnt,development_wrong=wrong,misses=miss,bank=len(model),proposals=len(obs),eligible_configurations=len(ranked),thresholds=tab[(k,qnt)][0],retained=tab[(k,qnt)][1],impostor_proposals=sum(not r[1] for r in obs))

proof=verify_fit()
print("SELECTION_CHECKED", json.dumps(proof, sort_keys=True))
