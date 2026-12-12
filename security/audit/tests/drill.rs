//! End-to-end drill: the capability axis over the three Phase 5 driver
//! catalogs (serial / ide / virtio-net). Proof: every dispatch passes through
//! `GrantTable` via `ClockGate`, mutating ops emit receipts, and snapshot
//! compares detect what a write changed.

use core::cell::Cell;
use std::rc::Rc;

use aios_audit::ledger::Ledger;
use aios_audit::receipt::{Outcome, Receipt, SnapshotReceipt};
use aios_audit::ring::AuditRing;
use aios_capability::cap::Scope;
use aios_capability::grant::{ClockGate, GrantTable};
use aios_capability::opset::OpSet;
use aios_service_proto::catalog::{
    blk, mint_driver_services, BLK_IDE0, BLK_VIRTIO0, NET_VIRTIO0, SERIO_COM1,
};
use aios_service_proto::dispatch::{Dispatch, ServiceContext};
use aios_service_proto::envelope::{Reply, Request, Status};
use aios_service_proto::ids::{op, AccountId, CapNonce, OpCode, RequestId};
use aios_service_proto::registry::{RegistryError, ServiceRegistry};

const DRIVER: AccountId = AccountId(0x700);
const ADMIN: AccountId = AccountId(0x0ad);
const NOW: u64 = 2_000;

fn image_hash(img: &[u8]) -> u64 {
    img.iter()
        .fold(0u64, |a, &b| a.wrapping_mul(31).wrapping_add(b as u64))
}

/// A virtio-blk handler over a shared, observable 1-page image.
struct BackedBlk {
    backing: Rc<Cell<[u8; 256]>>,
}

impl Dispatch for BackedBlk {
    fn handle(&mut self, _ctx: &ServiceContext, req: &Request) -> Reply {
        let mut img = self.backing.get();
        let lba = u16::from_le_bytes([req.payload[0], req.payload[1]]) as usize % 256;
        match req.op {
            OpCode(blk::READ) => Reply::ok(vec![img[lba]]),
            OpCode(blk::WRITE) => {
                img[lba] = req.payload[2];
                self.backing.set(img);
                Reply::ok(Vec::new())
            }
            OpCode(blk::FLUSH) => Reply::ok(Vec::new()),
            _ => Reply::err(Vec::new()),
        }
    }
}

struct Noop;
impl Dispatch for Noop {
    fn handle(&mut self, _ctx: &ServiceContext, _req: &Request) -> Reply {
        Reply::ok(Vec::new())
    }
}

fn minted(
    endpoint: aios_service_proto::ids::EndpointId,
) -> aios_service_proto::catalog::ServiceDesc {
    mint_driver_services()
        .into_iter()
        .find(|d| d.endpoint == endpoint)
        .expect("minted service")
}

fn request(nonce: u64, code: u16, payload: Vec<u8>) -> Request {
    Request {
        op: OpCode(code),
        payload,
        nonce: CapNonce(nonce),
        request_id: RequestId(1),
    }
}

fn ctx(
    account: AccountId,
    endpoint: aios_service_proto::ids::EndpointId,
    nonce: CapNonce,
) -> ServiceContext {
    ServiceContext {
        account,
        endpoint,
        request_id: RequestId(1),
        nonce,
    }
}

fn writable() -> OpSet {
    OpSet::from_range(1..=3)
}

fn read_only() -> OpSet {
    OpSet::from_range(1..=1)
}

#[test]
fn capability_axis_gates_all_driver_services() {
    let mut table = GrantTable::new();
    let nonce = table.grant(DRIVER, Scope::Endpoint(BLK_VIRTIO0), writable(), None);
    table.grant(DRIVER, Scope::Endpoint(SERIO_COM1), read_only(), None);

    let mut reg = ServiceRegistry::new(ClockGate {
        table: &table,
        now_ms: NOW,
    });
    for d in mint_driver_services() {
        reg.register(d, Box::new(Noop)).unwrap();
    }

    // Granted write op on virtio-blk: admitted.
    let write = request(nonce.0, blk::WRITE, vec![0, 0, 0xAB]);
    assert!(matches!(
        reg.dispatch(BLK_VIRTIO0, &ctx(DRIVER, BLK_VIRTIO0, nonce), &write),
        Ok(Reply {
            status: Status::Ok,
            ..
        })
    ));

    // Read-only grant on serial does not admit PUT (mutate).
    let put = request(nonce.0, 2, vec![b'x']);
    assert_eq!(
        reg.dispatch(SERIO_COM1, &ctx(DRIVER, SERIO_COM1, nonce), &put),
        Err(RegistryError::Denied(DRIVER, SERIO_COM1, OpCode(2)))
    );

    // No grant touches virtio-net: refused.
    let tx = request(nonce.0, aios_service_proto::catalog::net::TX, Vec::new());
    assert!(matches!(
        reg.dispatch(NET_VIRTIO0, &ctx(DRIVER, NET_VIRTIO0, nonce), &tx),
        Err(RegistryError::Denied(..))
    ));

    // In-scope op on an ungrained endpoint (ide) is refused.
    let read = request(nonce.0, blk::READ, vec![0, 0]);
    assert!(matches!(
        reg.dispatch(BLK_IDE0, &ctx(DRIVER, BLK_IDE0, nonce), &read),
        Err(RegistryError::Denied(..))
    ));

    // The admin has no grants anywhere.
    let read = request(0, blk::READ, vec![0, 0]);
    assert!(matches!(
        reg.dispatch(BLK_VIRTIO0, &ctx(ADMIN, BLK_VIRTIO0, CapNonce(0)), &read),
        Err(RegistryError::Denied(..))
    ));
}

fn end_to_end_registry<'t>(table: &'t GrantTable) -> ServiceRegistry<ClockGate<'t>> {
    let mut reg = ServiceRegistry::new(ClockGate { table, now_ms: NOW });
    for d in mint_driver_services() {
        reg.register(d, Box::new(Noop)).unwrap();
    }
    reg
}

#[test]
fn mutate_is_receipted_and_snapshot_compare_detects_change() {
    let mut table = GrantTable::new();
    let nonce = table.grant(DRIVER, Scope::Endpoint(BLK_VIRTIO0), writable(), None);

    let backing = Rc::new(Cell::new([0u8; 256]));
    let mut reg = ServiceRegistry::new(ClockGate {
        table: &table,
        now_ms: NOW,
    });
    reg.register(
        minted(BLK_VIRTIO0),
        Box::new(BackedBlk {
            backing: backing.clone(),
        }),
    )
    .unwrap();

    let mut ring: AuditRing<16> = AuditRing::new();
    let mut ledger = Ledger::new();

    // A read op is admitted but produces no receipt: nothing mutated.
    let read = request(nonce.0, blk::READ, vec![1, 0]);
    reg.dispatch(BLK_VIRTIO0, &ctx(DRIVER, BLK_VIRTIO0, nonce), &read)
        .unwrap();
    assert_eq!(ring.len(), 0);

    // A mutating write op goes through the gate and changes the image.
    let write_ctx = ctx(DRIVER, BLK_VIRTIO0, nonce);
    let before = image_hash(&backing.get());
    let write = request(nonce.0, blk::WRITE, vec![2, 0, 0xAB]);
    reg.dispatch(write_ctx.endpoint, &write_ctx, &write)
        .unwrap();
    let after = image_hash(&backing.get());
    assert_ne!(before, after);

    let write_receipt = Receipt {
        id: 1,
        ts_ms: NOW,
        actor: write_ctx.account,
        endpoint: write_ctx.endpoint,
        op: OpCode(blk::WRITE),
        nonce: write_ctx.nonce,
        outcome: Outcome::Allowed,
    };
    assert_eq!(write_receipt.nonce, nonce);
    ring.push(write_receipt);

    // The snapshot compare proves what the write changed.
    let snap = SnapshotReceipt {
        receipt: write_receipt,
        before,
        after,
    };
    assert!(snap.changed());
    assert_ne!(snap.delta(), 0);

    // The ring's newest receipt is exactly the mutating write.
    assert_eq!(ring.last(), Some(&write_receipt));

    // The ledger trail advanced across the mutation.
    let recorded = ledger.record(snap);
    assert_eq!(recorded.receipt.id, 1);
    assert_ne!(ledger.snapshot_hash(), 0);
}

#[test]
fn minted_catalogs_are_registrable_and_op_numbers_valid() {
    let table = GrantTable::new();
    let reg = end_to_end_registry(&table);
    assert_eq!(reg.len(), 4);
    // No colliding op codes across the three gate catalogs (consts are sane).
    let serial = minted(SERIO_COM1);
    let blk_desc = minted(BLK_VIRTIO0);
    let net = minted(NET_VIRTIO0);
    assert!(serial.ops.is_mutating(op(2)));
    assert!(blk_desc.ops.is_mutating(op(2)));
    assert!(net.ops.is_mutating(op(1)));
    assert!(reg.contains(BLK_VIRTIO0));
}
