use alloc::{vec, vec::Vec};

use crate::ids::EndpointId;
use crate::op::{OpKind, OpTable};

/// Well-known Phase 5 driver services (serial / ide / virtio-net). The
/// capability axis is exercised against these three catalogs.
pub const SERIO_COM1: EndpointId = EndpointId(1);
pub const BLK_IDE0: EndpointId = EndpointId(2);
pub const BLK_VIRTIO0: EndpointId = EndpointId(3);
pub const NET_VIRTIO0: EndpointId = EndpointId(4);

pub mod serio {
    pub const GET: u16 = 0x01;
    pub const PUT: u16 = 0x02;
}
pub mod blk {
    pub const READ: u16 = 0x01;
    pub const WRITE: u16 = 0x02;
    pub const FLUSH: u16 = 0x03;
}
pub mod net {
    pub const TX: u16 = 0x01;
    pub const RX: u16 = 0x02;
    pub const LINK: u16 = 0x03;
}

/// A registered, capability-gated driver service.
#[derive(Clone, Debug)]
pub struct ServiceDesc {
    pub name: &'static str,
    pub endpoint: EndpointId,
    pub ops: OpTable,
}

fn catalog(
    name: &'static str,
    endpoint: EndpointId,
    ops: &[(u16, &'static str, OpKind)],
) -> ServiceDesc {
    let mut table = OpTable::new();
    for &(code, op_name, kind) in ops {
        table
            .define(code, op_name, kind)
            .expect("catalog constants valid");
    }
    ServiceDesc {
        name,
        endpoint,
        ops: table,
    }
}

/// The three gate services prescribed by the Phase 5 milestone, plus ide:
/// `serio.com1`, `blk.ide0`, `blk.virtio0`, `net.virtio0`.
pub fn mint_driver_services() -> Vec<ServiceDesc> {
    vec![
        catalog(
            "serio.com1",
            SERIO_COM1,
            &[
                (serio::GET, "get", OpKind::Read),
                (serio::PUT, "put", OpKind::Mutate),
            ],
        ),
        catalog(
            "blk.ide0",
            BLK_IDE0,
            &[
                (blk::READ, "read_block", OpKind::Read),
                (blk::WRITE, "write_block", OpKind::Mutate),
                (blk::FLUSH, "flush", OpKind::Mutate),
            ],
        ),
        catalog(
            "blk.virtio0",
            BLK_VIRTIO0,
            &[
                (blk::READ, "read_block", OpKind::Read),
                (blk::WRITE, "write_block", OpKind::Mutate),
                (blk::FLUSH, "flush", OpKind::Mutate),
            ],
        ),
        catalog(
            "net.virtio0",
            NET_VIRTIO0,
            &[
                (net::TX, "tx", OpKind::Mutate),
                (net::RX, "rx", OpKind::Read),
                (net::LINK, "link_state", OpKind::Read),
            ],
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::{mint_driver_services, serio, BLK_IDE0, BLK_VIRTIO0, NET_VIRTIO0, SERIO_COM1};
    use crate::op::OpKind;

    #[test]
    fn mints_three_gate_services() {
        let services = mint_driver_services();
        assert_eq!(services.len(), 4);
        let ids = services.iter().map(|d| d.endpoint).collect::<Vec<_>>();
        assert!(ids.contains(&SERIO_COM1));
        assert!(ids.contains(&BLK_IDE0));
        assert!(ids.contains(&BLK_VIRTIO0));
        assert!(ids.contains(&NET_VIRTIO0));
    }

    #[test]
    fn serio_put_is_mutating() {
        let services = mint_driver_services();
        let serio = services.iter().find(|d| d.endpoint == SERIO_COM1).unwrap();
        assert_eq!(
            serio.ops.kind(crate::ids::op(serio::PUT)),
            Some(OpKind::Mutate)
        );
        assert_eq!(
            serio.ops.kind(crate::ids::op(serio::GET)),
            Some(OpKind::Read)
        );
    }
}
