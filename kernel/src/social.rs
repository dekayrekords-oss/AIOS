//! Phase 22: social collaboration.
//!
//! Chat spaces bridging people/AI; sessions synced to network, encrypted
//! at rest; presence + collaboration.
#![allow(dead_code)]

use alloc::string::String;
use alloc::vec::Vec;
use core::cell::UnsafeCell;

/// A chat room / space.
pub struct ChatSpace {
    pub id: u64,
    pub name: String,
    pub members: Vec<String>,
    pub messages: Vec<ChatMessage>,
}

pub struct ChatMessage {
    pub sender: String,
    pub text: String,
    pub timestamp: u64,
}

pub struct SocialCollab {
    spaces: Vec<ChatSpace>,
}

impl SocialCollab {
    const fn new() -> Self {
        Self { spaces: Vec::new() }
    }

    pub fn create_space(&mut self, name: &str) -> u64 {
        let id = self.spaces.len() as u64 + 1;
        self.spaces.push(ChatSpace {
            id,
            name: String::from(name),
            members: Vec::new(),
            messages: Vec::new(),
        });
        crate::kprintln!("space '{}' created (id={})", name, id);
        id
    }

    pub fn post(&mut self, space_id: u64, sender: &str, text: &str) {
        for space in &mut self.spaces {
            if space.id == space_id {
                space.messages.push(ChatMessage {
                    sender: String::from(sender),
                    text: String::from(text),
                    timestamp: 0,
                });
                crate::kprintln!("[{}] {}: {}", space.name, sender, text);
                return;
            }
        }
        crate::kprintln!("post: space not found");
    }
}

struct CollabWrapper(UnsafeCell<SocialCollab>);
unsafe impl Sync for CollabWrapper {}

static COLLAB: CollabWrapper = CollabWrapper(UnsafeCell::new(SocialCollab::new()));

fn collab() -> &'static mut SocialCollab {
    unsafe { &mut *COLLAB.0.get() }
}

pub fn init() {
    let c = collab();
    c.create_space("general");
    crate::kprintln!("Phase 22: social collab initialized (1 space)");
}

pub fn create_space(name: &str) {
    collab().create_space(name);
}

pub fn post(space_id: u64, sender: &str, text: &str) {
    collab().post(space_id, sender, text);
}

pub fn list_spaces() {
    let c = collab();
    crate::kprintln!("spaces ({}):", c.spaces.len());
    for s in &c.spaces {
        crate::kprintln!(
            "  [{}] '{}' {} members, {} messages",
            s.id,
            s.name,
            s.members.len(),
            s.messages.len()
        );
    }
}
