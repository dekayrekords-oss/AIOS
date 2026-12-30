//! Selected-object interchange for the optional drawing session.
use super::*;
use alloc::string::String;

const PREFIX:&str="P1\n64 32\n";
pub(super) enum Choice { None, Waiting, Create(Grant,String), Discard }
pub(super) struct Document {
    sample:[u64;32],
    name:Option<String>,
    pub(super) choice:Choice,
}
impl Document {
    pub(super) fn empty()->Self{Self{sample:[0;32],name:None,choice:Choice::None}}
    fn saved(name:String,sample:[u64;32])->Self{Self{sample,name:Some(name),choice:Choice::None}}
    pub(super) fn dirty(&self,cells:&[u64;32])->bool{self.sample!=*cells}
    pub(super) fn choosing(&self)->bool{!matches!(self.choice,Choice::None)}
    pub(super) fn cancel(&mut self){self.choice=Choice::None;}
    pub(super) fn caption(&self)->&str{self.name.as_deref().unwrap_or("Untitled")}
    pub(super) fn draw(&self,s:&mut Surface<'_>,cells:&[u64;32]) {
        let dirty=self.dirty(cells);
        let state=if dirty{"Unsaved"}else if self.name.is_some(){"Saved"}else{"New"};
        text(s,14,24,500,&format!("CANVAS   /   {}   /   {state}",self.caption()),if dirty{AMBER}else{INK});
        match &self.choice{
            Choice::None=>{
                text(s,14,340,502,"Arrows and Space to mark     Ctrl S to save a new PBM",SOFT);
                text(s,14,362,502,"64 x 32 pixels   /   one bit per pixel",MINT);
            }
            Choice::Waiting=>text(s,14,348,502,"Choose a new .pbm name. Esc cancels.",AMBER),
            choice=>{
                let (label,detail)=match choice{
                    Choice::Create(_,name)=>("Create a new file?",name.as_str()),
                    _=>("Discard changes?","Unsaved marks will be lost."),
                };
                band(s,18,114,500,142,SIDE);
                band(s,18,114,4,142,AMBER);
                text(s,42,138,450,label,AMBER);
                text(s,42,177,450,detail,INK);
                text(s,42,219,450,"Esc   Keep drawing        Ctrl Enter   Confirm",SOFT);
            }
        }
    }
}
fn legal(name:&str)->Answer<()> {
    let base=name.strip_suffix(".pbm").ok_or(Issue::Text)?;
    if name.len()>28 || !base.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        || !base.bytes().all(|b|b.is_ascii_alphanumeric() || b==b'-' || b==b'_') {
        return Err(Issue::Text.into());
    }
    Ok(())
}
fn plain(bits:&[u64;32])->String{
    let mut doc=String::with_capacity(PREFIX.len()+32*65);
    doc.push_str(PREFIX);
    for row in bits {
        for x in 0..64 {doc.push(if row&(1u64<<x)!=0{'1'}else{'0'});}
        doc.push('\n');
    }
    doc
}
pub(super) fn decode(name:&str,bytes:&[u8])->Answer<Sketch>{
    legal(name)?;
    let data=bytes.strip_prefix(PREFIX.as_bytes()).ok_or(Issue::Text)?;
    if data.len()!=32*65{return Err(Issue::Text.into());}
    let mut pad=Sketch::fresh();
    for (y,row) in data.chunks_exact(65).enumerate(){
        if row[64]!=b'\n'{return Err(Issue::Text.into());}
        for (x,&b) in row[..64].iter().enumerate(){
            match b{b'0'=>{},b'1'=>pad.pixels[y]|=1u64<<x,_=>return Err(Issue::Text.into())}
        }
    }
    pad.doc=Document::saved(String::from(name),pad.pixels);
    Ok(pad)
}
impl Desk {
    /// Enable before opening Canvas. A running scratch session cannot change policy.
    pub fn enable_drawings(&mut self,h:&impl Cabinet)->Answer<()>{
        self.owner(h)?;
        if self.down || self.modal() || self.entry(App::Canvas).is_ok(){return Err(Fault::Busy);}
        self.drawings=true;
        Ok(())
    }
    pub fn drawing_name(&self)->Option<&str>{
        if self.drawings{self.canvas.doc.name.as_deref()}else{None}
    }
    pub(super) fn drawing_pick(&mut self,h:&mut impl Cabinet,grant:Option<Grant>)->Answer<()>{
        if !matches!(self.canvas.doc.choice,Choice::Waiting) || self.down ||
            self.focus()!=Some(App::Canvas){return Err(Fault::Conflict);}
        self.painted=false;
        self.canvas.doc.cancel();
        let g=grant.ok_or(Issue::Cancelled)?;
        let name=h.drawing_target(g)?;
        legal(&name)?;
        self.canvas.doc.choice=Choice::Create(g,name);
        Ok(())
    }
    pub(super) fn drawing_confirm(&mut self,h:&mut impl Cabinet,k:u16,m:u8)->Answer<Effect>{
        if (k,m)==(27,0) {
            self.canvas.doc.cancel();
            self.painted=false;
            return Ok(Effect::Keep);
        }
        if (k,m)!=(13,CTRL) || !self.painted || self.focus()!=Some(App::Canvas) ||
            matches!(self.canvas.doc.choice,Choice::Waiting|Choice::None){
            return Err(Fault::Busy);
        }
        self.painted=false;
        match core::mem::replace(&mut self.canvas.doc.choice,Choice::None){
            Choice::Discard=>self.retire(App::Canvas),
            Choice::Create(g,name)=>{
                if h.drawing_target(g)?!=name{return Err(Fault::Conflict);}
                let body=plain(&self.canvas.pixels);
                let result=h.store(g,Destination::Create,&body)?;
                if result.name!=name || result.revision.bytes!=body.len(){
                    return Err(Issue::Uncertain.into());
                }
                self.canvas.doc=Document::saved(name,self.canvas.pixels);
                Ok(Effect::Shell)
            }
            _=>Err(Fault::Conflict),
        }
    }
}
