//! Offline host contract. Trusted supervisor owns Link. Apps get only Client.
use std::sync::Arc;
use net_helpers::{dhcp_build_discover,dhcp_parse_offer,dns_build_query,dns_parse_response};
pub const HOST:&str="desk.test";
pub const PEER:[u8;4]=[192,0,2,7];
pub const NOW:i64=1_767_225_600;
pub const PATH:&[u8]=b"/status";
pub const RX:usize=4;
pub const TX:usize=2;
const ADDRESS:[u8;4]=[192,0,2,20];
const ROUTER:[u8;4]=[192,0,2,1];
const MAC:[u8;6]=[2,0,0,0,0,7];
const XID:u32=0x494c45;
const LIFETIME:u64=60_000;
const MAX_TTL:u64=5_000;
pub const MTU:usize=1500;
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub enum Fault {Denied,Link,Clock,Address,Dns,Timeout,Interrupted,Stale,Full,
                 Expired,NotYetValid,Name,Untrusted,Redirect,Transport,Size}
pub type Reply=Result<[u8;5],Fault>;
pub type R<T>=Result<T,Fault>;
#[repr(u32)]
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Peer{Good,Expired,WrongName,UnknownRoot,Redirect,Future}
extern "C"{fn memory_https(peer:u32,when:i64,out:*mut u8,n:usize)->i32;}
fn exchange(peer:Peer,clock:i64)->Reply{
    let mut buf=[0;5];
    // The compiled fixture accepts one 5-byte result and retains no pointers.
    let code=unsafe{memory_https(peer as u32,clock,buf.as_mut_ptr(),buf.len())};
    match code{
        1 if &buf==b"ready"=>Ok(buf), 2=>Err(Fault::Expired), 3=>Err(Fault::Name),
        4=>Err(Fault::Untrusted), 5=>Err(Fault::Redirect), 7=>Err(Fault::NotYetValid),
        _=>Err(Fault::Transport)
    }
}
pub fn offer()->Vec<u8>{
    let mut pkt=vec![0;240];
    pkt[..4].copy_from_slice(&[2,1,6,0]);
    pkt[4..8].copy_from_slice(&XID.to_be_bytes());
    pkt[16..20].copy_from_slice(&ADDRESS);
    pkt[20..24].copy_from_slice(&ROUTER);
    pkt[28..34].copy_from_slice(&MAC);
    pkt[236..240].copy_from_slice(&[99,130,83,99]);
    pkt.extend_from_slice(&[53,1,2,1,4,255,255,255,0,3,4,192,0,2,1,6,4,192,0,2,53,51,4,0,0,0,60,255]);
    pkt
}
fn response(id:u16,addr:[u8;4])->Vec<u8>{
    let mut pkt=dns_build_query(HOST,id);
    pkt[2..4].copy_from_slice(&[0x81,0x80]);
    pkt[7]=1;
    pkt.extend_from_slice(&[0xc0,12,0,1,0,1,0,0,0,5,0,4]);
    pkt.extend_from_slice(&addr);
    pkt
}

pub struct Permit{service:Arc<()>,owner:u64,epoch:u64}
#[derive(Debug)]
pub struct Ticket{service:Arc<()>,owner:u64,epoch:u64,id:u64,until:u64}
struct Request{id:u64,until:u64,route:[u8;7],out:Option<Reply>}
pub struct Link{
    identity:Arc<()>,owner:u64,epoch:u64,serial:u64,ms:u64,lease:u64,clock:Option<i64>,
    slots:[Option<Request>;RX],query_count:u32,session_count:u32,
}
pub struct Client<'a>{link:&'a mut Link,epoch:u64}
impl Link{
    pub fn offline()->Self{
        Self{identity:Arc::new(()),owner:0,epoch:1,serial:0,ms:0,lease:0,clock:None,
             slots:std::array::from_fn(|_|None),query_count:0,session_count:0}
    }
    pub fn address(&mut self,reply:&[u8],acked:bool)->R<[u8;4]>{
        self.unplug();
        let discover=dhcp_build_discover(&MAC,XID);
        if !acked || discover.len()>MTU || discover.get(4..8)!=Some(XID.to_be_bytes().as_slice()) ||
           discover.get(28..34)!=Some(&MAC[..]) || discover.get(240..243)!=Some(&[53,1,1][..]) ||
           reply.len()>MTU || reply!=offer().as_slice(){return Err(Fault::Address);}
        let ((ip,router,seconds),(mask,via,dns))=dhcp_parse_offer(reply).ok_or(Fault::Address)?;
        if ip.to_be_bytes()!=ADDRESS || router.to_be_bytes()!=ROUTER || seconds!=60 ||
           mask!=0xffff_ff00 || via!=router || dns.to_be_bytes()!=[192,0,2,53]{return Err(Fault::Address);}
        self.lease=self.ms.checked_add(LIFETIME).ok_or(Fault::Timeout)?;
        Ok(ip.to_be_bytes())
    }
    pub fn time(&mut self,stamp:Option<i64>)->R<()>{
        if stamp!=Some(NOW){self.clock=None;self.revoke();return Err(Fault::Clock);}
        self.clock=stamp;
        Ok(())
    }
    pub fn tick(&mut self,ms:u64)->R<()>{
        if ms<self.ms{self.unplug();return Err(Fault::Clock);}
        self.ms=ms;
        if ms>=self.lease{self.unplug();return Err(Fault::Link);}
        for slot in &mut self.slots{if slot.as_ref().is_some_and(|q|ms>=q.until){*slot=None;}}
        Ok(())
    }
    pub fn revoke(&mut self){
        self.owner=0;
        for v in &mut self.slots{*v=None;}
    }
    pub fn unplug(&mut self){self.revoke();self.lease=0;self.clock=None;}
    fn valid(&self)->R<()>{
        if self.ms>=self.lease{return Err(Fault::Link);}
        if self.clock!=Some(NOW){return Err(Fault::Clock);}
        Ok(())
    }
    // Single selected application. Only its trusted supervisor can mint rights.
    pub fn authorize(&mut self,owner:u64,user_consents:bool)->R<Permit>{
        self.valid()?;
        if !user_consents || owner==0 || self.owner!=0{return Err(Fault::Denied);}
        self.epoch=self.epoch.checked_add(1).ok_or(Fault::Stale)?;
        self.owner=owner;
        Ok(Permit{service:self.identity.clone(),owner,epoch:self.epoch})
    }
    pub fn session(&mut self,p:&Permit,principal:u64)->R<Client<'_>>{
        self.valid()?;
        if !Arc::ptr_eq(&self.identity,&p.service) || self.owner==0 || p.owner!=principal ||
           self.owner!=principal || self.epoch!=p.epoch{return Err(Fault::Denied);}
        Ok(Client{link:self,epoch:p.epoch})
    }
    pub fn counts(&self)->(usize,usize,u32,u32){
        let all=self.slots.iter().flatten().count();
        let tx=self.slots.iter().flatten().filter(|q|q.out.is_none()).count();
        (tx,all,self.query_count,self.session_count)
    }
    // Poll one owned message. Interrupt cancellation wins before DNS or TLS.
    pub fn poll(&mut self,resolve:[u8;4],peer:Peer,interrupt:bool)->R<()>{
        self.valid()?;
        let Some(i)=self.slots.iter().enumerate().filter_map(|(i,q)|{
            q.as_ref().filter(|r|r.out.is_none()).map(|r|(i,r.id))
        }).min_by_key(|(_,n)|*n).map(|(i,_)|i) else{return Ok(())};
        let req=self.slots[i].as_mut().ok_or(Fault::Stale)?;
        req.out=Some(if interrupt{Err(Fault::Interrupted)}else if req.route.as_slice()!=PATH{Err(Fault::Denied)}else{
            self.query_count=self.query_count.saturating_add(1);
            let id=(req.id as u16).wrapping_add(31);
            let answer=response(id,resolve);
            if answer.len()>MTU || answer!=response(id,PEER) ||
               dns_parse_response(&answer)!=Some(u32::from_be_bytes(PEER)){Err(Fault::Dns)}else{
                self.session_count=self.session_count.saturating_add(1);
                exchange(peer,self.clock.ok_or(Fault::Clock)?)
            }
        });
        Ok(())
    }
}
impl Client<'_>{
    pub fn get(&mut self,origin:&str,port:u16,path:&[u8],ttl:u64)->R<Ticket>{
        let l=&mut self.link;
        if origin.len()>253 || path.len()>128{return Err(Fault::Size);}
        if origin!=HOST || port!=443 || path!=PATH{return Err(Fault::Denied);}
        if ttl==0 || ttl>MAX_TTL{return Err(Fault::Timeout);}
        let until=l.ms.checked_add(ttl).filter(|t|*t<=l.lease).ok_or(Fault::Timeout)?;
        if l.counts().0>=TX{return Err(Fault::Full);}
        let free=l.slots.iter_mut().find(|s|s.is_none()).ok_or(Fault::Full)?;
        let id=l.serial.checked_add(1).ok_or(Fault::Stale)?;
        let route=path.try_into().map_err(|_|Fault::Size)?;
        *free=Some(Request{id,until,route,out:None});l.serial=id;
        Ok(Ticket{service:l.identity.clone(),owner:l.owner,epoch:self.epoch,id,until})
    }
    fn lookup(&self,t:&Ticket)->R<usize>{
        let l=&self.link;
        if !Arc::ptr_eq(&l.identity,&t.service) || t.owner!=l.owner || t.epoch!=self.epoch{return Err(Fault::Stale);}
        if l.ms>=t.until{return Err(Fault::Timeout);}
        l.slots.iter().position(|s|s.as_ref().is_some_and(|r|r.id==t.id)).ok_or(Fault::Stale)
    }
    pub fn cancel(&mut self,t:&Ticket)->R<()>{
        let i=self.lookup(t)?;
        self.link.slots[i]=None;
        Ok(())
    }
    pub fn receive(&mut self,t:&Ticket)->R<Option<[u8;5]>>{
        let i=self.lookup(t)?;
        let out=self.link.slots[i].as_ref().ok_or(Fault::Stale)?.out;
        if out.is_some(){self.link.slots[i]=None;}
        out.transpose()
    }
}
