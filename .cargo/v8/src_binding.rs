// What Rust knows of V8's types and functions, made by bindgen while V8 was built. Both files are from the release that
// `config.toml` names, unchanged: docs/v8-bump.md. The builds with and without pointer compression have the same.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
include!("src_binding_x86_64-unknown-linux-gnu.rs");
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
include!("src_binding_aarch64-apple-darwin.rs");
