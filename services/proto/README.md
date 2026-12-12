# services/proto — `aios-service-proto`

The Phase 5 service contract (ADR-0006): drivers are **capability-gated
services** speaking a typed request protocol over kernel-managed channels.

- `ids` — `AccountId`, `EndpointId`, `OpCode`, `CapNonce`, `RequestId`
- `op` — closed `OpTable` of typed operations (`Read`/`Mutate`), 256 ops max
- `frame` — 48-byte little-endian "AIPC" header + payload, validated decode
- `envelope` — `Request` / `Reply` doing IPC
- `dispatch` — `Dispatch` handler trait + `ServiceContext`
- `registry` — `ServiceRegistry` that runs the capability gate before every op
- `catalog` — well-known serial / ide(virtio-blk) / virtio-net services

`no_std` (uses `alloc`); unit-tested on host via `cargo test`. Owned by
`ao-ipc` (see `docs/AGENT_OWNERSHIP.md`).