//! The V8 of the `v8` crate lacks fixes that ours has: docs/v8-bump.md.

/// Goes red if a build finds another V8, such as one left from before in `target/`, or does not read our settings.
/// It sees the number, and not whether it is the build with pointer compression.
#[test]
fn v8_is_the_one_that_isotape_builds() {
    let settings = include_str!("../../../.cargo/config.toml");
    let (_, tag) = settings
        .split_once("\nRUSTY_V8_MIRROR_TAG = \"v8-")
        .unwrap();
    let ours = tag.split(['"', '-']).next().unwrap();
    assert_eq!(isotape_core::v8_version(), format!("{ours}-rusty"));
}
