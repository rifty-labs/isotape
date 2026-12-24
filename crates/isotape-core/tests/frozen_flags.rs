//! Alone in its file, and so in its process: it looks at V8 before and after the start.
#![cfg(target_os = "linux")]

/// Isotape changes one flag after V8 has started, see `set_late_flag` in `engine.rs`. A program that has
/// broken V8 must not be able to change any: V8 keeps them in memory that nobody can write to.
#[test]
fn nobody_can_write_to_v8s_flags_after_the_start() {
    unsafe extern "C" {
        /// `v8_flags` in V8's `src/flags/flags.h`, all of them in whole pages.
        #[link_name = "_ZN2v88internal8v8_flagsE"]
        static FLAGS: u8;
    }
    let rights = || {
        let at = (&raw const FLAGS).addr();
        let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
        let line = maps.lines().find(|line| {
            let (start, rest) = line.split_once('-').unwrap();
            let end = rest.split_once(' ').unwrap().0;
            let address = |hex| usize::from_str_radix(hex, 16).unwrap();
            (address(start)..address(end)).contains(&at)
        });
        line.unwrap().split(' ').nth(1).unwrap().to_owned()
    };
    assert_eq!(rights(), "rw-p");
    isotape_core::start_v8(|why| panic!("{why}"));
    assert_eq!(rights(), "r--p");
}
