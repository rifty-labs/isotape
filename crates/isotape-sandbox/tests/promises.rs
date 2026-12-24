//! One test per promise of `docs/api.md`, "Placement", and per way around it, from inside a
//! real process that is locked. Each act is also done without the lock, where it must work:
//! otherwise its failure would prove nothing.

#[cfg(any(
    all(target_os = "linux", target_arch = "x86_64"),
    all(target_os = "macos", target_arch = "aarch64")
))]
#[path = "common/mod.rs"]
mod common;
#[cfg_attr(
    all(target_os = "linux", target_arch = "x86_64"),
    path = "promises/linux.rs"
)]
#[cfg_attr(
    all(target_os = "macos", target_arch = "aarch64"),
    path = "promises/macos.rs"
)]
#[cfg_attr(
    not(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64")
    )),
    path = "promises/none.rs"
)]
mod system;

fn main() -> std::process::ExitCode {
    system::main()
}
