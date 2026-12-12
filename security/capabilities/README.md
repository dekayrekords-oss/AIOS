# security/capabilities — `aios-capability`

The Phase 5 **capability axis for driver access** (ADR-0006): a grant sits on
`(account × endpoint × op-set × lifetime)` and carries a monotonic `nonce`.
The kernel (and `ServiceRegistry`) re-queries `GrantTable::check` before every
op — capability is code, never an LLM, and revocation is immediate because
there is no per-session trust.

- `opset` — 256-bit `OpSet` covering a service's declared `OpTable`
- `cap` — `Capability` (scope `Endpoint(id)`, ops, deadline)
- `grant` — `GrantTable`: `grant`/`check`/`revoke`, monotonic nonces,
  `ClockGate` (adapts the table to `aios_service_proto::CapabilityGate`)

`no_std` (uses `alloc`); unit-tested on host. Owned by `ao-root-caps`
(see `docs/AGENT_OWNERSHIP.md`, `docs/SECURITY_MODEL.md`).