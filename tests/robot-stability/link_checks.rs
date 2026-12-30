use local_link::*;
fn up()->Link{
    let mut l=Link::offline();
    assert_eq!(l.address(&offer(),true),Ok([192,0,2,20]));
    l.time(Some(NOW)).unwrap();
    l
}
fn selected()->(Link,Permit){
    let mut l=up();
    let p=l.authorize(12,true).unwrap();
    (l,p)
}
fn ask(l:&mut Link,p:&Permit)->Ticket{l.session(p,12).unwrap().get(HOST,443,PATH,40).unwrap()}
fn reply(l:&mut Link,p:&Permit,t:&Ticket)->R<Option<[u8;5]>>{l.session(p,12).unwrap().receive(t)}

#[test]
fn only_a_complete_bound_offer_plus_supervisor_ack_can_activate(){
    let mut l=Link::offline();
    let mut pkt=offer();
    assert!(matches!(l.authorize(12,true),Err(Fault::Link)));
    assert_eq!(l.address(&pkt,false),Err(Fault::Address));
    for i in 0..pkt.len(){
        assert_eq!(l.address(&pkt[..i],true),Err(Fault::Address));
        pkt[i]^=1;assert_eq!(l.address(&pkt,true),Err(Fault::Address));pkt[i]^=1;
    }
    assert_eq!(l.address(&[0;MTU+1],true),Err(Fault::Address));
    assert_eq!(l.counts(),(0,0,0,0));
    l.address(&pkt,true).unwrap();
    assert!(matches!(l.authorize(12,true),Err(Fault::Clock)));
    l.time(Some(NOW)).unwrap();
    let p=l.authorize(12,true).unwrap();
    let _i=ask(&mut l,&p);
    assert_eq!(l.tick(60000),Err(Fault::Link));assert_eq!(l.counts(),(0,0,0,0));
    assert_eq!(l.address(&pkt,true),Ok([192,0,2,20]));
    l.time(Some(NOW)).unwrap();
    assert!(matches!(l.session(&p,12),Err(Fault::Denied)));
    println!("ADDR_CHECK bytes={} changed={} incomplete={} ack_denied=1",pkt.len(),pkt.len(),pkt.len());
}
#[test]
fn memory_tls_real_chain_hostname_date_and_redirect(){
    for (peer,expected) in [
        (Peer::Good,Ok(Some(*b"ready"))),(Peer::UnknownRoot,Err(Fault::Untrusted)),
        (Peer::Expired,Err(Fault::Expired)),(Peer::Future,Err(Fault::NotYetValid)),
        (Peer::WrongName,Err(Fault::Name)),(Peer::Redirect,Err(Fault::Redirect))
    ]{
        let (mut l,p)=selected();
        let t=ask(&mut l,&p);
        assert_eq!(reply(&mut l,&p,&t),Ok(None));
        l.poll(PEER,peer,false).unwrap();
        let got=reply(&mut l,&p,&t);
        assert_eq!(got,expected);
        assert_eq!(reply(&mut l,&p,&t),Err(Fault::Stale));
        assert_eq!(l.counts(),(0,0,1,1));
        println!("LINK_HTTPS peer={peer:?} verdict={}",match got{Ok(_)=>"Ready".to_string(),Err(e)=>format!("{e:?}")});
    }
}
#[test]
fn policy_precedes_lookup_and_answer_precedes_connection(){
    let mut l=up();
    assert!(matches!(l.authorize(12,false),Err(Fault::Denied)));
    assert!(matches!(l.authorize(0,true),Err(Fault::Denied)));
    let p=l.authorize(12,true).unwrap();
    assert!(matches!(l.session(&p,13),Err(Fault::Denied)));
    {
        let mut c=l.session(&p,12).unwrap();
        for host in ["","desk.test.","other.test","DESK.test","192.0.2.7"]{
            assert_eq!(c.get(host,443,PATH,10).unwrap_err(),Fault::Denied);
        }
        assert_eq!(c.get(HOST,80,PATH,10).unwrap_err(),Fault::Denied);
        assert_eq!(c.get(HOST,443,b"/another",10).unwrap_err(),Fault::Denied);
        assert_eq!(c.get(HOST,443,&[0;129],10).unwrap_err(),Fault::Size);
        assert_eq!(c.get(&"x".repeat(254),443,PATH,10).unwrap_err(),Fault::Size);
    }
    assert_eq!(l.counts(),(0,0,0,0));
    for ip in [[0;4],[192,0,2,8],[192,0,2,20],[255;4]]{
        let t=ask(&mut l,&p);
        l.poll(ip,Peer::Good,false).unwrap();
        assert_eq!(reply(&mut l,&p,&t),Err(Fault::Dns));
    }
    assert_eq!(l.counts(),(0,0,4,0));
}
#[test]
fn both_credits_are_bounded_and_client_memory_is_copied(){
    let (mut l,p)=selected();
    let mut route=PATH.to_vec();
    let t=l.session(&p,12).unwrap().get(HOST,443,&route,40).unwrap();
    route.fill(b'?');
    let y=ask(&mut l,&p);
    assert_eq!(l.counts(),(TX,2,0,0));
    assert_eq!(l.session(&p,12).unwrap().get(HOST,443,PATH,1).unwrap_err(),Fault::Full);
    l.poll(PEER,Peer::Good,false).unwrap();
    l.poll(PEER,Peer::Good,true).unwrap();
    let _z=ask(&mut l,&p);let _a=ask(&mut l,&p);
    l.poll(PEER,Peer::Good,true).unwrap();l.poll(PEER,Peer::Good,true).unwrap();
    assert_eq!(l.counts(),(0,RX,1,1));
    assert_eq!(l.session(&p,12).unwrap().get(HOST,443,PATH,1).unwrap_err(),Fault::Full);
    assert_eq!(reply(&mut l,&p,&t),Ok(Some(*b"ready")));
    let _again=ask(&mut l,&p);
    assert_eq!(reply(&mut l,&p,&y),Err(Fault::Interrupted));
    l.revoke();assert_eq!(l.counts(),(0,0,1,1));
}
#[test]
fn stale_service_owner_and_generation_fail_on_reuse(){
    let (mut a,p)=selected();let (mut b,q)=selected();
    let t=ask(&mut a,&p);let u=ask(&mut b,&q);
    assert!(matches!(b.session(&p,12),Err(Fault::Denied)));
    assert_eq!(reply(&mut b,&q,&t),Err(Fault::Stale));
    assert_eq!(a.session(&p,12).unwrap().cancel(&u),Err(Fault::Stale));
    a.revoke();
    a.poll(PEER,Peer::Good,false).unwrap();assert_eq!(a.counts(),(0,0,0,0));
    assert!(matches!(a.session(&p,12),Err(Fault::Denied)));
    let p=a.authorize(12,true).unwrap();
    let fresh=ask(&mut a,&p);
    assert_eq!(reply(&mut a,&p,&t),Err(Fault::Stale));
    a.session(&p,12).unwrap().cancel(&fresh).unwrap();
    let replacement=ask(&mut a,&p);
    assert_eq!(reply(&mut a,&p,&fresh),Err(Fault::Stale));
    assert_eq!(reply(&mut a,&p,&replacement),Ok(None));
    a.poll(PEER,Peer::Good,false).unwrap();
    a.unplug();
    assert!(matches!(a.session(&p,12),Err(Fault::Link)));
    assert_eq!(a.counts(),(0,0,1,1));
}
#[test]
fn interrupted_expired_or_untrusted_clock_keeps_no_reply(){
    let (mut l,p)=selected();
    for ttl in [0,5001,u64::MAX]{assert_eq!(l.session(&p,12).unwrap().get(HOST,443,PATH,ttl).unwrap_err(),Fault::Timeout);}
    let t=ask(&mut l,&p);let u=ask(&mut l,&p);
    l.poll(PEER,Peer::Good,true).unwrap();l.tick(39).unwrap();
    assert_eq!(reply(&mut l,&p,&t),Err(Fault::Interrupted));
    assert_eq!(reply(&mut l,&p,&u),Ok(None));
    l.tick(40).unwrap();assert_eq!(reply(&mut l,&p,&u),Err(Fault::Timeout));
    l.poll(PEER,Peer::Good,false).unwrap();assert_eq!(l.counts(),(0,0,0,0));
    let v=ask(&mut l,&p);l.poll(PEER,Peer::Good,false).unwrap();
    l.tick(80).unwrap();assert_eq!(reply(&mut l,&p,&v),Err(Fault::Timeout));
    let _z=ask(&mut l,&p);
    assert_eq!(l.time(None),Err(Fault::Clock));
    l.time(Some(NOW)).unwrap();
    assert!(matches!(l.session(&p,12),Err(Fault::Denied)));
    assert_eq!(l.time(Some(NOW-1)),Err(Fault::Clock));
    assert_eq!(l.tick(79),Err(Fault::Clock));
    assert_eq!(l.counts(),(0,0,1,1));
}
#[test]
fn repeated_cancel_and_reset_never_deliver_old_data(){
    let mut l=up();
    let mut prev=None;
    for i in 0..4096{
        let p=l.authorize(12,true).unwrap();
        let t=ask(&mut l,&p);
        if let Some(old)=prev{assert_eq!(reply(&mut l,&p,&old),Err(Fault::Stale));}
        if i%2==0 {l.poll(PEER,Peer::Good,true).unwrap();}
        if i%3==0 {l.session(&p,12).unwrap().cancel(&t).unwrap();}
        prev=Some(t);l.revoke();
        assert_eq!(l.counts(),(0,0,0,0));
    }
    println!("LINK_RESET cycles=4096 traffic=0");
}
