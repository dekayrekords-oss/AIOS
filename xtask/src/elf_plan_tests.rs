//! Host wiring for the kernel ELF page planner.
#[path = "../../kernel/src/elf_validate.rs"]
mod validate;
use validate::{ImageError, Seg};

mod mm {
    pub const PAGE_SIZE: u64 = 4096;
    pub const USER_IMAGE_WINDOW_PAGES: u64 = 4096;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct UserPageFlags(u8);
impl UserPageFlags {
    const RX: Self = Self(1);
    const RW: Self = Self(2);
    const RO: Self = Self(3);
}

#[path = "../../kernel/src/elf_plan.rs"]
mod elf_plan;
