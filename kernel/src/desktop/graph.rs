//! Phase 9: compositor subsystem with device graph.
//!
//! Devices register as nodes in a directed graph. Each node exposes input
//! and output "pins" (endpoints). Data flows from outputs to inputs across
//! edges. This mirrors a subset of ROS2's device graph / GStreamer's pad model.
//!
//! The compositor uses this graph to route framebuffer updates, input events,
//! and audio samples between producers (virtio-gpu, virtio-input) and consumers
//! (terminal renderer, window manager, audio sink).

#![allow(dead_code)]

use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

/// Globally unique identifier for a device node.
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// A pin is an endpoint on a device node. Pins are typed by their data format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinType {
    FrameBuffer, // Raw pixel buffer (u32 BGRA8888)
    IoEvent,     // Input event (key/mouse)
    AudioSample, // PCM audio sample
    FileData,    // Arbitrary file data
    Unknown,
}

/// A pin on a device node — either an output (source) or input (sink).
#[derive(Debug)]
pub struct Pin {
    pub id: u64,
    pub name: String,
    pub ptype: PinType,
    pub is_output: bool,
}

/// A device node in the graph. Each node has a name, type, and a set of pins.
pub struct DeviceNode {
    pub id: u64,
    pub name: String,
    pub dev_type: String, // e.g. "virtio-gpu", "keyboard", "terminal"
    pub pins: Vec<Pin>,
}

impl DeviceNode {
    pub fn new(name: &str, dev_type: &str) -> Self {
        Self {
            id: NEXT_ID.fetch_add(1, Ordering::SeqCst),
            name: String::from(name),
            dev_type: String::from(dev_type),
            pins: Vec::new(),
        }
    }

    pub fn add_pin(&mut self, name: &str, ptype: PinType, is_output: bool) {
        let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
        self.pins.push(Pin {
            id,
            name: String::from(name),
            ptype,
            is_output,
        });
    }

    /// Find an output pin by name.
    pub fn output(&self, name: &str) -> Option<&Pin> {
        self.pins.iter().find(|p| p.is_output && p.name == name)
    }

    /// Find an input pin by name.
    pub fn input(&self, name: &str) -> Option<&Pin> {
        self.pins.iter().find(|p| !p.is_output && p.name == name)
    }
}

/// A directed edge connecting a source pin to a destination pin.
#[derive(Debug)]
pub struct Edge {
    pub id: u64,
    pub src_node: u64,
    pub src_pin: u64,
    pub dst_node: u64,
    pub dst_pin: u64,
}

/// The device graph — a directed acyclic graph of device nodes and edges.
pub struct DeviceGraph {
    nodes: Vec<DeviceNode>,
    edges: Vec<Edge>,
}

impl DeviceGraph {
    pub const fn new() -> Self {
        Self {
            nodes: Vec::new(),
            edges: Vec::new(),
        }
    }

    pub fn add_node(&mut self, node: DeviceNode) -> u64 {
        let id = node.id;
        self.nodes.push(node);
        id
    }

    pub fn add_edge(
        &mut self,
        src: u64,
        src_pin: u64,
        dst: u64,
        dst_pin: u64,
    ) -> Result<(), &'static str> {
        // Validate both nodes exist.
        if !self.nodes.iter().any(|n| n.id == src) {
            return Err("source node not found");
        }
        if !self.nodes.iter().any(|n| n.id == dst) {
            return Err("destination node not found");
        }
        let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
        self.edges.push(Edge {
            id,
            src_node: src,
            src_pin,
            dst_node: dst,
            dst_pin,
        });
        Ok(())
    }

    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    pub fn edge_count(&self) -> usize {
        self.edges.len()
    }

    /// Find a node by name.
    pub fn find_node(&self, name: &str) -> Option<&DeviceNode> {
        self.nodes.iter().find(|n| n.name == name)
    }

    /// List all nodes and their pins (for shell `graph` command).
    pub fn dump(&self) {
        crate::kprintln!(
            "device graph: {} node(s), {} edge(s)",
            self.node_count(),
            self.edge_count()
        );
        for node in &self.nodes {
            crate::kprintln!("  [{}] {} ({})", node.id, node.name, node.dev_type);
            for pin in &node.pins {
                crate::kprintln!(
                    "    {} {}",
                    if pin.is_output { "->" } else { "<-" },
                    pin.name
                );
            }
        }
        for edge in &self.edges {
            crate::kprintln!(
                "  edge {}: {}:{} -> {}:{}",
                edge.id,
                edge.src_node,
                edge.src_pin,
                edge.dst_node,
                edge.dst_pin
            );
        }
    }
}

impl Default for DeviceGraph {
    fn default() -> Self {
        Self::new()
    }
}

/// The global device graph instance.
use core::cell::UnsafeCell;

struct GraphWrapper(UnsafeCell<DeviceGraph>);

// SAFETY: the device graph is accessed exclusively from the kernel's main
// thread during boot and from the serial shell (which runs to completion
// before any preemption). No threads exist at this stage.
unsafe impl Sync for GraphWrapper {}

static GRAPH: GraphWrapper = GraphWrapper(UnsafeCell::new(DeviceGraph::new()));

// SAFETY: single-threaded access guaranteed by boot flow.
pub fn graph() -> &'static mut DeviceGraph {
    unsafe { &mut *GRAPH.0.get() }
}

/// Initialize the device graph and register built-in nodes.
pub fn init() {
    let g = graph();

    // Built-in "terminal" node (Phase 8 terminal emulator as a consumer).
    let mut terminal = DeviceNode::new("terminal", "text-terminal");
    terminal.add_pin("framebuffer_sink", PinType::FrameBuffer, false);
    terminal.add_pin("input_sink", PinType::IoEvent, false);
    g.add_node(terminal);

    // Built-in "shell" node.
    let mut shell = DeviceNode::new("shell", "shell");
    shell.add_pin("serial_out", PinType::FileData, true);
    shell.add_pin("input_in", PinType::IoEvent, false);
    g.add_node(shell);

    crate::kprintln!("Phase 9: device graph initialized (2 built-in nodes)");
}
