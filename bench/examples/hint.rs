//! Throwaway: one row of the comparison, in a process of its own. Prints ns per program: wall, cpu.
use std::sync::mpsc;
use std::time::{Duration, Instant};

use isotape_core::{Limits, Lost, Outlet, Program};
use isotape_protocol::Violation;

struct End(mpsc::Sender<Vec<u8>>);

impl Outlet for End {
    fn call(&self, _: u32, _: &mut Vec<u8>) {
        unreachable!();
    }
    fn leaving(&self, _: Lost) {
        eprintln!("lost");
        std::process::abort();
    }
    fn worn_out(&self) {}
    fn ended(&self, body: Vec<u8>) {
        self.0.send(body).unwrap();
    }
    fn broken(&self, violation: Violation) -> ! {
        panic!("{violation}");
    }
}

const SMALL: &str = "export default 1 + 1";
const JSON_TEXT: &str = "export default JSON.parse(JSON.stringify(
    Array.from({ length: 1000 }, (_, i) => ({ i, name: 'n' + i })))).length";
const LARGE: &str = "let sum = 0;
    for (let i = 0; i < 400; i++) sum += new Array(32768 * (1 + i % 4)).fill(i + 0.5).length;
    export default sum";
// The least work for each byte.
const COPIES: &str = "const from = [1, 2, 3, 4].map(it => new Array(32768 * it).fill(1.5));
    let sum = 0;
    for (let i = 0; i < 400; i++) sum += from[i % 4].slice().length;
    export default sum";

fn bench(name: &str) -> String {
    let report = include_str!("../scenarios/sales-report.js");
    let order = format!("({})({})", include_str!("../scenarios/price-order.js"), include_str!("../scenarios/order.json"));
    format!("export default JSON.stringify({})", if name == "bench-order" { order.as_str() } else { report })
}

fn run(program: &Program) {
    let (end, ended) = mpsc::channel();
    drop(isotape_core::start(program.clone(), End(end)).unwrap());
    let body = ended.recv().unwrap();
    assert_eq!(body[0], 0, "{}", body.escape_ascii());
    // Gone with its isolate.
    ended.recv().unwrap_err();
}

fn cpu() -> Duration {
    let mut time = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: writes into a local.
    unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut time) };
    Duration::new(time.tv_sec as u64, time.tv_nsec as u32)
}

/// Each of `threads` runs the program `times` times, one after another.
fn round(program: &Program, threads: usize, times: usize) {
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| (0..times).for_each(|_| run(program)));
        }
    });
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (source, times): (String, usize) = match args[1].as_str() {
        "small" => (SMALL.into(), 500),
        "json" => (JSON_TEXT.into(), 300),
        "bench-order" => (bench("bench-order"), 300),
        "bench-report" => (bench("bench-report"), 20),
        "large" => (LARGE.into(), 8),
        "copies" => (COPIES.into(), 12),
        other => panic!("{other}"),
    };
    let threads = match args[2].as_str() {
        "1" => 1,
        _ => std::thread::available_parallelism().unwrap().get(),
    };
    isotape_core::start_v8(|why| panic!("{why}"));
    let program = Program::new(source).limits(Limits {
        wall_time: Duration::from_secs(60),
        cpu_time: Duration::from_secs(60),
        ..Limits::default()
    });
    round(&program, threads, times.div_ceil(5));
    let (wall, before) = (Instant::now(), cpu());
    round(&program, threads, times);
    let (wall, cpu) = (wall.elapsed(), cpu() - before);
    println!("{} {}", wall.as_nanos() / times as u128, cpu.as_nanos() / (times * threads) as u128);
}
