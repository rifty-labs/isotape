//! Alone in its file, and so in its process: it wears the process out.
#![cfg(feature = "ptrcomp")]

mod common;

use std::sync::mpsc;
use std::time::Duration;

use common::{Ended, Outcome, program, small};
use isotape_core::{Limits, Lost, Outlet, Program};
use isotape_protocol::Violation;

#[derive(Debug, PartialEq)]
enum Said {
    WornOut,
    Ended(Outcome),
}

struct Line(mpsc::Sender<Said>);

impl Outlet for Line {
    fn call(&self, _: u32, _: &mut Vec<u8>) {
        unreachable!("no host functions");
    }
    fn leaving(&self, _: Lost) {
        eprintln!("a program was lost");
        std::process::abort();
    }
    fn worn_out(&self) {
        self.0.send(Said::WornOut).unwrap();
    }
    fn ended(&self, body: Vec<u8>) {
        self.0
            .send(Said::Ended(Ended::read(&body).outcome))
            .unwrap();
    }
    fn broken(&self, violation: Violation) -> ! {
        panic!("{violation}")
    }
}

/// All that is said of `program`, until its isolate is gone.
fn run(program: Program) -> Vec<Said> {
    let (said, hears) = mpsc::channel();
    let run = isotape_core::start(program, Line(said)).unwrap();
    drop(run);
    hears.iter().collect()
}

/// V8 remembers each pair of a signature that is imported and a number of parameters of the function that is
/// given for it, once for the process, and never forgets one. This makes 1.2 million of them, 100 MiB and more,
/// others for each `round`. The types are always the same.
fn pairs(round: usize) -> String {
    format!(
        "const leb = (n) => {{ const out = []; do {{ const low = n % 128; n = Math.floor(n / 128); out.push(n ? low | 128 : low) }} while (n); return out }};
         const N = 20000, types = leb(N), imports = leb(N), kinds = [0x7f, 0x7e, 0x7d, 0x7c];
         for (let i = 0; i < N; i++) {{
           types.push(0x60, 8);
           for (let k = 0, n = i; k < 8; k++, n >>= 2) types.push(kinds[n & 3]);
           types.push(0);
           imports.push(0, 0, 0, ...leb(i));
         }}
         const module = new WebAssembly.Module(Uint8Array.from([0, 97, 115, 109, 1, 0, 0, 0,
           1, ...leb(types.length), ...types, 2, ...leb(imports.length), ...imports]));
         for (let n = {round} * 60; n < {round} * 60 + 60; n++) {{
           const f = new Function(...Array.from({{ length: n }}, (_, i) => 'a' + i), '');
           new WebAssembly.Instance(module, {{ '': {{ '': f }} }});
         }}
         export default 1"
    )
}

/// Nobody is charged for what a program leaves in V8 when it is gone. So it adds up, and the process is
/// replaced before that is much, also if no program comes any more. Nobody is lost.
#[test]
fn what_programs_leave_behind_wears_the_process_out() {
    let limits = || Limits {
        cpu_time: Duration::from_secs(60),
        wall_time: Duration::from_secs(60),
        heap_bytes: 128 << 20,
        ..small()
    };
    let done = || Said::Ended(Outcome::Ok(common::model::Model::Number(1.0)));
    let mut rounds = 0;
    loop {
        assert!(rounds < 5, "the process goes on");
        let said = run(program(&pairs(rounds)).limits(limits()));
        rounds += 1;
        if said == [done(), Said::WornOut] {
            break;
        }
        assert_eq!(said, [done()]);
    }
    assert!(rounds > 1, "one program alone does not do it");
    // One may have been on its way, or have waited for the heap of the last one. It begins, and nothing is said twice.
    assert_eq!(run(program("export default 1")), [done()]);
}
