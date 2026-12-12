//! Phase 20: full agent parenting.
//!
//! Humans delegate to agents: supervisor chain, approvals, parallel agents.
//! Each agent is a kernel thread (Phase 16) running a task (Phase 11 protocol).

#![allow(dead_code)]

use crate::agent;
use crate::concurrency;

use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::cell::UnsafeCell;

/// An agent in the parenting hierarchy.
pub struct Agent {
    pub id: u64,
    pub name: String,
    pub parent: Option<u64>,
    pub tid: u64,
    pub session: u64,
    pub approved: bool,
}

pub struct AgentParent {
    agents: Vec<Agent>,
}

impl AgentParent {
    const fn new() -> Self {
        Self { agents: Vec::new() }
    }

    pub fn spawn_agent(&mut self, name: &str, parent: Option<u64>) -> u64 {
        let id = self.agents.len() as u64 + 1;
        let (tid, _stack) = concurrency::spawn_thread(0, name);
        let session = agent::agent_open(0);
        self.agents.push(Agent {
            id,
            name: String::from(name),
            parent,
            tid,
            session,
            approved: false,
        });
        crate::kprintln!(
            "agent '{}' spawned id={} tid={} session={}",
            name,
            id,
            tid,
            session
        );
        id
    }

    pub fn approve(&mut self, id: u64) -> bool {
        if let Some(a) = self.agents.iter_mut().find(|a| a.id == id) {
            a.approved = true;
            true
        } else {
            false
        }
    }

    pub fn list(&self) {
        for a in &self.agents {
            let parent = a
                .parent
                .map(|p| p.to_string())
                .unwrap_or_else(|| "-".to_string());
            crate::kprintln!(
                "  agent [{}] '{}' parent={} tid={} session={} approved={}",
                a.id,
                a.name,
                parent,
                a.tid,
                a.session,
                a.approved
            );
        }
    }
}

struct AgentWrapper(UnsafeCell<AgentParent>);
unsafe impl Sync for AgentWrapper {}

static AGENTS: AgentWrapper = AgentWrapper(UnsafeCell::new(AgentParent::new()));

fn agents() -> &'static mut AgentParent {
    unsafe { &mut *AGENTS.0.get() }
}

pub fn init() {
    crate::kprintln!("Phase 20: full agent parenting initialized");
}

pub fn spawn(name: &str, parent: Option<u64>) -> u64 {
    agents().spawn_agent(name, parent)
}

pub fn approve(id: u64) {
    if agents().approve(id) {
        crate::kprintln!("agent {} approved", id);
    } else {
        crate::kprintln!("agent {} not found", id);
    }
}

pub fn list() {
    let a = agents();
    crate::kprintln!("agents ({}):", a.agents.len());
    a.list();
}
