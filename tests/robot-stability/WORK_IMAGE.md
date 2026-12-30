# Separate memory workspace profile

This test package retains the original host disk. It also builds a different disk and UEFI binary in a separate runner directory. Both contain the same set of 34 embedded programs, including the preserved SSE2 fixture. The stock package never receives the workspace changes. Use the matching receipt to identify each disk.

The extra binary branches after ordinary initialization, before the normal shell or desktop starts, only for the profile in PATH.md. It uses the kernel's existing BSP input service and IRQ12 ring, the existing PMM pixel provider and the locked software framebuffer. It does not forward keys to a shell. After explicit exit or fault it drains ownership, attempts to clear the original display and parks the BSP. A replacement display is never targeted for cleanup. A failed display can retain previous pixels. This is a dedicated disposable session and does not erase memory securely.

The profile reserves 48 MiB for the heap and 256 guarded stack pages for the BSP body. The extra reserves apply to that separate binary including any unselected path in it. Its exact stack high-water mark, idle polling cost, frame timing, heap pressure and boot feasibility still need measurement. It is independent of the earlier robot timing image. The desktop sample files, edits and drawings live only in memory. The release channel, real devices, guest execution, live models and mounted volumes are out of scope.

Host verification recompiles the owner and tests the real queue and workspace with simulated ports and display, reconstructs isolated source from the stock build with exact before and after hashes, links all dependencies offline, inventories every program inside the second kernel, builds the second disk twice and compares the firmware and driver notices on readback. A build is never evidence of boot.

The separate profile and both owner test modes use Rust 1.100.0. Their disposable source uses the new atomic try_update name with the original ordering and closures. All input and output digests are checked. The ordinary tree remains compatible with its pinned toolchain.
