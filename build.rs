//! Build script: defines the engine's target-capability `cfg` aliases, so the
//! many items gated on "this target has the x86-64 JIT backend" name one
//! condition instead of repeating its parts.
//!
//! - `jit_x64`: the x86-64 machine-code JIT (`src/jit.rs`, `src/jit/`, and
//!   the VM's JIT tier) can run on this target: x86-64 on Linux, Windows or
//!   macOS (the emitted code uses the System V calling convention on all of
//!   them, see `src/jit.rs`).
//! - `jit_a64`: the AArch64 backend (`src/jit/a64*.rs`) can run on this
//!   target: AArch64 on Linux or macOS.
//! - `jit_native`: either backend can run here, so the JIT maps and calls
//!   native code (`jit_x64` or `jit_a64`).
//! - `sigaction_abi`: the C library's `struct sigaction` layout is known
//!   here (`src/host/signals.rs`): Linux on x86, x86-64, ARM, AArch64,
//!   RISC-V 64, LoongArch 64 and PowerPC (32 / 64), Apple systems, FreeBSD,
//!   DragonFly, NetBSD and OpenBSD.
//!
//! Every use still adds its own feature condition (`feature = "jit"` or
//! `feature = "alloc"`); these aliases only describe the target.

fn main() {
    println!("cargo::rustc-check-cfg=cfg(jit_x64)");
    println!("cargo::rustc-check-cfg=cfg(jit_a64)");
    println!("cargo::rustc-check-cfg=cfg(jit_native)");
    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let x64 = arch == "x86_64" && matches!(os.as_str(), "linux" | "windows" | "macos");
    let a64 = arch == "aarch64" && matches!(os.as_str(), "linux" | "macos");
    if x64 {
        println!("cargo::rustc-cfg=jit_x64");
    }
    if a64 {
        println!("cargo::rustc-cfg=jit_a64");
    }
    if x64 || a64 {
        println!("cargo::rustc-cfg=jit_native");
    }
    // `sigaction_abi`: this target's C `struct sigaction` layout is known
    // (`src/host/signals.rs`), so OS signals can be caught.
    println!("cargo::rustc-check-cfg=cfg(sigaction_abi)");
    let vendor = std::env::var("CARGO_CFG_TARGET_VENDOR").unwrap_or_default();
    let linux_generic = os == "linux"
        && matches!(
            arch.as_str(),
            "x86_64"
                | "x86"
                | "aarch64"
                | "arm"
                | "riscv64"
                | "loongarch64"
                | "powerpc"
                | "powerpc64"
        );
    let bsd = matches!(os.as_str(), "freebsd" | "dragonfly" | "netbsd" | "openbsd");
    if linux_generic || vendor == "apple" || bsd {
        println!("cargo::rustc-cfg=sigaction_abi");
    }
    println!("cargo::rerun-if-changed=build.rs");
}
