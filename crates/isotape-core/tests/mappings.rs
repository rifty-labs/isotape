//! Alone in its file, and so in its process: it counts the memory mappings of all of it.
#![cfg(target_os = "linux")]

mod common;

use std::time::Duration;

use common::{input, program, small, string};
use isotape_core::Limits;

/// 4000 functions. The simple compiler makes about 7 KB of `f64.min` whose results are dropped, and the
/// optimizing compiler nothing. The code is jumped over, and each jump back over it brings the function closer
/// to being optimized.
const FUNCTIONS: &str = "
    const leb = (n) => { const out = []; do { const low = n % 128; n = Math.floor(n / 128); out.push(n ? low | 128 : low) } while (n); return out };
    const cat = (...parts) => Uint8Array.from(parts.flatMap((part) => [...part]));
    const section = (id, ...parts) => { const body = cat(...parts); return cat([id], leb(body.length), body) };
    const N = 4000, dropped = Array(130).fill([0x20, 1, 0x20, 1, 0xa4, 0x1a]).flat();
    const body = [1, 1, 0x7c, 3, 0x40, 2, 0x40, 0x20, 0, 0x41, 0, 0x4e, 0x0d, 0, ...dropped, 0x0b,
      0x20, 0, 0x41, 1, 0x6b, 0x22, 0, 0x41, 0, 0x4a, 0x0d, 0, 0x0b, 0x0b];
    const calls = Array.from({ length: N }, (_, i) => [0x41, 0xc0, 0xb8, 2, 0x10, ...leb(i + 1)]);
    const all = cat([0], ...calls, [0x0b]);
    const one = [...leb(body.length), ...body];
    const module = new WebAssembly.Module(cat([0, 97, 115, 109, 1, 0, 0, 0],
      section(1, [2, 0x60, 0, 0, 0x60, 1, 0x7f, 0]), section(3, leb(N + 1), [0], Array(N).fill(1)),
      section(7, [1, 1, 102, 0, 0]), section(10, leb(N + 1), leb(all.length), all, ...Array(N).fill(one))));
    new WebAssembly.Instance(module).exports.f();
    'done'";

/// V8 would give back the pages of each function it has optimized, and each gap is a mapping: 90,000 for five
/// programs. Linux often allows a process 65,530, and V8 ends it when there are no more.
#[test]
fn optimized_functions_leave_no_gaps() {
    let mappings = || {
        let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
        maps.lines().count()
    };
    let limits = Limits {
        cpu_time: Duration::from_secs(60),
        wall_time: Duration::from_secs(60),
        heap_bytes: 128 << 20,
        ..small()
    };
    let code = "export default (script) => (0, eval)(script)";
    let runs = program(code)
        .limits(limits)
        .input(input(&string(FUNCTIONS)));
    let running = common::start(runs).unwrap();
    let ended = running.end();
    let left = mappings();
    running.gone();
    ended.assert_value("\"done\"");
    assert!(left < 1000, "{left} mappings");
}
