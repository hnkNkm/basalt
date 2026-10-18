# Repository Guidelines

## Project Overview

A hobby x86_64 OS written from scratch in Rust: UEFI boot loader, freestanding higher-half kernel, ring-3 demo programs, and a CUI shell on the GOP framebuffer. Built and tested on Apple Silicon macOS with Nix + QEMU (TCG).

Scope is intentionally narrow:

- Single CPU core, no scheduler, one user process at a time.
- Read-only FAT16/FAT32 over a polling AHCI driver; no filesystem writes, no networking.
- Only external crates: `uefi` (boot protocol calls), `font8x8` (glyphs), `spin` (locks). Page tables, allocators, interrupts, and device drivers are hand-written.

## Architecture & Data Flow

Cargo workspace with four crates:

| Crate | Target | Role |
| --- | --- | --- |
| `boot` | `x86_64-unknown-uefi` | UEFI application `boot.efi`; loads `\kernel.elf`, builds the final address space, jumps to the kernel |
| `kernel` | custom `x86_64-os` | `no_std` freestanding kernel: memory, interrupts, drivers, shell, ring-3 support |
| `user` | custom `x86_64-user` | Ring-3 demos `hello`, `crash`, `probe`, `echo`; shared `ulib` syscall wrappers |
| `common` | host-agnostic `no_std` lib | `BootInfo`/`MemEntry` ABI, address constants, and syscall numbers/fd constants shared by boot, kernel + user |

Boot/kernel handoff:

1. OVMF boots `EFI/BOOT/BOOTX64.EFI` from the FAT image.
2. `boot/src/main.rs` gets the GOP framebuffer, reads `\kernel.elf` from the ESP, parses ELF64 `PT_LOAD` segments (`boot/src/elf.rs`), and copies them into one UEFI allocation (physical placement is chosen by firmware; link-time physical base is 1 MiB).
3. `boot/src/page.rs` builds new tables before `ExitBootServices`: kernel mapped at its virtual link base `0xffffffff80100000`, all RAM at `PHYSMAP_BASE` (`0xffff800000000000`) with 2 MiB pages, framebuffer 1:1 with `PCD|NX`, boot stack, `BootInfo` at `BOOTINFO_VIRT`.
4. Final UEFI memory map is compacted into `BootInfo`; `boot` switches CR3/RSP and jumps to the kernel entry with `rdi`/`rcx` = `&BootInfo`.

Kernel initialization order is fixed in `kernel/src/main.rs::kernel_main`:

`serial` → `console` → `gdt` + `idt` → `frames` (bitmap from UEFI memory map) → `heap` (lazy 4 KiB mappings) → `process` (process stacks and state) → `irq` (PIC remap, PIT 100 Hz, `sti`) → `ahci` → `fat` → `shell`.

Data paths:

- Physical memory is reached through the physmap alias (`PHYSMAP_BASE + phys`); never dereference raw physical addresses.
- `print!` mirrors output to COM1 and the framebuffer (`kernel/src/print.rs`); serial is the authoritative test channel.
- Keyboard: IRQ1 pushes scancodes into an SPSC ring (`kernel/src/keyboard.rs`); the shell polls it, and a blocking `read(0)` sleeps with `sti`/`hlt` while polling the same ring.
- `run <file>...`: load each ELF via FAT into a free slot (max 4) → build a user PML4 sharing only kernel PML4 slots 256/511 → map segments RX/RW+NX, user stack, framebuffer → synthesize a user `InterruptFrame` at the top of that slot's kernel stack. `run` then enters `scheduler_start` and blocks until every slot is dead.
- Scheduler: fixed 4-slot table (`Process { state, pml4, fds, heap_base/brk/stack_low, kstack, frame_rsp }`) plus `current` (`NO_CURRENT` while the shell runs). Each slot owns a 32 KiB kernel stack at `KERNEL_STACK_TOP - slot*0x20000` in the shared PML4[511] window. IDT stubs push a full frame, call `handle_interrupt`, then reload RSP from its return value before popping and `iretq`; the scheduler saves the current frame RSP and returns the next slot's. IRQ0 sends EOI, ticks, and round-robins only for ring-3 frames; a ring-0 frame is never preempted (it may hold heap/console/FAT/AHCI locks or per-slot `&mut` state), so a process blocked in `fd::read` keeps the CPU until read returns or it exits. No switch when no other Runnable slot exists. Exit or a ring-3 fault marks the slot Dead and switches to the next Runnable; when none remain, `finish_scheduler` restores the shell boot-stack rsp/CR3 and kernel DS/ES/FS/GS, `cleanup_all_dead` frees every non-Free slot (user AS, kstack PTEs/frames, fds) on the boot stack, `sti`, and returns into `run`.
- Syscalls (`int 0x80`): ABI v2 — `rax` = number, `rdi`/`rsi`/`rdx` = args 1/2/3, return in `rax`, `u64::MAX` = error, `read` EOF = 0. Implemented: `exit` (0), `write` (1), `read` (2), `open` (3), `close` (4), `lseek` (5), `brk` (6). The constants live in `common/src/lib.rs`.
- File descriptors: each process slot owns a 16-slot `FdTable` (`kernel/src/fd.rs`). Creation installs fds 0/1/2; slot cleanup resets the table (freeing FAT `Vec`s). FAT descriptors are read-only snapshots (1 MiB cap). `read(0)` blocks until a newline/full buffer; `write` accepts fd 1/2; `lseek` is FAT-only. `fds()` resolves to the current slot.
- User pointers are translated by walking page tables, never dereferenced directly. `process::copy_to_user`/`copy_from_user`/`copy_cstr_from_user` validate the entire range with `translate_user` (PRESENT|USER at every level) before copying through the physmap; a rejected pointer emits no bytes.
- Demand paging: `brk` (6) only moves a page-aligned break inside the fixed heap window `0x2000_0000`–`0x2400_0000` (64 MiB); `brk(0)` queries, no frames are mapped by the call. `process::try_demand_page` resolves ring-3 not-present faults (error P=0, U=1) for `[heap_base, brk)` and for stack addresses below `stack_low` but at/above `USER_STACK_FLOOR` (initial 8 pages minus at most 64 more = 256 KiB growth). It allocates a zeroed frame, maps it `PRESENT|WRITABLE|USER|NX` with `map_user` into the active user PML4, `invlpg`s the page and returns so the stub's `iretq` retries. Protection faults, address 0, supervisor faults and out-of-window addresses keep the fatal `process: fault` path; OOM/mapping failure logs and kills, never panics.

Fixed addresses live in `common/src/lib.rs`, `kernel/src/heap.rs`, `kernel/src/process.rs`, and `kernel/src/ahci.rs`. Do not move them without updating every user.

## Key Directories

```text
boot/src/        UEFI loader: main.rs (handoff), page.rs (tables), elf.rs, serial.rs
kernel/src/      Flat module-per-subsystem layout:
                 main.rs, heap.rs, frames.rs, paging.rs, memfuncs.rs
                 gdt.rs, idt.rs, exceptions.rs, irq.rs, pic.rs, pit.rs, port.rs
                 keyboard.rs, serial.rs, console.rs, print.rs, rtc.rs
                 ahci.rs, fat.rs, elf.rs, process.rs, fd.rs, syscall.rs, shell.rs
common/src/      BootInfo/MemEntry ABI constants
user/src/        lib.rs = shared `ulib` syscall library; main.rs = `hello`; bin/ = `crash`, `probe`, `echo`, `heap`, `fdtest`, `spin_a`, `spin_b`
scripts/         build.sh, run.sh, test.sh, demo.txt (payload copied onto the FAT image)
```

## Development Commands

Always run inside the Nix dev shell; scripts require `OVMF_CODE`/`OVMF_VARS`, which only the shell sets.

```sh
nix develop                 # or `direnv allow` once
scripts/build.sh            # builds all crates, writes build/os.img
scripts/run.sh              # interactive QEMU window, serial to stdio
scripts/test.sh             # headless QEMU + serial-log assertions (~4 min timeout)
```

Non-interactive equivalents:

```sh
nix develop -c scripts/build.sh
nix develop -c scripts/run.sh
nix develop -c scripts/test.sh
```

Raw cargo builds are possible but need the target search path and unstable flags:

```sh
RUST_TARGET_PATH="$PWD/kernel:$PWD/user" cargo build --release -p kernel --target x86_64-os
RUST_TARGET_PATH="$PWD/kernel:$PWD/user" cargo build --release -p user --target x86_64-user
cargo build --release -p boot --target x86_64-unknown-uefi
```

`.cargo/config.toml` already sets `RUSTC_BOOTSTRAP=1` and `build-std`; `scripts/build.sh` sets `RUST_TARGET_PATH` for both custom targets. Prefer the script — building `user` without the `user` path fails to find `x86_64-user.json`.

Build outputs go to `target/` and `build/`; both are ignored. There is no `cargo run`, `cargo test`, Makefile, CI config, rustfmt config, or clippy config. Do not invent lint/test commands.

## Code Conventions & Common Patterns

- Every binary starts with `#![no_std]` and `#![no_main]`; `extern crate alloc` only where `Vec`/`String` are used.
- One subsystem per flat module with a top-of-file `//!` doc comment explaining the hardware contract or invariant. Add new kernel subsystems as `kernel/src/<name>.rs` plus `mod <name>;` in `main.rs`.
- Errors:
  - User-triggerable failures return `Option`/`Result` and print a lowercase-prefixed message: `"ls: cannot read directory ..."`, `"fat: not mounted"`, `"syscall: unknown syscall {}"`. Examples: `elf::parse -> Result<_, &'static str>`, `ahci::read_lba -> bool`, `fat::list -> Option<Vec<_>>`.
  - Invariant violations panic with a domain prefix: `expect("paging: out of frames ...")`, `panic!("paging: remap of already-mapped page ...")`.
  - The boot loader uses `expect("boot: ...")` for unrecoverable firmware/setup failures.
- Output: use `print!`/`println!` from `kernel/src/print.rs` so serial and framebuffer stay in sync. In panic paths use `console::try_write_str` to avoid deadlocking on the console lock.
- Concurrency:
  - `spin::Mutex` for heap/console (`static HEAP`, `static CONSOLE`).
  - Atomics for IRQ-shared state: PIT ticks (`AtomicU64`), keyboard ring indices (`AtomicUsize`), readiness flags (`AtomicBool`).
  - Single-threaded mutable state has no lock: `frames::FRAMES` and `process::SCHED` are `UnsafeCell` cells (`SchedCell`) reached through a private raw-pointer accessor, while `fat::FAT`/`FAT_CACHE`/`BOUNCE` and the asm-written `process::SHELL_RSP`/`SHELL_CR3` are `static mut` read via `&raw const`/`&raw mut` — never through a plain `static mut` reference. This is justified by the single-core kernel and the documented IF/CR3 assumptions; do not add locks without revisiting them.
- Unsafe/memory:
  - All hardware access is `unsafe`; use `read_volatile`/`write_volatile` for MMIO and `Port` for PIO.
  - Access physical memory only via the physmap alias. DMA buffers must come from the frame allocator.
  - IRQ handlers and teardown paths must not allocate. The one interrupt-context allocation is the ring-3 page-fault demand path, which runs with IF=0 and touches only the frame allocator (`frames` is lock-free by design). `finish_scheduler`/`cleanup_all_dead` document the teardown ordering (kernel CR3 first, then boot-stack rsp, then free every dead slot); preserve it. Cleanup only deallocates.
- ABI/layout:
  - `#[repr(C)]` for shared structs. `Process` is a scheduler slot; no assembly depends on its field offsets. IDT stubs hand over the typed `idt::InterruptFrame` (`CpuRegs` + error code + iretq fields); its layout is pinned by `const` `offset_of!` assertions in `idt.rs` and consumed through the typed struct in `exceptions.rs`/`process.rs`. Changing stub assembly or these structs requires updating the assertions.
  - New descriptors/TSS fields use `#[repr(C, packed)]` and the raw hardware layout.
- Inline assembly: use explicit `options(...)` (`nomem`, `nostack`, `preserves_flags`, `noreturn`) as done in `port.rs`, `irq.rs`, and the IDT stubs.
- Naming: modules are lowercase singular; init functions are `init`; interrupt entry points are `on_*` (`on_tick`, `on_irq`, `on_page_fault`, `on_syscall`); hardware constants are `SCREAMING_SNAKE_CASE`; selectors end in `_SEL`.
- The user ABI is shared: numbers/flags live in `common/src/lib.rs`, and `user/src/lib.rs` (`ulib`) re-exports them. Bump both kernel dispatch and `ulib` together when changing the ABI.
- README is Japanese; source comments/doc comments are English. Follow the existing style in the file you touch.

## Important Files

| Path | Why it matters |
| --- | --- |
| `Cargo.toml` | Workspace members and release profile (`panic = "abort"`, thin LTO) |
| `.cargo/config.toml` | Per-target linker args, `RUST_TARGET_PATH`, `build-std` |
| `kernel/x86_64-os.json`, `user/x86_64-user.json` | Custom targets: `rust-lld`, soft float/no SSE, redzone disabled |
| `kernel/linker.ld`, `user/link.ld` | Kernel virtual link base `0xffffffff80100000` (physical base 1 MiB); user fixed at `0x400000` |
| `boot/src/main.rs` | Complete boot handoff and memory plan |
| `kernel/src/main.rs` | Initialization order and panic handler |
| `common/src/lib.rs` | `BootInfo` ABI, fixed virtual addresses, syscall numbers and fd/seek constants |
| `kernel/src/process.rs` | Scheduler slots, user address spaces, ring-3 entry, frame switching, `brk`/demand faults, user-pointer copy helpers (highest-risk file) |
| `kernel/src/fd.rs` | Per-process 16-slot fd table: std fds, FAT snapshots, blocking stdin read, seek/close |
| `kernel/src/frames.rs` | Frame bitmap allocator; lock-free/single-core, also used by the IF=0 demand-fault path |
| `kernel/src/idt.rs`, `kernel/src/exceptions.rs` | Stub frame layout, frame-RSP dispatch, fault routing, ring-3 demand-paging entry |
| `user/src/lib.rs` | `ulib`: shared `int 0x80` wrappers/constants for all ring-3 binaries |
| `scripts/build.sh` | Authoritative build + FAT image assembly |
| `scripts/test.sh` | Authoritative QA contract (serial markers) |
| `flake.nix` | Pinned toolchain, QEMU, mtools, X64 OVMF cross-build |

## Runtime/Tooling Preferences

- Nix flake only (no Homebrew, no global npm/cargo installs). `flake.nix` is pinned to `aarch64-darwin`; other hosts require editing `system` and the OVMF build.
- Rust is `stable.latest` from rust-overlay with targets `x86_64-unknown-uefi` and `x86_64-unknown-none`, plus `rust-src`/`llvm-tools`.
- Custom targets rely on `RUSTC_BOOTSTRAP=1` for `-Zunstable-options` and `build-std` (`core`, `compiler_builtins`, `alloc`).
- QEMU invocation is fixed: `-machine q35 -cpu max -m 512M -nic none`, OVMF pflash drives, raw `build/os.img`. Interactive mode uses `-serial stdio`; test mode uses `-display none -serial file:serial.log -monitor stdio`.
- `scripts/run.sh` creates a writable `build/VARS.fd` once from `OVMF_VARS`; delete it to reset NVRAM.
- Ignored artifacts: `target/`, `build/`, `serial.log`, `dbg-serial.log`, `dbg2-serial.log`, `qemu-trace.log`, `.direnv/`. Treat logs as disposable.

## Testing & QA

There is no unit-test harness (`cargo test` cannot run these bare-metal targets). QA is end-to-end: `scripts/test.sh` builds, boots headless, types commands through QEMU's monitor `sendkey`, then asserts on `serial.log`.

Current assertions:

- Boot banner (`[os] kernel`), shell prompt (`ready. Type`), and `> clear` line echo.
- `ls` shows `KERNEL.ELF`; `cat demo.txt` prints `hello from the ESP`; `cat /demo.txt` accepts a leading slash.
- `date: 20...` format; no `EXCEPTION` anywhere.
- Built-ins: `help` prints `commands:`, `version` prints `os 0.1.0`, and `ls efi/boot` shows `BOOTX64.EFI`.
- Negative paths: `cat no-such-file` and `run no-such-file` report `no such file`; `bogus` reports `unknown command`.
- `run hello.elf` prints `hello from user mode`, and the shell prints `up ...` afterwards.
- `run probe.elf` prints `run: loaded 'probe.elf'` then `probe: no leak`; `probe: LEAK` never appears.
- `run echo.elf` blocks on stdin: after a warm-up run absorbs one-time heap growth, sending `hello` + Enter yields `run: loaded 'echo.elf'` -> `hello` -> the next prompt, and `meminfo` free-frame counts before and after the measured run match.
- `run heap.elf` prints `heap: ok`; after a warm-up run absorbs one-time heap growth, `meminfo` free-frame counts before and after the measured run match.
- `run fdtest.elf` prints `fdtest: ok` (open/read/lseek/close plus error paths); after a warm-up run, `meminfo` free-frame counts before and after the measured run match.
- `run spin_a.elf spin_b.elf` loads both ring-3 processes, prints interleaved `A`/`B` markers with at least one A->B and one B->A transition, then `spin A done`/`spin B done` and the prompt; after a warm-up, `meminfo` free-frame counts before and after the measured multi-run match.
- After `clear`, uptime still produces output.
- Leak check: three `meminfo` free-frame counts across `run`/`exit` cycles must be identical.
- `run crash.elf` logs `process: fault`, and `echo alive` works afterwards.

To add a case:

1. Add a `run_cmd "..."` call to `drive_shell`; it types the keys (space = `spc`, dot = `dot`, slash = `slash`, minus = `minus`) and polls for the next `> ` prompt, so no fixed sleeps are needed. For a program that blocks on stdin (see `echo.elf`), use `run_interactive CMD READY_PATTERN INPUT` instead.
2. Add a `grep`/`awk` assertion that fails with `test: FAIL - ...` and sets `status=1`. Use `awk` when ordering matters (see the existing `up`-after-`hello` checks).
3. Boot and per-command waits are bounded by `BOOT_TIMEOUT` and `PROMPT_TIMEOUT`; `run_cmd CMD [TIMEOUT]` takes an explicit per-command bound (the spin multi-run uses `SPIN_TIMEOUT`). Keep the whole run under `TOTAL_TIMEOUT` (240 s). `test.sh` deletes `serial.log` and rebuilds first.

Failure prints the full `serial.log` and QEMU's monitor log. For interactive debugging use `scripts/run.sh`; for lower-level traces run QEMU manually with `-d int,cpu_reset -D qemu-trace.log`.

Do not commit `serial.log` or other trace artifacts. There is no coverage tooling, and no expectation to add Rust unit tests for hardware-facing code — extend the serial assertions instead.
