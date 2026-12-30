//! Host service crate and an independently linked client test binary.
#![cfg_attr(not(test), no_std)]
extern crate alloc;
#[cfg(not(test))]
#[path = "../../kernel/src/desktop/wm.rs"]
pub mod wm;
#[cfg(not(test))]
#[path = "../../kernel/src/desktop/look.rs"]
pub mod look;
#[cfg(not(test))]
#[path = "../../kernel/src/desktop/client_windows.rs"]
pub mod clients;
#[cfg(not(test))]
#[path = "../../kernel/src/desktop/app_surface.rs"]
pub mod app_surface;
#[cfg(not(test))]
#[path = "../../kernel/src/desktop/files_client.rs"]
pub mod files_client;
#[cfg(not(test))]
#[path = "../../kernel/src/desktop/notes_client.rs"]
pub mod notes_client;

/// Preserve the kernel's exact occlusion check when the compositor is linked
/// as a library. This reports false on unavailable, hidden or busy surfaces.
#[cfg(all(not(test),target_os="uefi"))]
pub fn client_region_visible(window:wm::WinId,local:wm::Rect)->bool{
    wm::client_region_visible(window,local)
}

#[cfg(test)]
mod checks {
    use aios_text_render::PixelFormat;
    use aios_vfs::selected::*;
    use aios_vfs::selected::Source::DesktopSelection as Desktop;
    use desktop_apps::clients::{Principal,Server,MAX_BYTES};
    use desktop_apps::files_client::*;
    use desktop_apps::wm::{Rect,ScreenInfo,HEAP_PIXELS};
    use std::io::Write;

    const WIDTH:usize=920;
    const HEIGHT:usize=542;
    const MODE:PixelFormat=PixelFormat::GOP_BGR;

    struct Disk { svc:Broker, id:Channel }

    impl Disk {
        fn new(name:&str)->Self {
            let mut svc=Broker::new(9,name.as_bytes()).unwrap();
            let id=svc.bind(Subject{user:3,process:0x10003,service:2,epoch:1}).unwrap();
            Self {svc,id}
        }
        fn direct(&mut self,right:Right,name:&str)->Grant {
            let card=self.svc.present(Desktop,3,self.id,right,name.as_bytes(),name.len(),1000).unwrap();
            self.svc.approve(Desktop,3,&card).unwrap()
        }
        fn seed(&mut self,name:&str,data:&[u8])->Revision {
            let g=self.direct(Right::Create,name);
            self.svc.request(self.id).save(g,None,data,data.len(),false,||false).unwrap()
        }
        fn list(&mut self)->Grant { self.direct(Right::List,"") }
        fn place(&mut self,list:Grant)->Place<'_> {
            Place {service:self.svc.request(self.id),list}
        }
        fn confirm(&mut self,action:Intent)->Grant {
            let Intent::Choose{list,item,right,..}=action else {panic!("missing selection")};
            let card=self.svc.present_listed(Desktop,3,self.id,list,&item,right,777).unwrap();
            assert_eq!(card.selected,Some(item.revision));
            assert_eq!(card.leaf.as_ref(),Some(&item.name));
            self.svc.approve(Desktop,3,&card).unwrap()
        }
    }
    struct Desk { s:Server, p:Principal, files:Files }

    impl Desk {
        fn new()->Self {
            let mut s=Server::new(ScreenInfo::new(WIDTH,HEIGHT,MODE),&HEAP_PIXELS).unwrap();
            let p=s.grant(3,true,MAX_BYTES).unwrap();
            let files=Files::open(&mut s.endpoint(p).unwrap(),
                Rect::new(0,0,WIDTH as u32,HEIGHT as u32),MODE).unwrap();
            Self {s,p,files}
        }
        fn key(&mut self,ch:u8,places:&mut[Place<'_>])->Intent {
            self.s.key(ch.into(),true,0).unwrap();
            self.files.step(&mut self.s.endpoint(self.p).unwrap(),places).unwrap()
        }
        fn frame(&mut self,places:&mut[Place<'_>])->Vec<u32> {
            self.files.paint(&mut self.s.endpoint(self.p).unwrap(),places).unwrap();
            let mut image=Vec::new();
            self.s.present(|damage,words,_|{image.extend_from_slice(words);damage.pixels});
            assert_eq!(image.len(),WIDTH*HEIGHT);
            image
        }
    }

    #[test]
    fn independent_places_pages_sort_scroll_rename_by_identity() {
        let mut a=Disk::new("Work");
        let mut b=Disk::new("Work");
        for i in 0..128 {
            a.seed(&format!("Item-{i:03}"),&vec![i as u8;(i*13)%23]);
        }
        b.seed("Item-000",b"other volume");
        let (mut l,m)=(a.list(),b.list());
        let mut desk=Desk::new();
        let mut places=[a.place(l),b.place(m)];
        assert_eq!(desk.key(13,&mut places),Intent::None);
        assert_eq!(desk.files.entries().len(),128);
        desk.key(b'f',&mut places);
        assert_eq!(desk.files.selected().unwrap().name,"Item-015");
        desk.key(b'G',&mut places);
        let old=desk.files.selected().unwrap().clone();
        assert_eq!(old.name,"Item-127");
        for order in [Order::Size,Order::Largest,Order::Name] {
            desk.key(b's',&mut places);
            assert_eq!(desk.files.order(),order);
            assert_eq!(desk.files.selected(),Some(&old));
            for w in desk.files.entries().windows(2) {
                let (x,y)=(&w[0],&w[1]);
                if order==Order::Name || x.revision.bytes==y.revision.bytes {
                    assert!(x.name<y.name);
                } else { assert_eq!(x.revision.bytes<y.revision.bytes,order==Order::Size); }
            }
        }
        let _=desk.frame(&mut places);
        a.svc.rename(b"Item-127",b"changed").unwrap();
        assert_eq!(desk.key(b'w',&mut [a.place(l)]),Intent::None);
        assert!(desk.files.entries().is_empty());
        l=a.list();
        let mut places=[a.place(l),b.place(m)];
        desk.key(b'r',&mut places);
        let renamed=desk.files.selected().unwrap();
        assert_eq!(renamed.name,"changed");
        assert_ne!(renamed.revision,old.revision);
        assert!(renamed.revision.same_object(old.revision));
        desk.key(8,&mut places);
        desk.key(b'j',&mut places);
        desk.key(13,&mut places);
        assert_eq!(desk.files.place(),1);
        let selected=desk.files.selected().unwrap();
        assert_eq!(selected.name,"Item-000");
        assert!(!selected.revision.same_object(old.revision));
        println!("FILES_LIST places=2 entries=128 page_limit=16 preserved=rename");
    }

    #[test]
    fn read_only_and_inaccessible_location_never_issue_replace() {
        let mut d=Disk::new("Archive"); d.seed("a",b"saved"); d.svc.set_read_only(true);
        let g=d.list();
        let mut x=Desk::new();
        x.key(13,&mut[d.place(g)]);
        assert!(x.files.location().unwrap().read_only);
        assert_eq!(x.key(b'w',&mut[d.place(g)]),Intent::None);
        assert_eq!(x.files.notice(),Some(Notice::Problem(Fault::ReadOnly)));
        let item=x.files.selected().unwrap().clone();
        assert_eq!(d.svc.present_listed(Desktop,3,d.id,g,&item,Right::Replace,800),Err(Fault::ReadOnly));
        let pick=x.key(13,&mut[d.place(g)]);
        let read=d.confirm(pick);
        x.files.preview(&mut[d.place(g)],read).unwrap();
        assert!(d.svc.request(d.id).save(read,Some(item.revision),b"x",1,false,||false).is_err());
        let preview=x.frame(&mut[d.place(g)]);
        d.svc.detach();
        let unavailable=x.frame(&mut[d.place(g)]);
        assert_ne!(unavailable,preview);
        assert!(x.files.entries().is_empty());
        assert!(matches!(x.files.notice(),Some(Notice::Problem(_))));
        assert_eq!(x.key(b'w',&mut[d.place(g)]),Intent::None);
        assert!(d.svc.request(d.id).read(read,item.revision,32,||false).is_err());
    }

    #[test]
    fn reject_row_forgery_and_untrusted_chooser_sources() {
        let mut d=Disk::new("Work");
        d.seed("a",b"abc"); d.seed("b",b"abc");
        let list=d.list();
        let rows=d.svc.request(d.id).list(list,None,16,||false).unwrap().entries;
        let row=&rows[0];
        let sibling=&rows[1];
        for bad in ["../a","/a","b","a\0","x/y","\\","..","a\u{202e}"] {
            let mut forged=row.clone(); forged.name=bad.into();
            assert!(d.svc.present_listed(Desktop,3,d.id,list,&forged,Right::Replace,300).is_err());
        }
        let mut forged=row.clone(); forged.revision=sibling.revision;
        assert!(d.svc.present_listed(Desktop,3,d.id,list,&forged,Right::Read,300).is_err());
        for origin in [Source::Assistant,Source::ProcessText,Source::Forwarded] {
            assert!(d.svc.present_listed(origin,3,d.id,list,row,Right::Replace,300).is_err());
        }
        for (user,right,until) in [(4,Right::Read,300),(3,Right::List,300),
            (3,Right::Create,300),(3,Right::Replace,1001)] {
            assert!(d.svc.present_listed(Desktop,user,d.id,list,row,right,until).is_err());
        }
        let other=d.svc.bind(Subject{user:3,process:77,service:2,epoch:1}).unwrap();
        assert!(d.svc.present_listed(Desktop,3,other,list,row,Right::Read,300).is_err());
        let card=d.svc.present_listed(Desktop,3,d.id,list,row,Right::Replace,300).unwrap();
        d.svc.revoke(list).unwrap();
        assert_eq!(d.svc.approve(Desktop,3,&card),Err(Fault::Stale));
    }

    #[test]
    fn grant_lifetime_and_edit_decision_rechecked_at_use() {
        for mode in 0..7 {
            let mut d=Disk::new("Work");
            let rev=d.seed("document",b"original");
            let g=d.list();
            let mut x=Desk::new();
            x.key(13,&mut[d.place(g)]);
            let action=x.key(b'w',&mut[d.place(g)]);
            let edit=d.confirm(action);
            match mode {
                0=>{d.svc.revoke(g).unwrap();}
                1=>{d.seed("sibling",b"new");}
                2=>{d.svc.rename(b"document",b"elsewhere").unwrap();d.seed("document",b"decoy");}
                3=>d.svc.set_read_only(true),
                4=>d.svc.advance(777).unwrap(),
                5=>d.svc.exit(d.id),
                _=>{}
            }
            let result=d.svc.request(d.id).save(edit,Some(rev),b"new",3,false,||false);
            assert_eq!(result.is_ok(),mode==6);
            if mode!=5 {
                let name=if mode==2 {"elsewhere"}else{"document"};
                let read=d.direct(Right::Read,name);
                let current=d.list();
                let rows=d.svc.request(d.id).list(current,None,16,||false).unwrap().entries;
                let entry=rows.iter().find(|r|r.name==name).unwrap();
                let bytes=d.svc.request(d.id).read(read,entry.revision,2,||false).unwrap().bytes;
                let expected:&[u8]=if mode==6{b"new"}else{b"original"};
                assert_eq!(bytes,expected);
            }
        }
    }

    #[test]
    fn cancellation_preview_bounds_and_revocation() {
        let mut d=Disk::new("Lab");
        d.seed("0",b"bytes\0");
        d.seed("1",&[0xff]);
        d.seed("2",&vec![b'A';4096]);
        d.seed("3",&vec![b'B';4097]);
        for i in 4..28 {d.seed(&format!("aux{i}"),b"x");}
        let list=d.list();
        let mut x=Desk::new();
        let mut n=0;
        assert_eq!(x.files.visit(&mut[d.place(list)],0,||{n+=1;n==23}),Err(Fault::Cancelled));
        assert!(x.files.entries().is_empty());
        x.key(13,&mut[d.place(list)]);
        for i in 0..4 {
            let action=x.key(13,&mut[d.place(list)]);
            let read=d.confirm(action);
            let response=x.files.preview(&mut[d.place(list)],read);
            match i {
                0|1=>assert_eq!(x.files.notice(),Some(Notice::Binary)),
                2=>{
                    response.unwrap();
                    let first=x.frame(&mut[d.place(list)]);
                    d.svc.revoke(read).unwrap();
                    let next=x.frame(&mut[d.place(list)]);
                    assert_ne!(first,next);
                    assert_eq!(x.files.notice(),Some(Notice::Problem(Fault::Stale)));
                }
                _=>assert_eq!(x.files.notice(),Some(Notice::TooLarge)),
            }
            x.key(b'j',&mut[d.place(list)]);
        }
        d.svc.advance(1000).unwrap();
        assert_eq!(x.files.visit(&mut[d.place(list)],0,||false),Err(Fault::Stale));
        assert!(x.files.entries().is_empty());
    }

    #[test]
    fn background_overflow_held_and_close() {
        let mut d=Disk::new("Work");
        d.seed("First",b"");
        d.seed("Last",b"");
        let g=d.list();
        let mut x=Desk::new();
        let mut places=[d.place(g)];
        x.key(13,&mut places);
        let w=x.files.receipt().window;
        x.s.pointer(w,200,106,1).unwrap();
        x.files.step(&mut x.s.endpoint(x.p).unwrap(),&mut places).unwrap();
        assert_eq!(x.files.selected().unwrap().name,"Last");
        x.s.pointer(w,200,79,1).unwrap();
        x.files.step(&mut x.s.endpoint(x.p).unwrap(),&mut places).unwrap();
        assert_eq!(x.files.selected().unwrap().name,"Last");
        for _ in 0..36 {x.s.key(13,true,0).unwrap();}
        assert_eq!(x.files.step(&mut x.s.endpoint(x.p).unwrap(),&mut places).unwrap(),Intent::None);
        assert_eq!(x.files.notice(),Some(Notice::LostInput));
        x.s.key(13,true,0).unwrap();
        let mut y=Files::open(&mut x.s.endpoint(x.p).unwrap(),Rect::new(10,4,482,222),MODE).unwrap();
        assert_eq!(x.files.step(&mut x.s.endpoint(x.p).unwrap(),&mut places).unwrap(),Intent::None);
        x.s.key(13,true,0).unwrap();
        assert_eq!(x.files.step(&mut x.s.endpoint(x.p).unwrap(),&mut places).unwrap(),Intent::None);
        y.step(&mut x.s.endpoint(x.p).unwrap(),&mut places).unwrap();
        assert_eq!(y.entries().len(),2);
        y.close(&mut x.s.endpoint(x.p).unwrap()).unwrap();
        assert_eq!(x.files.step(&mut x.s.endpoint(x.p).unwrap(),&mut places).unwrap(),Intent::None);
        x.s.request_close(w).unwrap();
        assert_eq!(x.files.step(&mut x.s.endpoint(x.p).unwrap(),&mut places).unwrap(),Intent::Close);
        x.files.close(&mut x.s.endpoint(x.p).unwrap()).unwrap();
        assert_eq!(x.s.used(x.p),Ok(0));
    }

    #[test]
    fn remount_empty_and_new_grant_never_retarget_a_selection() {
        let mut d=Disk::new("Work");
        let mut x=Desk::new();
        let mut g=d.list();
        x.key(13,&mut[d.place(g)]);
        assert_eq!(x.files.notice(),Some(Notice::Empty));
        assert_eq!(x.key(b'w',&mut[d.place(g)]),Intent::None);
        let old=d.seed("file",b"v1");
        g=d.list();
        x.files.visit(&mut[d.place(g)],0,||false).unwrap();
        assert_eq!(x.files.selected().unwrap().revision,old);
        let mut other=Disk::new("Work");
        let new=other.seed("file",b"v2");
        assert!(!old.same_object(new));
        let h=other.list();
        assert_eq!(x.key(b'w',&mut[other.place(h)]),Intent::None);
        x.key(b'r',&mut[other.place(h)]);
        assert!(x.files.selected().is_none());
        assert_eq!(x.key(b'w',&mut[other.place(h)]),Intent::None);
        x.key(b'j',&mut[other.place(h)]);
        assert_eq!(x.files.selected().unwrap().revision,new);
    }

    fn frame(name:&str,body:Vec<u32>) {
        let path=std::path::Path::new(env!("CARGO_TARGET_DIR")).join(format!("files-{name}.bgrx"));
        let mut file=std::io::BufWriter::new(std::fs::File::create_new(path).unwrap());
        for px in body {file.write_all(&px.to_le_bytes()).unwrap();}
        file.flush().unwrap();
    }

    #[test]
    fn visible_synthetic_files_and_preview() {
        let mut a=Disk::new("Projects");
        for (leaf,text) in [
            ("Camera layout.txt","Left and right views use a shared timestamp."),
            ("Control loop.txt","CONTROL LOOP   /   WORKING NOTES\n\nPublish the newest camera frame.\nKeep control independent from inference.\nHold on stale input and report the gap.\n\nThese are simulated examples. No hardware is connected."),
            ("Frame index.csv","frame,sequence,received\n0,1,yes\n1,2,yes"),
            ("Input queue.txt","Wake after publishing the record."),
            ("Motion review.md","# Simulation notes"),
            ("Operator guide.txt","Open a project to review its files."),
            ("Replay schedule.txt","Checked and optimized profiles"),
            ("Vision labels.csv","label,count\nframe,3"),
        ] { a.seed(leaf,text.as_bytes()); }
        let mut b=Disk::new("Reference");
        b.seed("Read me.txt",b"For review only");
        b.svc.set_read_only(true);
        let (g,h)=(a.list(),b.list());
        let mut desk=Desk::new();
        let mut links=[a.place(g),b.place(h)];
        desk.key(13,&mut links);
        desk.key(b'j',&mut links);
        assert_eq!(desk.files.selected().unwrap().name,"Control loop.txt");
        let listing=desk.frame(&mut links);
        let action=desk.key(13,&mut links);
        let read=a.confirm(action);
        let mut links=[a.place(g),b.place(h)];
        desk.files.preview(&mut links,read).unwrap();
        let view=desk.frame(&mut links);
        assert_ne!(listing,view);
        desk.key(8,&mut links);
        assert_eq!(desk.frame(&mut links),listing);
        if cfg!(debug_assertions) {frame("listing",listing);frame("preview",view);}
        else {frame("listopt",listing);frame("viewopt",view);}
    }
}
