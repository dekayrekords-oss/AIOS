# P04 • Software presentation under loss

The trusted host owns the output and the one outstanding fence. The synthetic
device gets a read-only, exact-sized staging image in one modeled domain. Its
completion is accepted only for the same output and submission. This is a
testable stand-in for the domain, mapping and interrupt decisions in
kernel/src/iommu.rs and kernel/src/msix.rs. No mapping or interrupt is installed.
The GPU stand-in, PCI and vendor hardware paths never run.

A frame has an explicit input format, pitch in words and integer scale.
Both reference and simulated outputs are centered with black borders and
zeroed high bytes. The simulated repeat-row command and scalar reference
must agree before publication. Actual kernel FramebufferSurface transfers
target a bounded allocation surrounded by guards. No physical frame buffer
is accessed. The extra reference work makes this unsuitable as a benchmark.

A supervisor advances the synthetic millisecond clock and calls complete,
reset or lock. At 16 ms a missing fence publishes the owned software snapshot
and isolates the pending staging allocation. The GPU ledger holds its charge
until a trusted simulated quiescence for the same fence. A subsequent frame
can still draw in software. A mode change discards the old image, invalidates
queued work and starts black. A lock blanks the display and is permanent on
that output. A fresh session needs a new output instance. The host process
allocator is assumed available for the bounded vectors.

The first workstation target is a 1280 by 720 software screen with a 1120 by
700 workspace. A 1024 by 768 fallback is reserved for diagnostics. Small
geometries in the stress matrix are synthetic surfaces only. A mode label
does not implement a boot policy. No accelerated driver, display discovery,
DMA safety, real interrupt ordering, power event or boot claim follows.
