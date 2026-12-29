//! Read camera provenance and classifier output without waiting. Only the
//! controller can write the journal. An expired or invalid sample holds.
use crate::{
    slide_control::Rail,
    vision_policy::Gate,
    vision_wire::{Camera, Entry, Journal, ResultPage},
};
use aios_bus::sys::Mapping;
use userlib::{SHM_PROT_READ, SHM_PROT_RW};
pub struct Maps {
    im: Mapping,
    found: Mapping,
    report: Mapping,
}
impl Maps {
    pub fn new([a, b, c]: [u64; 3]) -> Result<Self, isize> {
        Ok(Self {
            im: Mapping::map(a, SHM_PROT_READ).map_err(|_| 61isize)?,
            found: Mapping::map(b, SHM_PROT_READ).map_err(|_| 62isize)?,
            report: Mapping::map(c, SHM_PROT_RW).map_err(|_| 63isize)?,
        })
    }
    pub fn seal_startup(&self, row: &[u64; 7]) {
        // The journal grant stays mapped until this controller exits.
        let record = unsafe {
            crate::vision_wire::Startup::mapped(self.report.base() as usize, self.report.mapped_len())
        };
        if let Some(record) = record {
            let _ = record.seal(row);
        }
    }
    pub fn borrow(&self) -> Result<Input<'_>, isize> {
        // The grants keep all three normal-memory pages alive for this borrow.
        unsafe {
            Ok(Input {
                camera: Camera::mapped(self.im.base() as usize, self.im.mapped_len())
                    .ok_or(64isize)?,
                result: ResultPage::mapped(self.found.base() as usize, self.found.mapped_len())
                    .ok_or(65isize)?,
                journal: Journal::mapped(self.report.base() as usize, self.report.mapped_len())
                    .ok_or(66isize)?,
                gate: Gate::new(0),
                serial: 0,
            })
        }
    }
}
pub struct Input<'a> {
    camera: &'a Camera,
    result: &'a ResultPage,
    journal: &'a Journal,
    gate: Gate,
    serial: u64,
}
impl Input<'_> {
    // Only the pre-lease self-test uses a private camera and result.
    pub(super) fn loopback<'a>(
        camera: &'a Camera, result: &'a ResultPage, journal: &'a Journal, arm: u64,
    ) -> Input<'a> {
        Input { camera, result, journal, gate: Gate::new(arm), serial: 0 }
    }
    pub fn arm(&mut self, arm: u64) {
        self.gate = Gate::new(arm)
    }
    pub fn note_delay(&self, sample: &[u64; 7]) {
        self.journal.note_delay(sample);
    }
    pub fn observation(&self) -> Option<[u64; 12]> {
        self.result.read()
    }
    // A private empty gate and a private journal. The borrowed camera
    // and result are read-only and the caller supplies a no-frame sample.
    pub fn rehearsal<'a>(&'a self, journal: &'a Journal, t: u64) -> Input<'a> {
        Input { camera: self.camera, result: self.result, journal,
                gate: Gate::new(t), serial: 0 }
    }
    pub fn servo_state(&self) -> (u64,u64,u64) {
        (self.gate.latest().id.seq,self.gate.cap,self.gate.reason)
    }
    pub fn step(&mut self, raw: Option<[u64; 12]>, rail: &mut Rail, now: u64, missed: u64, polls: [u64; 5], loss: Option<u64>) {
        let changed = self.gate.check(raw, self.camera, now);
        let prior = rail.speed;
        let normal = if let Some(slots)=loss {
            let result=rail.step_servo(now,slots,self.gate.cap as i64);
            rail.data[10]=missed;
            result
        } else {
            rail.step_with_limit(now, missed, self.gate.cap as i64)
        };
        if changed || self.serial == 0 {
            self.serial += 1;
            let mut row: Entry = [0; 23];
            row[0] = self.serial;
            row[1..9].copy_from_slice(&self.gate.latest().words());
            row[9..].copy_from_slice(&[
                self.gate.cap,
                self.gate.reason,
                rail.tick,
                now,
                rail.um as u64,
                prior as u64,
                normal as u64,
                rail.speed as u64,
                rail.data[5],
                rail.data[6],
                rail.data[7],
                rail.data[8],
                self.gate.frames,
                self.gate.skipped,
            ]);
            self.journal.push_observed(&row, polls);
        }
    }
}
