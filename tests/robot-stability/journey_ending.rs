//! Check the exit card against explicit state and actual framebuffer words.
include!("journey_turns.rs");

const KEPT:&str="Saved files stay on this project volume.";
const RECOVER:&str="Saved files stay. Reopen Notes to recover your draft.";
const CLEAR:&str="No Canvas changes to discard.";
const LOST:&str="Unsaved Canvas changes will be lost.";

fn check_rows(ui:&Ui,notes:&str,drawing:&str,risk:bool,mounted:bool) {
    use aios_text_render::{PixelFormat,Surface};
    use desktop_apps::app_surface::{band,text,NIGHT,PANEL,INK,AMBER,MINT,SOFT};
    let mut words=vec![u32::MAX;W*H];
    {
        let mut s=Surface::new(&mut words,W,H,W,PixelFormat::GOP_BGR).unwrap();
        band(&mut s,246,202,628,286,PANEL);
        band(&mut s,282,330,556,48,NIGHT);
        band(&mut s,246,202,628,4,if risk{AMBER}else{MINT});
        assert!(notes.len()<=553/8 && drawing.len()<=521/8);
        text(&mut s,282,303,553,notes,SOFT);
        text(&mut s,298,350,521,drawing,if risk && mounted{AMBER}else{INK});
    }
    for (x,y,w,h) in [(246,202,628,4),(282,299,553,17),(282,332,556,44)]{
        for row in y..y+h{
            let offset=row*W+x;
            assert!(words[offset..offset+w]==ui.layer[offset..offset+w],"wrong message at row {row}");
        }
    }
}

fn preview(u:&mut Ui,d:&Disk,a:&str,b:&str,risk:bool){
    let before=(d.bytes(),d.io(),u.s.focus(),u.s.project_version(),u.s.inspect().marks());
    assert_eq!(u.ctrl(LEAVE),State::Question);
    check_rows(u,a,b,risk,true);
    assert_eq!(u.key(1),State::Ready);
    assert_eq!(before,(d.bytes(),d.io(),u.s.focus(),u.s.project_version(),u.s.inspect().marks()));
}
#[test]
fn card_follows_changes_behind_another_window(){
    let d=seeded_project();
    let mut u=Ui::start(&d);
    preview(&mut u,&d,KEPT,CLEAR,false);
    u.launch(3);
    preview(&mut u,&d,KEPT,CLEAR,false);
    u.key(57);
    preview(&mut u,&d,KEPT,LOST,true);
    u.send(&chord(56,50));
    assert_ne!(u.s.focus(),Some(App::Canvas));
    assert!(u.s.inspect().tile(App::Canvas).dirty);
    preview(&mut u,&d,KEPT,LOST,true);
    u.launch(2);u.key(30);
    assert!(u.s.inspect().editor().unwrap().saved_draft());
    preview(&mut u,&d,RECOVER,LOST,true);
    u.frame("after-cancel");
    u.launch(5);
    assert_eq!(u.ctrl(LEAVE),State::Question);
    check_rows(&u,RECOVER,LOST,true,true);
    u.frame("risk");
    assert_eq!(u.key(1),State::Ready);
    u.launch(3);u.key(57);
    assert!(!u.s.inspect().tile(App::Canvas).dirty);
    preview(&mut u,&d,RECOVER,CLEAR,false);
    u.launch(2);
    assert_eq!(u.ctrl(SAVE),State::Question);
    u.key(30);assert_eq!(u.allow(),State::Ready);
    preview(&mut u,&d,KEPT,CLEAR,false);
    u.quit();
    assert_eq!(read(&mut d.vault(),"a.txt"),b"a");
}

#[test]
fn card_compares_against_last_saved_drawing(){
    let d=seeded_project();
    let mut u=Ui::start(&d);
    u.launch(3);
    u.key(57);
    assert_eq!(u.ctrl(SAVE),State::Question);
    u.key(30);
    assert_eq!(u.allow(),State::Question);
    assert_eq!(u.allow(),State::Ready);
    preview(&mut u,&d,KEPT,CLEAR,false);
    u.key(57);
    assert_eq!(u.s.inspect().marks(),[0;32]);
    preview(&mut u,&d,KEPT,LOST,true);
    u.key(57);
    preview(&mut u,&d,KEPT,CLEAR,false);
    u.quit();
}
#[test]
fn volatile_session_still_warns(){
    let q=InputQueue::new();
    let s=Session::start(q.audit(),&HEAP_PIXELS).unwrap();
    let mut u=Ui{q,s,now:0,layer:Vec::new()};
    assert_eq!(u.send(&[]),State::Ready);
    u.launch(2);u.key(45);
    assert_eq!(u.ctrl(LEAVE),State::Question);
    check_rows(&u,"All files and drawings in session memory will be lost.",
        "This action clears the entire temporary workspace.",true,false);
    assert_eq!(u.key(1),State::Ready);
    assert_eq!(u.s.inspect().editor().unwrap().text(),"x");
    u.quit();
}
