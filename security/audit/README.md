# security/audit — `aios-audit`

The Phase 5 audit journey (ADR-0006): every **mutating** driver op emits a
`Receipt` (actor, endpoint, op, grant nonce, timestamp); block writes that can
be compared emit `SnapshotReceipt` with before/after hashes, proving exactly
what changed and which capability authorized it. Phase 8/11/17 widen the same
types to sessions, agents, and `/admin`.

- `receipt` — `Receipt`, `Outcome`, `SnapshotReceipt` + snapshot compare
- `ring` — fixed-size `AuditRing<N>` (bounded, wrap-order preserved)
- `ledger` — append-only `Ledger` with a folding snapshot hash

`no_std` (uses `alloc`); unit-tested on host. Owned by `ao-audit`
(see `docs/AGENT_OWNERSHIP.md`, `docs/SECURITY_MODEL.md`).