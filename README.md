# AIOS

AIOS is an experimental operating system written primarily in Rust. It brings a kernel, desktop, user programs and local inference services into the same source tree. The main development target is x86-64 UEFI.

## Start here

| Area | What to explore |
| --- | --- |
| [Kernel](kernel/src/) | Scheduling, interrupts, processes, system calls and virtual memory |
| [Desktop](kernel/src/desktop/) | The desktop session inside the kernel |
| [Drivers](drivers/) and [storage](storage/) | Device support, block storage and filesystems |
| [User space](user/) and [SDK](sdk/) | Applications, message passing and inference examples |
| [Build tools](xtask/) and [tests](tests/) | Host checks, image construction and test infrastructure |

## Build the kernel

Use a development machine with Git, Bash and rustup. Clone this repository, enter its root, and install the Rust toolchain and targets declared in [rust-toolchain.toml](rust-toolchain.toml).

```sh
rustup toolchain install 1.98.0 --profile minimal --target x86_64-unknown-none --target x86_64-unknown-uefi
bash scripts/build.sh
```

The kernel embeds 34 program files from [kernel/embedded](kernel/embedded/). Their source is under [user](user/). To change the programs, read [the user build script](scripts/build-user.sh) first. It writes to the embedded directory. The SSE2 example uses a separate opt-in build.

## Snapshot scope

This public edition is based on integrated main `f2bc38a6` from December 12, 2026. The publication check covered the workspace manifests, embedded files and literal Rust file inclusions. No kernel boot or hardware run was performed for this publication. Treat this as development source. It carries no claim of hardware, graphics acceleration or game compatibility.

The [architecture notes](docs/ARCHITECTURE.md) and [roadmap](docs/ROADMAP.md) describe design goals and historical milestones. Older notes refer to internal test records that are outside this edition. See [third-party notices](THIRD_PARTY_NOTICES.md) for component attribution.
