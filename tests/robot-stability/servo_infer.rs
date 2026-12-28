//! M1 proposal only. The bound and any veto always belong to the rail.
use crate::slide_control::{Advice,Model};
use m1_infer::{features,forward,track_offset,PlantView,HIDDEN,IN_DIM,OUT_DIM};

pub struct Inference {
    brake: Model,
    hidden: [i32;HIDDEN],
}
impl Inference {
    pub fn new() -> Self { Self { brake: Model::new(), hidden:[0;HIDDEN] } }
    pub fn propose(&mut self, seq:u64, state:(u64,u64,u64,i64)) -> (Advice,[i32;OUT_DIM]) {
        let (tick,sensed,position,speed) = state;
        let pos_mm = ((position+500)/1000) as i64;
        let view = PlantView{tick,pos_mm,vel_mm_s:speed,obs_dist_mm:500-pos_mm};
        let mut input = [0;IN_DIM];
        let mut y = [0;OUT_DIM];
        features(view,&mut input);
        forward(&input,&mut self.hidden,&mut y);
        // A network vote can only increase the inward correction. Never
        // undo the braking envelope, extend its lease or cross the midline.
        let baseline = self.brake.infer(tick,position,speed);
        let extra = track_offset(y[0]).unsigned_abs() as i64;
        let offset = (250_000 - position as i64).signum() * baseline.abs().max(extra);
        (Advice{seq,tick,sensed,finished:0,offset},y)
    }
}
