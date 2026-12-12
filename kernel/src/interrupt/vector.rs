//! Interrupt vector allocation.
//!
//! The dynamic bitmap allocator that used to live here was deleted: the kernel
//! deliberately allocates its vectors statically, as one authoritative
//! [`VECTOR_MAP`](crate::arch::x86_64::smp::VECTOR_MAP)-owned table verified at
//! compile time (pairwise-distinct assertion) and again at boot
//! (`verify_vector_map`). A runtime allocator handing out vectors from 48 up
//! contradicts that design; every consumer claims a fixed, checked vector
//! instead. If dynamic allocation is ever wanted (e.g. a device with many
//! MSI-X vectors), that is a new package: the consumer would have to reconcile
//! it with `VECTOR_MAP` first.
