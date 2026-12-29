//! Alone in its file, and so in its process: it wears the process out.
#![cfg(feature = "ptrcomp")]

mod common;

use std::sync::mpsc;
use std::time::Duration;

use common::{Ended, Outcome, program, small};
use isotape_core::{Limits, Lost, Outlet, Program, has_spare, keep_a_spare};
use isotape_protocol::Violation;

#[derive(Debug, PartialEq)]
enum Said {
    WornOut { by: u32 },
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
    fn worn_out(&self, by: u32) {
        self.0.send(Said::WornOut { by }).unwrap();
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
/// given for it, once for the process, and never forgets one. This makes 60,000 of them, nearly as many as one program can, some 6 MB,
/// others for each `round`. The types are always the same.
fn pairs(round: usize) -> String {
    format!(
        "const leb = (n) => {{ const out = []; do {{ const low = n % 128; n = Math.floor(n / 128); out.push(n ? low | 128 : low) }} while (n); return out }};
         const N = 20000, kinds = [0x7f, 0x7e, 0x7d, 0x7c], modules = [];
         for (let from = 0; from < N; from += 1000) {{
           const types = leb(1000), imports = leb(1000);
           for (let i = 0; i < 1000; i++) {{
             types.push(0x60, 8);
             for (let k = 0, n = from + i; k < 8; k++, n >>= 2) types.push(kinds[n & 3]);
             types.push(0);
             imports.push(0, 0, 0, ...leb(i));
           }}
           modules.push(new WebAssembly.Module(Uint8Array.from([0, 97, 115, 109, 1, 0, 0, 0,
             1, ...leb(types.length), ...types, 2, ...leb(imports.length), ...imports])));
         }}
         for (let n = {round} * 3; n < {round} * 3 + 3; n++) {{
           const f = new Function(...Array.from({{ length: n }}, (_, i) => 'a' + i), '');
           for (const module of modules) new WebAssembly.Instance(module, {{ '': {{ '': f }} }});
         }}
         export default 1"
    )
}

/// Nobody is charged for what a program leaves in V8 when it is gone. So it adds up, and the process is
/// replaced before that is much, also if no program comes any more. Nobody is lost. The one who left the most is
/// named, also if the last bit was another one's.
#[test]
fn what_programs_leave_behind_wears_the_process_out() {
    keep_a_spare(|_| std::process::abort());
    let limits = || Limits {
        cpu_time: Duration::from_secs(60),
        wall_time: Duration::from_secs(60),
        heap_bytes: 128 << 20,
        ..small()
    };
    let done = || Said::Ended(Outcome::Ok(common::model::Model::Number(1.0)));
    // This one runs all the time and holds memory. It has left nothing.
    let (said, neighbour) = mpsc::channel();
    let holds = "const m = new WebAssembly.Module(Uint8Array.of(0, 97, 115, 109, 1, 0, 0, 0)); globalThis.all = [];
                 for (let i = 0; i < 1000; i++) all.push(new Intl.NumberFormat(['de', 'en', 'fr'][i % 3]));
                 await new Promise(() => setTimeout(() => {}, 60_000))";
    let holds = isotape_core::start(program(holds).limits(limits()).tenant(1), Line(said)).unwrap();
    // The second one leaves much more than each of those after it, who bring the rest. All it leaves is still far below
    // the mark: what is left is for the most part estimated from some of the small blocks, a little differently in each process.
    let tenants = [[2; 24].as_slice(), &[3, 4, 5].repeat(12)].concat();
    let mut tenants = tenants.into_iter();
    let mut rounds = 0;
    loop {
        assert!(rounds < 60, "the process goes on");
        let tenant = tenants.next().unwrap();
        let said = run(program(&pairs(rounds)).limits(limits()).tenant(tenant));
        rounds += 1;
        if said == [done(), Said::WornOut { by: 2 }] {
            assert!(tenant > 2, "the last bit was to be another one's");
            break;
        }
        assert_eq!(said, [done()]);
        assert!(has_spare());
    }
    // No run is to come any more.
    assert!(!has_spare());
    // It goes on, and nobody has asked it to stop.
    assert!(neighbour.try_recv().is_err());
    holds.cancel();
    drop(holds);
    assert_eq!(
        neighbour.iter().collect::<Vec<_>>(),
        [Said::Ended(Outcome::Cancelled)]
    );
    // One may have been on its way, or have waited for the heap of the last one. It begins, and nothing is said twice.
    assert_eq!(run(program("export default 1").limits(limits())), [done()]);
    assert!(!has_spare());
}
