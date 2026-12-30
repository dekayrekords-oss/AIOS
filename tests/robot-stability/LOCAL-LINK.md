# First network service contract

This host fixture has no network I/O. A supervisor owns the link and selects
one principal for one HTTPS status request at desk.test. No arbitrary host,
path, HTTP verb, service discovery or redirect is available. Clients see a
borrowed session, an opaque request ticket and five bytes on success.

The archived virtio-net port paired receive and transmit buffers. Its smoltcp
layer used a nonblocking socket pool. Here, transmit credits are capped at two
and reply reservations at four. A request acquires both before acceptance.
The link copies the route and owns the result. Cancel, reaping, changing
principal and losing the lease reclaim outstanding reservations. An Arc
allocation binds every permit and ticket to this service instance. Old tickets
keep that identity allocated. Epochs and request counters use checked addition.
These are safe Rust API boundaries in a process, not kernel credentials.

Only the current tree's pure discovery, offer, query and answer helpers are
compiled through an exact-source test shim. No MMIO, DMA, PCI, interrupts,
kernel sockets or system resolver participate. A simulated peer offers
192.0.2.20 with a sixty-second lease and a trusted acknowledgement. The mock
poller accepts a fixed DNS A reply for 192.0.2.7. Other answers never reach TLS.
The one-request poll models cancellation and deadline checks before service and
before retrieval. It does not preempt an in-progress synchronous C call.

OpenSSL 3 connects two in-process [memory endpoints](https://docs.openssl.org/3.0/man3/BIO_s_bio/)
with bounded buffers. Fresh keys never leave the fixture. Only the fixture
root is trusted for a positive case. The client checks the chain, [expected
name](https://docs.openssl.org/3.0/man3/SSL_set1_host/) and
[verification time](https://docs.openssl.org/3.0/man3/X509_VERIFY_PARAM_set_flags/)
at 2026-01-01 UTC. The handshake is bounded and the only successful response
is the exact status fixture. No HTTP parser for arbitrary origins, revocation
list, public CA policy, wall clock, DHCP server, live TCP, driver or guest is
qualified. Link timeouts are measured in synthetic monotonic milliseconds.
