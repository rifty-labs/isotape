//! THROWAWAY. The memory of each process named, in bytes and added up: `ri_phys_footprint` on macOS, private pages and page tables on Linux.
#[cfg(target_os = "macos")]
fn of(process: i32) -> u64 {
    unsafe extern "C" {
        fn proc_pid_rusage(process: i32, flavor: i32, into: *mut u64) -> i32;
    }
    // `rusage_info_v0`: an uuid of 16 bytes, then numbers of 8 bytes. The footprint is the 8th of them.
    let mut about = [0u64; 64];
    // SAFETY: with flavor 0 the kernel writes 96 bytes, and there is room for 512.
    let answer = unsafe { proc_pid_rusage(process, 0, about.as_mut_ptr()) };
    assert_eq!(answer, 0, "{}", std::io::Error::last_os_error());
    about[2 + 7]
}
#[cfg(target_os = "linux")]
fn of(process: i32) -> u64 {
    let status = std::fs::read_to_string(format!("/proc/{process}/status")).unwrap();
    let kib = ["RssAnon:", "VmSwap:", "VmPTE:"].map(|name| {
        let line = status.lines().find_map(|line| line.strip_prefix(name)).unwrap();
        line.split_whitespace().next().unwrap().parse::<u64>().unwrap()
    });
    kib.iter().sum::<u64>() * 1024
}
fn main() {
    println!("{}", std::env::args().skip(1).map(|one| of(one.parse().unwrap())).sum::<u64>());
}
