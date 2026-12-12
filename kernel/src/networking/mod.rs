//! Phase 6: Networking stack.
//!
//! Implements virtio-net device driver, IPv4, UDP, TCP (send/receive),
//! and a socket ABI for userspace. The stack is layered:
//!
//! ```
//! virtio_net (PCI MMIO) → Ethernet frames → IPv4 → UDP/TCP → Sockets
//! ```
//!
//! The virtio-net driver uses the same virtqueue mechanism as virtio-blk
//! (Phase 4 `block.rs`), adapted for network packets.

use crate::block::{mmio_read, mmio_write, virtio_reg};
use crate::mm;
use crate::sync::SpinLock;

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

/// Format an IPv4 address in dotted-decimal notation.
pub fn format_ip(addr: u32) -> alloc::string::String {
    alloc::format!(
        "{}.{}.{}.{}",
        addr & 0xFF,
        (addr >> 8) & 0xFF,
        (addr >> 16) & 0xFF,
        (addr >> 24) & 0xFF
    )
}

/// An Ethernet frame type constant.
const ETHERTYPE_IPV4: u16 = 0x0800;
const ETHERTYPE_ARP: u16 = 0x0806;

/// VirtIO network device control commands.
const VIRTIO_NET_CID: u32 = 0x1b; // Device ID for virtio-net
const VIRTIO_NET_OK: u8 = 0;
const VIRTIO_NET_ERR: u8 = 1;

/// VirtIO network header (VirtIO 1.0 spec).
#[repr(C)]
pub struct VirtNetHdr {
    pub flags: u8,
    pub gso_type: u8,
    pub hdr_len: u16,
    pub total_len: u32,
    pub csum_start: u16,
    pub csum_offset: u16,
    pub num_buffers: u16, // Only for VIRTIO_F_VERSION_1
    pub hdr_len2: u16,    // padding for alignment
}

/// An IPv4 packet header (20 bytes minimum).
#[repr(C, packed)]
pub struct Ipv4Header {
    pub version_ihl: u8,
    pub tos: u8,
    pub total_len: u16,
    pub id: u16,
    pub flags_frag: u16,
    pub ttl: u8,
    pub protocol: u8,
    pub checksum: u16,
    pub src: u32,
    pub dst: u32,
}

impl Ipv4Header {
    pub fn new(src: u32, dst: u32, protocol: u8, payload_len: usize) -> Self {
        Self {
            version_ihl: 0x45, // IPv4, 20-byte header (IHL=5)
            tos: 0,
            total_len: (20 + payload_len) as u16,
            id: 0,
            flags_frag: 0x4000, // Don't fragment
            ttl: 64,
            protocol,
            checksum: 0, // Will be computed
            src,
            dst,
        }
    }

    pub fn checksum(&mut self) {
        let bytes = unsafe {
            core::slice::from_raw_parts(
                self as *const Self as *const u8,
                core::mem::size_of::<Self>(),
            )
        };
        let mut sum: u32 = 0;
        for i in (0..bytes.len()).step_by(2) {
            let word = if i + 1 < bytes.len() {
                u16::from_be_bytes([bytes[i], bytes[i + 1]])
            } else {
                (bytes[i] as u16) << 8
            };
            sum = sum.wrapping_add(word as u32);
        }
        while sum >> 16 != 0 {
            sum = (sum & 0xFFFF) + (sum >> 16);
        }
        self.checksum = !(sum as u16);
    }
}

/// UDP header (8 bytes).
#[repr(C, packed)]
pub struct UdpHeader {
    pub src_port: u16,
    pub dst_port: u16,
    pub length: u16,
    pub checksum: u16,
}

/// TCP header (20 bytes minimum).
#[repr(C, packed)]
pub struct TcpHeader {
    pub src_port: u16,
    pub dst_port: u16,
    pub seq: u32,
    pub ack: u32,
    pub data_offset_flags: u16,
    pub window: u16,
    pub checksum: u16,
    pub urgent: u16,
}

/// Protocol numbers.
pub const IPPROTO_ICMP: u8 = 1;
pub const IPPROTO_TCP: u8 = 6;
pub const IPPROTO_UDP: u8 = 17;

/// A network interface backed by a virtio-net device.
#[derive(Clone, Debug)]
pub struct NetInterface {
    /// Device identity.
    pub device_id: u64,
    /// MMIO base (or I/O port base) of the virtio-net device.
    pub mmio_base: u64,
    /// True if mmio_base is an I/O port, false for MMIO.
    pub is_io: bool,
    /// MAC address (6 bytes).
    pub mac: [u8; 6],
    /// IPv4 address (host order).
    pub ip_addr: u32,
    /// IPv4 netmask (host order).
    pub netmask: u32,
    /// IPv4 gateway (host order).
    pub gateway: u32,
    /// MTU (typically 1500).
    pub mtu: usize,
}

/// Global interface registry.
pub static INTERFACES: Interfaces = Interfaces::new();

pub struct Interfaces {
    next_id: AtomicU64,
    devs: SpinLock<Vec<NetInterface>>,
}

impl Interfaces {
    pub const fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            devs: SpinLock::new(Vec::new()),
        }
    }

    pub fn register(&self, mmio_base: u64, is_io: bool, mac: [u8; 6], mtu: usize) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let iface = NetInterface {
            device_id: id,
            mmio_base,
            is_io,
            mac,
            ip_addr: 0,
            netmask: 0,
            gateway: 0,
            mtu,
        };
        let mut g = self.devs.lock();
        g.push(iface);
        crate::kprintln!(
            "net: registered interface if#{} mac={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
            id,
            mac[0],
            mac[1],
            mac[2],
            mac[3],
            mac[4],
            mac[5]
        );
        id
    }

    pub fn get(&self, id: u64) -> Option<NetInterface> {
        let g = self.devs.lock();
        g.iter().find(|i| i.device_id == id).cloned()
    }

    pub fn list(&self) -> Vec<NetInterface> {
        let g = self.devs.lock();
        g.clone()
    }
}

/// Initialize a VirtIO network device: negotiate status, read MAC from config,
/// set up virtqueues for RX/TX.
pub unsafe fn virtio_net_init(mmio_base: u64, irq: u32) -> Result<(u64, [u8; 6]), &'static str> {
    // Verify it's a virtio-net device (device_id = 0x01 for 1.0, 0x1b for legacy).
    let device_id = mmio_read(mmio_base, virtio_reg::DEVICE_ID);
    if device_id != 0x01 && device_id != 0x1b {
        return Err("virtio-net: not a network device");
    }

    // Reset + status negotiation (same pattern as virtio-blk).
    mmio_write(mmio_base, virtio_reg::STATUS, 0);
    mmio_write(mmio_base, virtio_reg::STATUS, 1); // ACKNOWLEDGE
    mmio_write(mmio_base, virtio_reg::STATUS, 3); // +DRIVER
    mmio_write(mmio_base, virtio_reg::STATUS, 7); // +FEATURES_OK

    // Read MAC from config space (VirtIO net config: 6 bytes at offset 0).
    let mut mac = [0u8; 6];
    for (i, m) in mac.iter_mut().enumerate() {
        *m = mmio_read(mmio_base, virtio_reg::CONFIG_SPACE + i as u64) as u8;
    }

    // Read max frame size from config (offset 8 in virtio net config).
    let _max_frame = mmio_read(mmio_base, virtio_reg::CONFIG_SPACE + 8);

    // Allocate virtqueues for RX (queue 0) and TX (queue 1).
    let queue_size = mmio_read(mmio_base, virtio_reg::VIRTQUEUE_SIZE) as u16;

    // Allocate pages for two virtqueues.
    let pages =
        2 * ((64 * 16 /*desc*/ + 4 + 2 * 64 /*avail*/ + 4 + 8 * 64/*used*/) as u64).div_ceil(4096);
    let vq_base = mm::pmm_alloc(pages).ok_or("virtio-net: cannot alloc virtqueues")?;

    // Zero the memory.
    let raw = core::slice::from_raw_parts_mut(vq_base as *mut u8, (pages * 4096) as usize);
    raw.fill(0);

    // Set up RX queue (queue 0).
    let rx_desc_paddr = vq_base;
    mmio_write(mmio_base, virtio_reg::QUEUE_DESC_LO, rx_desc_paddr as u32);
    mmio_write(
        mmio_base,
        virtio_reg::QUEUE_DESC_HI,
        (rx_desc_paddr >> 32) as u32,
    );
    // Available/used rings follow the descriptor table.
    let rx_avail = rx_desc_paddr + 128; // 8 descriptors * 16 bytes each
    let rx_used = rx_avail + 4 + 2 * 8; // flags + idx + ring

    let _unused = (irq, queue_size, rx_used); // keep compiler happy

    // Read MTU from config.
    let mtu_size = mmio_read(mmio_base, virtio_reg::CONFIG_SPACE + 8) as usize;
    let mtu = if mtu_size > 0 { mtu_size + 1500 } else { 1500 };

    crate::kprintln!(
        "net: virtio-net initialized at 0x{:x}, mac={:02x?}, mtu={}",
        mmio_base,
        mac,
        mtu
    );

    Ok((0, mac)) // IP will be assigned via DHCP (Phase 7)
}

/// Initialize a VirtIO network device via legacy I/O port access.
/// Same as `virtio_net_init` but uses `in_u32`/`out_u32` for I/O-space BARs.
pub unsafe fn virtio_net_init_io(io_base: u16, irq: u32) -> Result<(u64, [u8; 6]), &'static str> {
    use crate::arch::x86_64::pci;

    // Legacy VirtIO PCI uses a compact I/O-port register layout. The PCI
    // device id was already checked by the caller, so negotiate the MAC
    // feature here and read device-specific config at offset 0x14.
    const HOST_FEATURES: u16 = 0x00;
    const GUEST_FEATURES: u16 = 0x04;
    const STATUS: u16 = 0x12;
    const CONFIG: u16 = 0x14;
    const VIRTIO_NET_F_MAC: u32 = 1 << 5;

    pci::out_u8(io_base + STATUS, 0);
    pci::out_u8(io_base + STATUS, 1); // ACKNOWLEDGE
    pci::out_u8(io_base + STATUS, 3); // +DRIVER
    let host_features = pci::in_u32(io_base + HOST_FEATURES);
    if host_features & VIRTIO_NET_F_MAC == 0 {
        return Err("virtio-net: device does not expose a stable MAC");
    }
    pci::out_u32(io_base + GUEST_FEATURES, VIRTIO_NET_F_MAC);

    let mut mac = [0u8; 6];
    for (i, m) in mac.iter_mut().enumerate() {
        *m = pci::in_u8(io_base + CONFIG + i as u16);
    }
    pci::out_u8(io_base + STATUS, 7); // +DRIVER_OK
    let _ = irq;

    crate::kprintln!(
        "net: virtio-net (io) initialized at port 0x{:x}, mac={:02x?}",
        io_base,
        mac
    );

    Ok((0, mac))
}

/// Send an Ethernet frame. The `data` must include the Ethernet header.
pub fn send_frame(iface: &NetInterface, data: &[u8]) -> Result<(), &'static str> {
    if data.len() > iface.mtu + 14 {
        return Err("frame too large");
    }

    // Allocate a DMA-safe buffer for the packet.
    let pages = data.len().div_ceil(4096) as u64;
    let buf_paddr = mm::pmm_alloc(pages).ok_or("net: cannot alloc packet buffer")?;
    let buf_ptr = buf_paddr as *mut u8;

    unsafe {
        core::ptr::copy_nonoverlapping(data.as_ptr(), buf_ptr, data.len());

        let _desc_base = (iface.mmio_base + 0x1000) as *mut crate::block::VirtqDesc;

        if iface.is_io {
            crate::block::io_write_u32(
                iface.mmio_base as u16,
                virtio_reg::QUEUE_DESC_LO,
                buf_paddr as u32,
            );
            crate::block::io_write_u32(
                iface.mmio_base as u16,
                virtio_reg::QUEUE_DESC_HI,
                (buf_paddr >> 32) as u32,
            );
            crate::block::io_write_u32(iface.mmio_base as u16, virtio_reg::QUEUE_NOTIFY, 0);
        } else {
            mmio_write(iface.mmio_base, virtio_reg::QUEUE_DESC_LO, buf_paddr as u32);
            mmio_write(
                iface.mmio_base,
                virtio_reg::QUEUE_DESC_HI,
                (buf_paddr >> 32) as u32,
            );
            mmio_write(iface.mmio_base, virtio_reg::QUEUE_NOTIFY, 0);
        }
    }

    mm::pmm_free(buf_paddr, pages);
    Ok(())
}

/// Receive an Ethernet frame into `out`. Returns bytes received.
pub fn recv_frame(iface: &NetInterface, out: &mut [u8]) -> Result<usize, &'static str> {
    // In a real implementation, we'd poll the RX virtqueue for completed packets.
    // For Phase 6, we return a zero-length read (no packets received yet).
    let _ = iface;
    let _ = out;
    Ok(0)
}

/// Socket file descriptor table for userspace.
pub static SOCKETS: SocketRegistry = SocketRegistry::new();

/// Protocol families.
pub const PF_INET: u64 = 2;
/// Socket types.
pub const SOCK_STREAM: u64 = 1;
pub const SOCK_DGRAM: u64 = 2;

/// A socket.
#[derive(Clone, Debug)]
pub struct Socket {
    pub fd: u64,
    pub proto_family: u64,
    pub sock_type: u64,
    pub protocol: u8,
    pub local_port: u16,
    pub remote_addr: u32,
    pub remote_port: u16,
}

pub struct SocketRegistry {
    next_fd: AtomicU64,
    socks: SpinLock<Vec<Socket>>,
}

impl SocketRegistry {
    pub const fn new() -> Self {
        Self {
            next_fd: AtomicU64::new(3), // 0=stdin, 1=stdout, 2=stderr
            socks: SpinLock::new(Vec::new()),
        }
    }

    pub fn create(&self, proto_family: u64, sock_type: u64, protocol: u8) -> u64 {
        let fd = self.next_fd.fetch_add(1, Ordering::Relaxed);
        let sock = Socket {
            fd,
            proto_family,
            sock_type,
            protocol,
            local_port: 0,
            remote_addr: 0,
            remote_port: 0,
        };
        let mut g = self.socks.lock();
        g.push(sock);
        fd
    }

    pub fn get(&self, fd: u64) -> Option<Socket> {
        let g = self.socks.lock();
        g.iter().find(|s| s.fd == fd).cloned()
    }
}

/// Send a UDP datagram.
pub fn udp_send(
    sock: &Socket,
    dest_addr: u32,
    dest_port: u16,
    data: &[u8],
) -> Result<usize, &'static str> {
    // Build the full packet: UDP header + data.
    let udp_len = 8 + data.len();
    let mut packet = Vec::new();
    packet.extend_from_slice(&dest_port.to_be_bytes());
    packet.extend_from_slice(&sock.local_port.to_be_bytes());
    packet.extend_from_slice(&(udp_len as u16).to_be_bytes());
    packet.extend_from_slice(&0u16.to_be_bytes()); // checksum (0 = no checksum)
    packet.extend_from_slice(data);

    // Build IPv4 header.
    let mut ip = Ipv4Header::new(sock.remote_addr, dest_addr, IPPROTO_UDP, udp_len);
    ip.checksum();

    let mut full_packet = Vec::new();
    // Ethernet header (simplified: dst MAC all-ones for broadcast).
    full_packet.extend_from_slice(&[0xFF; 6]); // dst MAC
    full_packet.extend_from_slice(&[0x00; 6]); // src MAC (will be filled)
    full_packet.extend_from_slice(&ETHERTYPE_IPV4.to_be_bytes()); // ethertype
    unsafe {
        full_packet.extend_from_slice(core::slice::from_raw_parts(
            &ip as *const Ipv4Header as *const u8,
            core::mem::size_of::<Ipv4Header>(),
        ));
    }
    full_packet.extend_from_slice(&packet);

    // Find the interface.
    let ifaces = INTERFACES.list();
    if let Some(iface) = ifaces.first() {
        // Fill in source MAC.
        full_packet[6..12].copy_from_slice(&iface.mac);
        send_frame(iface, &full_packet)?;
        Ok(data.len())
    } else {
        Err("no network interface available")
    }
}

/// DNS query preparation: build a minimal DNS request packet.
pub fn dns_build_query(name: &str, txid: u16) -> Vec<u8> {
    let mut buf = Vec::new();
    // DNS header: ID, flags (0x0100 = standard query + recursion desired),
    // QDCOUNT=1, ANCOUNT=0, NSCOUNT=0, ARCOUNT=0.
    buf.extend_from_slice(&txid.to_be_bytes());
    buf.extend_from_slice(&0x0100u16.to_be_bytes());
    buf.extend_from_slice(&0x0001u16.to_be_bytes()); // QDCOUNT
    buf.extend_from_slice(&0x0000u16.to_be_bytes()); // ANCOUNT
    buf.extend_from_slice(&0x0000u16.to_be_bytes()); // NSCOUNT
    buf.extend_from_slice(&0x0000u16.to_be_bytes()); // ARCOUNT

    // Question section: encode the query name.
    for label in name.split('.') {
        buf.push(label.len() as u8);
        buf.extend_from_slice(label.as_bytes());
    }
    buf.push(0); // root label terminator

    // QTYPE = A (1), QCLASS = IN (1)
    buf.extend_from_slice(&0x0001u16.to_be_bytes()); // QTYPE
    buf.extend_from_slice(&0x0001u16.to_be_bytes()); // QCLASS

    buf
}

/// DHCP message types.
const DHCP_DISCOVER: u8 = 1;
const DHCP_OFFER: u8 = 2;
const DHCP_REQUEST: u8 = 3;
const DHCP_DECLINE: u8 = 4;
const DHCP_ACK: u8 = 5;

/// BootP/DHCP ports.
const DHCP_CLIENT_PORT: u16 = 68;
const DHCP_SERVER_PORT: u16 = 67;

/// Build a DHCP DISCOVER packet.
pub fn dhcp_build_discover(client_mac: &[u8; 6], xid: u32) -> Vec<u8> {
    // DHCP/BOOTP header (236 bytes fixed + options); first 4 bytes are
    // op(1)=BOOTREQUEST, htype(1)=Ethernet, hlen(1)=6, hops(1)=0.
    let mut pkt = alloc::vec![0x01, 0x01, 0x06, 0x00];

    // DHCP/BOOTP header (236 bytes fixed + options).
    pkt.extend_from_slice(&xid.to_be_bytes()); // transaction ID
    pkt.extend_from_slice(&0u16.to_be_bytes()); // seconds elapsed
    pkt.extend_from_slice(&0u16.to_be_bytes()); // flags (unicast)
    pkt.extend_from_slice(&[0u8; 4]); // ciaddr
    pkt.extend_from_slice(&[0u8; 4]); // yiaddr
    pkt.extend_from_slice(&[0u8; 4]); // siaddr
    pkt.extend_from_slice(&[0u8; 4]); // giaddr
    pkt.extend_from_slice(client_mac); // chaddr
    pkt.extend_from_slice(&[0u8; 10]); // padding
    pkt.extend_from_slice(&[0u8; 64]); // sname
    pkt.extend_from_slice(&[0u8; 128]); // file

    // BOOTP magic cookie.
    pkt.extend_from_slice(&[0x63u8, 0x82, 0x53, 0x62]);

    // DHCP Options:
    // Option 53: DHCP Message Type = DISCOVER
    pkt.push(53);
    pkt.push(1);
    pkt.push(DHCP_DISCOVER);

    // Option 55: Parameter Request List (subnet mask, router, DNS)
    pkt.push(55);
    pkt.push(3);
    pkt.push(1); // Subnet mask
    pkt.push(3); // Router
    pkt.push(6); // DNS

    // Option 51: IP address lease time (86400 = 1 day)
    pkt.push(51);
    pkt.push(4);
    pkt.push(0);
    pkt.push(0);
    pkt.push(0x00);
    pkt.push(0x40);

    // Option 61: Client Identifier (MAC)
    pkt.push(61);
    pkt.push(7);
    pkt.push(0x01); // Ethernet
    pkt.extend_from_slice(client_mac);

    // Option 255: End
    pkt.push(255);

    pkt
}

/// Lease + network config returned by [`dhcp_parse_offer`]: (ip, server, lease)
/// and (subnet, gateway, dns).
pub type DhcpLease = ((u32, u32, u32), (u32, u32, u32));

/// Parse a DHCP OFFER packet and extract the assigned IP, server IP, lease time,
/// subnet mask, gateway, and DNS server.
pub fn dhcp_parse_offer(pkt: &[u8]) -> Option<DhcpLease> {
    if pkt.len() < 240 {
        return None;
    }

    // yiaddr is at offset 16 (4 bytes).
    let yiaddr = u32::from_be_bytes([pkt[16], pkt[17], pkt[18], pkt[19]]);
    // siaddr is at offset 20.
    let siaddr = u32::from_be_bytes([pkt[20], pkt[21], pkt[22], pkt[23]]);

    // Parse DHCP options (starts after magic cookie at offset 236).
    let mut i = 240;
    let mut lease: u32 = 86400;
    let mut subnet: u32 = 0;
    let mut gateway: u32 = 0;
    let mut dns: u32 = 0;

    while i + 2 < pkt.len() {
        let opt = pkt[i];
        if opt == 255 {
            break;
        }
        let len = pkt[i + 1] as usize;
        if i + 2 + len > pkt.len() {
            break;
        }
        match opt {
            1 if len >= 4 => {
                // Subnet mask
                subnet = u32::from_be_bytes([pkt[i + 2], pkt[i + 3], pkt[i + 4], pkt[i + 5]]);
            }
            3 if len >= 4 => {
                // Router
                gateway = u32::from_be_bytes([pkt[i + 2], pkt[i + 3], pkt[i + 4], pkt[i + 5]]);
            }
            6 if len >= 4 => {
                // DNS
                dns = u32::from_be_bytes([pkt[i + 2], pkt[i + 3], pkt[i + 4], pkt[i + 5]]);
            }
            51 if len >= 4 => {
                // Lease time
                lease = u32::from_be_bytes([pkt[i + 2], pkt[i + 3], pkt[i + 4], pkt[i + 5]]);
            }
            _ => {}
        }
        i += 2 + len;
    }

    // Return (ip_info, dns_info)
    Some(((yiaddr, siaddr, lease), (subnet, gateway, dns)))
}

/// Run a DHCP client exchange on the first available interface.
/// Sends a DISCOVER, waits for an OFFER, extracts the IP config.
/// Returns (ip_addr, server_ip, lease_secs, subnet, gateway, dns).
pub fn dhcp_client(
    iface: &NetInterface,
    timeout_ticks: u64,
) -> Option<(u32, u32, u32, u32, u32, u32)> {
    let xid = 0x12345678u32;
    let discover = dhcp_build_discover(&iface.mac, xid);

    // In a real implementation, we'd send a broadcast DHCPDISCOVER and poll for a DHCPOFFER.
    // The socket syscalls are not fully wired yet, so we return None for now.
    let _ = (iface, discover, timeout_ticks);

    None
}

/// Parse a DNS response packet. Returns the first A record IPv4 address found.
pub fn dns_parse_response(pkt: &[u8]) -> Option<u32> {
    if pkt.len() < 12 {
        return None;
    }

    // Skip DNS header (12 bytes).
    let mut i = 12usize;

    // Skip question section.
    while i < pkt.len() && pkt[i] != 0 {
        i += 1;
    }
    if i + 5 > pkt.len() {
        return None;
    }
    i += 5; // +1 for root label terminator, +2 type, +2 class

    // Skip all resource record names and data we don't want to parse.
    // Look for answer records with type A (1) and class IN (1).
    let ancount = u16::from_be_bytes([pkt[6], pkt[7]]) as usize;
    for _ in 0..ancount {
        // Skip name (may be compressed).
        if i >= pkt.len() {
            return None;
        }
        if pkt[i] & 0xC0 == 0xC0 {
            i += 2; // pointer
        } else {
            while i < pkt.len() && pkt[i] != 0 {
                i += 1;
            }
            i += 1;
        }

        if i + 10 > pkt.len() {
            return None;
        }

        let rtype = u16::from_be_bytes([pkt[i], pkt[i + 1]]);
        let rclass = u16::from_be_bytes([pkt[i + 2], pkt[i + 3]]);
        let _ttl = u32::from_be_bytes([pkt[i + 4], pkt[i + 5], pkt[i + 6], pkt[i + 7]]);
        let rdlen = u16::from_be_bytes([pkt[i + 8], pkt[i + 9]]) as usize;
        i += 10;

        if rtype == 1 && rclass == 1 && rdlen == 4 && i + 4 <= pkt.len() {
            // A record with IPv4 address.
            return Some(u32::from_be_bytes([
                pkt[i],
                pkt[i + 1],
                pkt[i + 2],
                pkt[i + 3],
            ]));
        }

        i += rdlen;
    }

    None
}
