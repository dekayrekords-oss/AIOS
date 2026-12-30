//! A synthetic rehearsal. Reopen the same sector vector with a fresh Session.
//! The runner checks the full set of earlier volume tests from the include.
include!("volume_turns.rs");

struct Trail {
    ui:Ui,
    dir:String,
    steps:Vec<String>,
}
impl Trail {
    fn begin(d:&Disk,tag:&str)->Self{
        let mut out=Self{ui:Ui::start(d),dir:tag.to_owned(),steps:Vec::new()};
        assert_eq!(out.ui.s.focus(),None);
        out.mark("home",State::Ready);
        out
    }
    fn mark(&mut self,action:&str,state:State){
        assert_eq!(self.ui.s.state(),state);
        let i=self.steps.len();
        let name=format!("{}-{i:02}",self.dir);
        let version=self.ui.s.project_version().unwrap();
        if state!=State::Exited{self.ui.frame(&name)}
        self.steps.push(format!("{name} {action} {state:?} {version}"));
    }
    fn key(&mut self,key:u8,name:&str,state:State){
        assert_eq!(self.ui.key(key),state,"{name}");
        self.mark(name,state);
    }
    fn alt(&mut self,num:u8,app:App){
        assert_eq!(self.ui.launch(num),State::Ready);
        assert_eq!(self.ui.s.focus(),Some(app));
        self.mark(&format!("alt+{num}"),State::Ready);
    }
    fn ctrl(&mut self,key:u8,name:&str,state:State){
        let got=if key==OPEN{self.ui.allow()}else{self.ui.ctrl(key)};
        assert_eq!(got,state,"{name}");
        self.mark(&format!("ctrl+{name}"),state);
    }
    fn pointer(&mut self,v:E){
        self.ui.q.push(v);
        assert_eq!(self.ui.send(&[]),State::Ready);
    }
    fn enter_notes(&mut self){
        for _ in 0..8 {self.pointer(E::PointerMove{dx:72,dy:48});}
        self.mark("move",State::Ready);
        for pressed in [true,false]{
            self.pointer(E::Button{button:aios_ps2kbd::MouseButton::Left,pressed});
            self.mark(if pressed{"down"}else{"up"},State::Ready);
        }
        assert_eq!(self.ui.s.focus(),Some(App::Notes));
    }
    fn open(&mut self,name:&str){
        self.alt(1,App::Files);
        self.key(19,"r",State::Ready);
        // Refresh retains the selected object. Start a search at row zero.
        if name=="a.pbm"{
            assert_eq!(self.ui.s.inspect().files().unwrap().selected().unwrap().name,"m.txt");
        }
        self.key(34,"g",State::Ready);
        assert_eq!(self.ui.s.inspect().files().unwrap().selected().unwrap().name,"a.pbm");
        for _ in 0..8{
            if self.ui.s.inspect().files().unwrap().selected().unwrap().name==name{break;}
            self.key(36,"j",State::Ready);
        }
        assert_eq!(self.ui.s.inspect().files().unwrap().selected().unwrap().name,name);
        self.key(OPEN,"ret",State::Question);
        self.ctrl(OPEN,"ret",State::Ready);
    }
    fn leave(mut self){
        self.ctrl(LEAVE,"q",State::Question);
        self.ctrl(OPEN,"ret",State::Exited);
        assert_eq!(self.ui.attempt(&[],W*H),Err(Stop::Ended));
        output(&format!("{}-sequence",self.dir),self.steps.join("\n").as_bytes());
    }
}

fn seeded_project()->Disk{
    let d=Disk::seed(USER);
    let mut x=Ui::start(&d);
    x.edit();
    assert_eq!(x.ctrl(SAVE),State::Question);
    assert_eq!(x.allow(),State::Ready);
    assert_eq!(x.s.project_version(),Some(3));
    x.quit();
    d
}
fn verify_originals(v:&mut Vault){
    assert_eq!(read(v,DOC),b"hi");
    assert_eq!(read(v,SECOND),OTHER);
    assert_eq!(read(v,"m.txt"),b"meow");
    let bytes=read(v,"a.pbm");
    assert_eq!(bytes.len(),2089);
    assert_eq!(bytes.iter().filter(|c|**c==b'1').count(),2);
}
#[test]
fn two_operators_same_media(){
    use State::{Question,Ready};
    let d=seeded_project();
    output("seed",&d.bytes());
    let mut a=Trail::begin(&d,"first");
    a.enter_notes();
    for (k,letter) in [(50,"m"),(18,"e"),(24,"o"),(17,"w")]{a.key(k,letter,Ready);}
    let note=a.ui.s.inspect().editor().unwrap();
    assert!(note.dirty() && note.saved_draft());
    assert_eq!(note.text(),"meow");
    let pending=d.bytes();
    a.ctrl(SAVE,"s",Question);
    a.key(50,"m",Question);
    a.key(1,"esc",Ready);
    assert_eq!(pending,d.bytes());
    a.ctrl(SAVE,"s",Question);
    a.key(50,"m",Question);
    a.ctrl(OPEN,"ret",Ready);
    assert!(!a.ui.s.inspect().editor().unwrap().dirty());
    assert_eq!(a.ui.s.project_version(),Some(8));
    a.alt(3,App::Canvas);
    a.key(57,"spc",Ready);
    let marks=a.ui.s.inspect().marks();
    assert_ne!(marks,[0;32]);
    a.ctrl(SAVE,"s",Question);
    a.key(30,"a",Question);
    a.ctrl(OPEN,"ret",Question);
    assert_eq!(a.ui.s.project_version(),Some(8));
    a.ctrl(OPEN,"ret",Ready);
    assert_eq!(a.ui.s.project_version(),Some(9));
    let saved=d.bytes();
    a.alt(5,App::Settings);
    a.key(OPEN,"ret",Ready);
    assert!(!a.ui.s.inspect().local());
    assert!(a.ui.s.inspect().metrics().is_none());
    assert_eq!(saved,d.bytes());
    a.alt(2,App::Notes);
    a.key(45,"x",Ready);
    assert_eq!(a.ui.s.inspect().editor().unwrap().text(),"meowx");
    assert_eq!(a.ui.s.project_version(),Some(10));
    let before=d.bytes();
    a.leave();
    assert_eq!(before,d.bytes());
    output("first-disk",&before);
    let mut v=d.vault();
    verify_originals(&mut v);
    assert_eq!(v.draft().unwrap().1.as_deref(),Some(b"meowx".as_slice()));
    drop(v);
    let mut b=Trail::begin(&d,"second");
    assert_eq!(b.ui.s.project_version(),Some(10));
    b.alt(2,App::Notes);
    let recovered=b.ui.s.inspect().editor().unwrap();
    assert!(recovered.dirty() && recovered.file().is_none() && recovered.saved_draft());
    assert_eq!(recovered.text(),"meowx");
    b.ctrl(SAVE,"s",Question);
    b.key(48,"b",Question);
    assert_eq!(before,d.bytes());
    b.ctrl(OPEN,"ret",Ready);
    assert_eq!(b.ui.s.project_version(),Some(11));
    let final_bytes=d.bytes();
    b.ctrl(17,"w",Ready);
    assert_ne!(b.ui.s.focus(),Some(App::Notes));
    b.open("m.txt");
    assert_eq!(b.ui.s.focus(),Some(App::Notes));
    let reopened=b.ui.s.inspect().editor().unwrap();
    assert_eq!(reopened.text(),"meow");
    assert!(!reopened.dirty());
    b.open("a.pbm");
    assert_eq!(b.ui.s.focus(),Some(App::Canvas));
    assert_eq!(b.ui.s.inspect().marks(),marks);
    b.leave();
    assert_eq!(final_bytes,d.bytes());
    output("second-disk",&final_bytes);
    let mut v=d.vault();
    verify_originals(&mut v);
    assert_eq!(read(&mut v,"b.txt"),b"meowx");
    assert!(v.draft().unwrap().1.is_none());
}
