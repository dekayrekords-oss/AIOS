//! Phase 19: film playback demo.
//!
//! A side-project demo for B-indexed video decode/playback. This module
//! simulates a video decoder pipeline using the Phase 18 GPU allocator
//! for frame buffers and the Phase 8 terminal for status output.

#![allow(dead_code)]

use crate::gpu;

use core::cell::UnsafeCell;

/// A decoded video frame.
pub struct VideoFrame {
    pub id: u64,
    pub gpu_alloc_id: u64,
    pub width: usize,
    pub height: usize,
    pub pts: u64, // presentation timestamp
}

pub struct FilmPlayer {
    frames: alloc::vec::Vec<VideoFrame>,
    playing: bool,
    current_frame: usize,
}

impl FilmPlayer {
    const fn new() -> Self {
        Self {
            frames: alloc::vec::Vec::new(),
            playing: false,
            current_frame: 0,
        }
    }

    /// Load a film clip from an embedded buffer (stub).
    pub fn load(&mut self, name: &str) -> usize {
        let count = 60;
        let uid = 1;
        for i in 0..count {
            if let Ok(gpu_id) = gpu::allocate(uid, 640 * 480 * 4, "video-frame") {
                self.frames.push(VideoFrame {
                    id: i as u64,
                    gpu_alloc_id: gpu_id,
                    width: 640,
                    height: 480,
                    pts: i as u64,
                });
            }
        }
        crate::kprintln!("film '{}': decoded {} frame(s)", name, self.frames.len());
        self.frames.len()
    }

    /// Play the loaded film (just logs frame progression).
    pub fn play(&mut self) {
        if self.frames.is_empty() {
            crate::kprintln!("film: no clip loaded");
            return;
        }
        self.playing = true;
        for frame in &self.frames {
            crate::kprintln!(
                "  frame {} pts={} gpu_alloc={}",
                frame.id,
                frame.pts,
                frame.gpu_alloc_id
            );
        }
        self.playing = false;
        crate::kprintln!("film: playback complete");
    }
}

struct PlayerWrapper(UnsafeCell<FilmPlayer>);
unsafe impl Sync for PlayerWrapper {}

static PLAYER: PlayerWrapper = PlayerWrapper(UnsafeCell::new(FilmPlayer::new()));

fn player() -> &'static mut FilmPlayer {
    unsafe { &mut *PLAYER.0.get() }
}

pub fn init() {
    crate::kprintln!("Phase 19: film playback demo initialized (decoder pipeline ready)");
}

pub fn play_clip(name: &str) {
    let p = player();
    p.load(name);
    p.play();
}
