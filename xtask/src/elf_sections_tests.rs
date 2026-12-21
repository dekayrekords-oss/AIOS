//! Host wiring for the kernel ELF section parser.
#[path = "../../kernel/src/elf_validate.rs"]
mod validate;
use validate::ImageError;

#[path = "../../kernel/src/elf_sections.rs"]
mod elf_sections;
