//! A stored state: what a setup left, in V8's own format, and what a program needs to start from it.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak, mpsc};
use std::time::Duration;

use isotape_protocol::Violation;

use crate::addresses::{self, ForAState, Short};
use crate::allocator::{self, Budget, Measured};
use crate::heap::{self, Claim, Held};
use crate::limits::Limits;
use crate::malloc::Account;
use crate::ops;
use crate::process::Known;
use crate::program::Program;
use crate::run::{self, Outlet};
use crate::{Error, Lost, V8_FLAGS, counts, engine, pages, spare, views, wasm};

const MIB: usize = 1024 * 1024;

/// The state [`prepare`](crate::prepare) stored. Programs start from it, each with a copy of its own,
/// without running the setup again. Cheap to clone.
///
/// The memory is ordinary and private to this process, and nobody writes to it: what a program changes
/// is its copy.
///
/// Several can be used in one process, also beside programs without one.
#[derive(Clone)]
pub struct Snapshot {
    /// [`HEAD`] bytes of ours, then V8's.
    state: Arc<Vec<u8>>,
    /// `None` if no isolate may be made ahead from it: it is still being proved, or this clone is such an isolate's.
    named: Option<Arc<Named>>,
}

/// Another number for each state that programs start from, never used again. It goes with the last clone that a program could
/// start from, and takes along what was made ahead from the state.
struct Named {
    number: u64,
    _state: Known,
}

impl Named {
    /// For a state of so many `bytes`.
    fn new(bytes: usize) -> Arc<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Arc::new(Self {
            number: NEXT.fetch_add(1, Ordering::Relaxed),
            _state: Known::new(bytes),
        })
    }
}

impl Drop for Named {
    fn drop(&mut self) {
        spare::state_is_gone(self.number);
    }
}

/// What stands before V8's bytes: a mark of the build that wrote them, then [`Needs`] as six numbers
/// of 8 bytes. V8 wants its own part aligned, so this is a multiple of 16.
const HEAD: usize = 64;

/// Another number for each change of what stands there, and of what a state brings with it. A service can be updated while it runs.
const FORMAT: &str = "4";

/// What a state takes in every run before the program starts.
#[derive(Clone, Copy)]
struct Needs {
    heap_bytes: usize,
    array_buffer_bytes: usize,
    held: Held,
    for_buffers: addresses::Needs,
}

impl Needs {
    fn least_limits(&self) -> LeastLimits {
        // What a state says need not be true. No heap limit is as high as the most that fits here.
        let mib = |bytes: usize| u32::try_from(bytes.div_ceil(MIB)).unwrap_or(u32::MAX);
        LeastLimits {
            heap_mib: mib(Limits::heap_bytes_for_old(self.heap_bytes)),
            buffers_mib: mib(self.array_buffer_bytes),
        }
    }
}

/// The least limits a program can start with, in the units of the protocol.
#[derive(Clone, Copy)]
pub(crate) struct LeastLimits {
    pub(crate) heap_mib: u32,
    pub(crate) buffers_mib: u32,
}

impl LeastLimits {
    pub(crate) fn fit(&self, limits: &Limits) -> bool {
        self.heap_mib as usize * MIB <= limits.heap_bytes
            && self.buffers_mib as usize * MIB <= limits.array_buffer_bytes
    }
}

impl Snapshot {
    /// The same for clones of this one only, for as long as it is kept.
    pub(crate) fn address(&self) -> Weak<Vec<u8>> {
        Arc::downgrade(&self.state)
    }

    /// Which state it is, if an isolate may be made ahead from it. Two that a setup has stored with the same content are two.
    pub(crate) fn number(&self) -> Option<u64> {
        self.named.as_ref().map(|named| named.number)
    }

    /// The same bytes for an isolate that no run waits for. It does not count as one that programs could start from.
    pub(crate) fn for_a_spare(&self) -> Self {
        Self {
            state: self.state.clone(),
            named: None,
        }
    }

    /// What an isolate has open for it, in bytes, without the working memory of V8.
    pub(crate) fn takes(&self) -> usize {
        let needs = self.needs();
        (needs.held.addresses).saturating_add(needs.array_buffer_bytes)
    }

    /// The memory of that. V8 gives a large object more addresses than it fills: up to nearly twice as many.
    pub(crate) fn fills(&self) -> usize {
        let needs = self.needs();
        (needs.held.bytes).saturating_add(needs.array_buffer_bytes)
    }

    /// To hold until it is loaded, if the process has room for its buffers.
    pub(crate) fn room_for_buffers(state: Option<&Self>) -> Result<ForAState, Short> {
        ForAState::take(state.map_or_else(Default::default, |state| state.needs().for_buffers))
    }

    /// What is stored, in bytes.
    pub(crate) fn len(&self) -> usize {
        self.state.len()
    }

    /// Takes the state out of the message `ended` of a setup.
    ///
    /// # Errors
    ///
    /// [`Error::ForeignState`] if another version of isotape stored it, or its numbers cannot be true.
    ///
    /// # Safety
    ///
    /// The bytes are what [`prepare`](crate::prepare) gave, in a process of this same program, and
    /// nobody else could change them since. V8 trusts them blindly: whoever writes them owns this
    /// process. What is checked here finds a mistake, not an attack.
    pub unsafe fn from_state(state: Arc<Vec<u8>>) -> Result<Self, Error> {
        if state.len() <= HEAD || state[..16] != build(&ops::names(), V8_FLAGS) {
            return Err(Error::ForeignState);
        }
        let snapshot = Self {
            named: Some(Named::new(state.len())),
            state,
        };
        if !snapshot.held().can_be() {
            // A run would wait for that much for ever.
            return Err(Error::ForeignState);
        }
        Ok(snapshot)
    }

    /// Starts from V8's bytes as a program does, and measures what that takes. Gives the state with
    /// what was measured, or what is wrong with it. If V8 cannot load them, it ends the process.
    pub(crate) fn prove(blob: &[u8]) -> Result<Arc<Vec<u8>>, String> {
        if has_lost_contents(blob) {
            return Err(
                "It looks as if the setup left an `Intl.PluralRules`, an `Intl.DisplayNames` or segments \
                 of an `Intl.Segmenter`. V8 cannot store what is inside. Create it on first use instead. \
                 If the setup left none, other data of it, such as a string or an `ArrayBuffer`, has by \
                 chance the nine bytes that isotape looks for, 01 07 39 10 60 00 00 00 00. Then build \
                 that data on first use."
                    .into(),
            );
        }
        // Here twice now, and a program runs beside it.
        let _both = Known::new(HEAD + 2 * blob.len());
        let mut state = Vec::with_capacity(HEAD + blob.len());
        state.extend(build(&ops::names(), V8_FLAGS));
        state.resize(HEAD, 0);
        state.extend(blob);
        let mut snapshot = Self {
            state: Arc::new(state),
            named: None,
        };
        snapshot.set_needs(snapshot.load()?);
        // Else the empty program would be sent back, without a reason.
        Self::room_for_buffers(Some(&snapshot)).map_err(|_| USED_UP)?;
        snapshot.prove_needs()?;
        Ok(snapshot.state)
    }

    fn needs(&self) -> Needs {
        let number = |at: usize| {
            let bytes = self.state[at..at + 8].try_into().expect("8 bytes");
            u64::from_le_bytes(bytes) as usize
        };
        Needs {
            heap_bytes: number(16),
            array_buffer_bytes: number(24),
            held: Held {
                bytes: number(32),
                addresses: number(40),
            },
            for_buffers: addresses::Needs {
                addresses: number(48),
                mappings: number(56),
            },
        }
    }

    /// Only while there is no clone of it.
    fn set_needs(&mut self, needs: Needs) {
        let state = Arc::get_mut(&mut self.state).expect("nobody else has it yet");
        let numbers = [
            needs.heap_bytes,
            needs.array_buffer_bytes,
            needs.held.bytes,
            needs.held.addresses,
            needs.for_buffers.addresses,
            needs.for_buffers.mappings,
        ];
        let (places, _) = state[16..HEAD].as_chunks_mut();
        for (place, number) in places.iter_mut().zip(numbers) {
            *place = (number as u64).to_le_bytes();
        }
    }

    pub(crate) fn least_limits(&self) -> LeastLimits {
        self.needs().least_limits()
    }

    /// Runs an empty program with the least limits, and raises them until it starts: [`START_ROOM`] is
    /// measured, not promised by V8.
    fn prove_needs(&mut self) -> Result<(), String> {
        let mut needs = self.needs();
        loop {
            let LeastLimits {
                heap_mib,
                buffers_mib,
            } = needs.least_limits();
            let limits = Limits {
                heap_bytes: heap_mib as usize * MIB,
                array_buffer_bytes: buffers_mib as usize * MIB,
                wall_time: Duration::MAX,
                cpu_time: Duration::MAX,
                ..Limits::default()
            };
            if limits.heap_bytes > Limits::MAX_HEAP_BYTES {
                return Err(format!(
                    "A program would need a `heapMiB` of {heap_mib} to start from what the setup left, \
                     and the most is {}.",
                    Limits::MAX_HEAP_BYTES / MIB
                ));
            }
            match self.run_empty(limits)?[..] {
                // A value.
                [0, ..] => {
                    self.set_needs(needs);
                    return Ok(());
                }
                // The limit `memory`, or no room for the input.
                [2, 0, ..] | [4, ..] => needs.heap_bytes += needs.heap_bytes / 16,
                _ => return Err(format!("{DOES_NOT_RUN}.")),
            }
        }
    }

    pub(crate) fn held(&self) -> Held {
        self.needs().held
    }

    /// The message `ended` of an empty program that starts from the state. Nothing of its run is left then, so
    /// it has no clone of this any more.
    fn run_empty(&self, limits: Limits) -> Result<Vec<u8>, String> {
        let empty = Program::new("export default 0")
            .snapshot(self)
            .limits(limits);
        let (says, said) = mpsc::channel();
        run::start(empty, Proof(says)).map_err(|error| error.to_string())?;
        end_of(&said).map_err(lost)
    }

    /// Starts from the state once, as a run does, and measures it.
    fn load(&self) -> Result<Needs, String> {
        let array_buffers = Budget::new(usize::MAX);
        let measured = Arc::new(Measured {
            budget: array_buffers.clone(),
            needs: Mutex::default(),
        });
        let params = v8::CreateParams::default()
            .external_references(ops::external_references())
            .array_buffer_allocator(allocator::measuring(measured.clone()))
            // SAFETY: the isolate is gone when this function returns, `self` is not.
            .snapshot_blob(unsafe { self.startup_data() });
        // Not known yet how much room this takes.
        heap::empty_the_store();
        let account = Arc::new(Account::default());
        // Only to see what is opened. It goes after the isolate.
        let share = Claim::new(Limits::MIN_HEAP_BYTES, Held::default())
            .map_err(|error| error.to_string())?
            .take(&account, || false, || ())
            // It is alone in its process.
            .map_err(|_| USED_UP)?;
        let _inside = share.enter();
        let mut isolate = counts::isolate_from_a_state(params);
        // Only now, as for a run. The buffers come with the context.
        let _pages = pages::Owner::enter(array_buffers.clone());
        v8::scope!(let scope, &mut isolate);
        let context =
            counts::context_from_a_state(scope).ok_or("V8 cannot load what it stored.")?;
        if array_buffers.had_paged_buffer() {
            return Err(RESIZABLE.into());
        }
        let scope = &mut v8::ContextScope::new(scope, context);
        v8::tc_scope!(let caught, scope);
        wasm::open_in_snapshot(caught).ok_or("V8 cannot finish what it loaded.")?;
        let needs = Needs {
            // V8 checks its limit in whole pages, so `used_heap_size` would be too little.
            heap_bytes: caught.get_heap_statistics().total_heap_size() + START_ROOM,
            array_buffer_bytes: array_buffers.used(),
            held: share.held(caught),
            for_buffers: *measured
                .needs
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        };
        // After the measuring, since it changes the heap. It goes through all objects a few times, so not for nothing.
        if needs.array_buffer_bytes > 0 && !views::all_point_into_their_buffers(caught, context) {
            return Err(
                "An `ArrayBuffer` that the setup left leads to a `DataView` of itself, by a property, its class or its \
                 prototype, for instance `buffer.view = new DataView(buffer)`. V8 cannot load that. Keep the two side by \
                 side, as in `{ buffer, view }`, or create the `DataView` on first use."
                    .into(),
            );
        }
        Ok(needs)
    }

    /// # Safety
    ///
    /// The caller keeps a clone of this snapshot until everything made from the result is
    /// gone.
    pub(crate) unsafe fn startup_data(&self) -> v8::StartupData {
        let bytes: *const [u8] = &self.state[HEAD..];
        // SAFETY: the bytes do not move or change, and the caller keeps them alive.
        let bytes: &'static [u8] = unsafe { &*bytes };
        bytes.into()
    }
}

/// V8 stores a typed array that is out of bounds as if it had no memory. When a program that loaded it makes
/// the buffer larger again, the array is in bounds, and begins at address 0: the program reads and writes at
/// addresses it chooses, or crashes there. `SerializeJSTypedArray` in V8's `src/snapshot/serializer.cc` and `PostProcessNewJSReceiver` in
/// `deserializer.cc`.
///
/// So no buffer that can still change its size gets into a state, whatever its views. Each has pages of its own,
/// also an empty one, and V8 reserves them when it loads it: [`Snapshot::load`] sees that, however well the setup
/// has hidden the buffer. What V8 adds only when a program starts, `SharedArrayBuffer` and `WebAssembly.Memory`, no setup
/// can have, and it would be seen in the same way. A buffer of a fixed size never brings a view back into bounds.
const RESIZABLE: &str = "The setup left a resizable `ArrayBuffer`. V8 does not store all views of one right, and a \
     program could then write outside of it. Create it on first use instead, or keep a copy of a fixed size: \
     `buffer.transferToFixedLength()`.";

/// Some of V8's own objects are only a shell around one in C++. V8 stores the shell with a null pointer
/// and says nothing, and a program that touches the object ends its process. All such shells are of one
/// kind, whatever is inside, so this finds those of later versions too, under a text that does not name
/// them. Other ways to hold C++ from JavaScript make V8 refuse to store.
///
/// It looks for how V8 writes one: a new object in the old space, its map by the number in V8's list of
/// roots, and four bytes of zeros. This goes for the version of V8 we build with; tests with all kinds
/// a setup can make say when it changes. Data of the setup can hold the same bytes. That is refused too:
/// telling the two apart would take V8's own reader, and a mistake there would end the processes of programs.
fn has_lost_contents(blob: &[u8]) -> bool {
    const _: () = assert!(
        engine::is_v8([15, 8, 62, 113]),
        "another V8. If you did not want one, docs/v8-bump.md says under `A build has another V8` where it can come from. Else look whether it still writes `SHELL` for these, see docs/v8-bump.md, then change the numbers"
    );
    const SHELL: [u8; 9] = [0x01, 0x07, 0x39, 0x10, 0x60, 0, 0, 0, 0];
    // SAFETY: both ranges are what the slices say, and nothing is written.
    let found = unsafe {
        libc::memmem(
            blob.as_ptr().cast(),
            blob.len(),
            SHELL.as_ptr().cast(),
            SHELL.len(),
        )
    };
    !found.is_null()
}

/// What V8 wants free on top of a snapshot, or it reports a full heap before the program has
/// begun. Measured: up to 1.2 MiB. A first guess for [`Snapshot::prove_needs`].
const START_ROOM: usize = 2 * MIB;

/// Stands for what a state depends on: the format, V8, how it was built and its flags, and the native functions it
/// refers to by their place in a list. When a service is updated while it runs, its next process may be another program.
fn build(names: &[&str], flags: &[&str]) -> [u8; 16] {
    build_with(FORMAT, names, flags)
}

fn build_with(format: &str, names: &[&str], flags: &[&str]) -> [u8; 16] {
    let mut mark = *b"isotape\0\0\0\0\0\0\0\0\0";
    // The one way in which our builds of V8 differ. Its version does not tell.
    let pointers = if cfg!(feature = "ptrcomp") {
        "ptrcomp"
    } else {
        ""
    };
    let version = env!("CARGO_PKG_VERSION");
    let texts = [version, format, v8::V8::get_version(), pointers];
    // FNV-1a.
    let hash = texts
        .into_iter()
        .chain(names.iter().chain(flags).copied())
        .flat_map(|text| text.bytes().chain([0]))
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        });
    mark[8..].copy_from_slice(&hash.to_le_bytes());
    mark
}

const USED_UP: &str = "The process of the setup takes no more programs, so nothing could be started from what the setup left. It has \
     used too much memory, or more than 8 GiB of addresses for buffers. Let the setup do less at once.";

const DOES_NOT_RUN: &str = "An empty program does not run from what the setup left";

/// Of a run whose outlet is a [`Proof`], when its thread is done with it: that says the end first, and takes
/// down the isolate after that. Or why V8 lost the thread. That one may keep what it has for good, and no other
/// run begins.
fn end_of(said: &mpsc::Receiver<Said>) -> Result<Vec<u8>, Lost> {
    let mut end = None;
    // Until the outlet is gone, which goes last.
    for said in said {
        match said {
            Said::Ended(body) => end = Some(body),
            Said::Leaving(why) => return Err(why),
        }
    }
    Ok(end.expect("a run says how it ended"))
}

/// Says that no program runs from the state, and why.
fn lost(why: Lost) -> String {
    let reason = why.reason();
    // Without the name for programs.
    let words = reason.split_once(": ").map_or(reason, |(_, words)| words);
    format!("{DOES_NOT_RUN}: {words}.")
}

enum Said {
    Ended(Vec<u8>),
    Leaving(Lost),
}

/// The empty program calls nothing; only its end is of interest, and whether its thread comes back.
struct Proof(mpsc::Sender<Said>);

impl Outlet for Proof {
    fn call(&self, _: u32, _: &mut Vec<u8>) {}

    fn leaving(&self, why: Lost) {
        // If nobody waits any more there is nobody to tell.
        let _ = self.0.send(Said::Leaving(why));
    }

    fn worn_out(&self, _: u32) {}

    fn ended(&self, body: Vec<u8>) {
        let _ = self.0.send(Said::Ended(body));
    }

    fn broken(&self, violation: Violation) -> ! {
        unreachable!("our own input: {violation}")
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::process::all_known;
    use crate::run::tests::is_alone;

    /// A state calls the functions by their place, so in another order it would call the wrong ones. And V8 stores and
    /// loads by its flags: without one of them a `DataView` comes out wrong.
    #[test]
    fn the_mark_of_a_build_changes_with_its_functions_and_flags() {
        let build = |names: &[&str]| super::build(names, V8_FLAGS);
        let ours = ops::names();
        assert!(ours.starts_with(&ops::GLOBALS));
        let mut others = ours.clone();
        others.swap(0, 1);
        assert_ne!(build(&others), build(&ours));
        assert_ne!(build(&ours[1..]), build(&ours));
        assert_ne!(super::build(&ours, &V8_FLAGS[1..]), build(&ours));
    }

    #[test]
    fn the_mark_of_a_build_changes_with_the_format() {
        let names = ops::names();
        assert_ne!(build_with("1", &names, V8_FLAGS), build(&names, V8_FLAGS));
    }

    /// Large enough that V8 stops a run that has too little heap for it, as in earnest, and not the process.
    pub(crate) fn large() -> Snapshot {
        let ended = end_of_setup(
            "globalThis.m = new Map(); for (let i = 0; i < 300000; i++) m.set(i, { i })",
        );
        // Room was made for all of it at once: growth would copy the state once more.
        assert!(ended.capacity() < ended.len() + ended.len() / 2);
        state_in(&ended)
    }

    /// V8 ends the process if there is no room for one.
    #[cfg(feature = "ptrcomp")]
    #[test]
    fn a_buffer_of_a_state_is_refused_to_nobody() {
        if !is_alone("snapshot::tests::a_buffer_of_a_state_is_refused_to_nobody") {
            return;
        }
        let state = stored("globalThis.bytes = Uint8Array.of(1, 2, 3)");
        addresses::tests::pretend(addresses::NO_MORE_BUFFERS);
        assert!(addresses::allocate(&addresses::Taken::default(), 1, false).is_null());
        assert_eq!(state.load().unwrap().array_buffer_bytes, 3);
    }

    /// The setup itself has made so many buffers.
    #[cfg(feature = "ptrcomp")]
    #[test]
    fn a_setup_that_leaves_no_addresses_hears_why() {
        if !is_alone("snapshot::tests::a_setup_that_leaves_no_addresses_hears_why") {
            return;
        }
        addresses::tests::pretend(addresses::NO_MORE_RUNS - 48 * MIB);
        let ended = end_of_setup(
            "globalThis.all = Array.from({ length: 24 }, () => new Uint8Array(640 << 10))",
        );
        assert_eq!(ended[0], 7);
        let why = String::from_utf8_lossy(&ended);
        assert!(
            why.contains("more than 8 GiB of addresses for buffers"),
            "{why}"
        );
    }

    /// V8 has far more for each than its bytes.
    #[cfg(feature = "ptrcomp")]
    #[test]
    fn what_is_promised_to_a_state_is_enough_for_its_smallest_buffers() {
        if !is_alone(
            "snapshot::tests::what_is_promised_to_a_state_is_enough_for_its_smallest_buffers",
        ) {
            return;
        }
        const COUNT: usize = 200_000;
        let state = stored(&format!(
            "globalThis.all = Array.from({{ length: {COUNT} }}, () => new ArrayBuffer(1))"
        ));
        let needs = state.needs().for_buffers;
        assert_eq!(needs.mappings, 0);
        let before = crate::malloc::pool_kept();
        // They stay, so none gets what another had. The first may get what the setup had.
        let (says, said) = mpsc::channel();
        let runs = [(); 4].map(|()| {
            let waits = "export default await new Promise((done) => setTimeout(done, 60_000))";
            let limits = Limits {
                wall_time: Duration::MAX,
                cpu_time: Duration::MAX,
                ..Limits::default()
            };
            let program = Program::new(waits).snapshot(&state).limits(limits);
            run::start(program, Proof(says.clone())).unwrap()
        });
        while crate::watchdog::how_many_wait() < runs.len() {
            assert!(said.try_recv().is_err(), "one has ended");
            std::thread::yield_now();
        }
        let took = crate::malloc::pool_kept() - before;
        assert!(took > 3 * COUNT * 100, "{took}");
        assert!(
            took <= 3 * needs.addresses,
            "{took} for {}",
            needs.addresses
        );
    }

    #[test]
    fn a_large_buffer_of_a_state_needs_one_mapping() {
        if !is_alone("snapshot::tests::a_large_buffer_of_a_state_needs_one_mapping") {
            return;
        }
        let state = stored("globalThis.all = [new ArrayBuffer(50 << 20), new ArrayBuffer(100)]");
        let addresses::Needs {
            addresses,
            mappings,
        } = state.needs().for_buffers;
        let is_mapped = cfg!(feature = "ptrcomp");
        assert_eq!(mappings, usize::from(is_mapped));
        assert!(addresses < 1000 || !is_mapped, "{addresses}");
    }

    /// What `source` leaves.
    pub(crate) fn stored(source: &str) -> Snapshot {
        state_in(&end_of_setup(source))
    }

    fn end_of_setup(source: &str) -> Vec<u8> {
        let (says, said) = mpsc::channel();
        let limits = Limits {
            wall_time: Duration::MAX,
            cpu_time: Duration::MAX,
            ..Limits::default()
        };
        crate::prepare(crate::Setup::new(source).limits(limits), Proof(says)).unwrap();
        // Not `end_of`: the isolate of a setup that failed stays, and its outlet with it.
        let Ok(Said::Ended(ended)) = said.recv() else {
            panic!("a setup says how it ended");
        };
        ended
    }

    fn state_in(ended: &[u8]) -> Snapshot {
        // The outcome, the length of the state as a varint, and the state.
        assert_eq!(ended[0], 6);
        let at = 2 + ended[1..].iter().position(|byte| *byte < 0x80).unwrap();
        let length =
            (ended[1..at].iter().rev()).fold(0, |n, byte| n << 7 | usize::from(byte & 0x7f));
        let state = Arc::new(ended[at..at + length].to_vec());
        // SAFETY: this process has just stored it.
        unsafe { Snapshot::from_state(state) }.unwrap()
    }

    /// It is the service's, for as long as a program can start from it.
    #[test]
    fn a_state_is_known_once() {
        if !is_alone("snapshot::tests::a_state_is_known_once") {
            return;
        }
        let state = large();
        let bytes = state.len();
        // What it was proved with goes when the setup is over.
        while all_known() != bytes {
            std::thread::yield_now();
        }
        let clone = state.clone();
        drop(state);
        assert_eq!(all_known(), bytes);
        drop(clone);
        assert_eq!(all_known(), 0);
    }

    /// The bound of the process grows by it, and is not to grow by what is not there.
    #[test]
    fn a_state_fills_its_bytes_and_not_its_addresses() {
        let mut state = large();
        let mut needs = state.needs();
        (needs.held.bytes, needs.held.addresses) = (133 * MIB, 256 * MIB);
        needs.array_buffer_bytes = 7 * MIB;
        state.set_needs(needs);
        assert_eq!((state.fills(), state.takes()), (140 * MIB, 263 * MIB));
    }

    /// They need not be true, so no sum of them may wrap around to a small one.
    #[test]
    fn a_state_that_says_it_needs_more_than_there_can_be_fits_nowhere() {
        let mut snapshot = large();
        let honest = snapshot.needs();
        let limits = Limits {
            heap_bytes: Limits::MAX_HEAP_BYTES,
            array_buffer_bytes: Limits::MAX_HEAP_BYTES,
            ..Limits::default()
        };
        assert!(snapshot.least_limits().fit(&limits));
        for says in [usize::MAX, 1 << 52] {
            let mut needs = honest;
            needs.heap_bytes = says;
            snapshot.set_needs(needs);
            assert!(!snapshot.least_limits().fit(&limits));
            let mut needs = honest;
            needs.array_buffer_bytes = says;
            snapshot.set_needs(needs);
            assert!(!snapshot.least_limits().fit(&limits));
            assert!(snapshot.takes() >= says);
        }
    }

    /// The first guess is enough for every state tried, so this test makes it smaller.
    #[test]
    fn a_first_guess_that_is_too_small_is_raised_until_programs_start() {
        let mut snapshot = large();
        let mut needs = snapshot.needs();
        needs.heap_bytes -= 2 * START_ROOM;
        snapshot.set_needs(needs);
        snapshot.prove_needs().unwrap();
        assert!(snapshot.needs().heap_bytes > needs.heap_bytes);
    }

    /// What a state needs is measured with an empty program. Should V8 ever want more for an isolate that no run waits for, the
    /// thread is not lost for that: the run makes its own.
    #[test]
    fn a_state_that_does_not_fit_ahead_costs_only_that_isolate() {
        if !run::tests::is_alone(
            "snapshot::tests::a_state_that_does_not_fit_ahead_costs_only_that_isolate",
        ) {
            return;
        }
        struct Calls(mpsc::Sender<u32>);
        impl Outlet for Calls {
            fn call(&self, call: u32, _: &mut Vec<u8>) {
                self.0.send(call).unwrap();
            }
            fn leaving(&self, why: Lost) {
                panic!("{why:?}");
            }
            fn worn_out(&self, _: u32) {}
            fn ended(&self, _: Vec<u8>) {}
            fn broken(&self, violation: Violation) -> ! {
                unreachable!("our own input: {violation}")
            }
        }
        let mut snapshot = large();
        let mut needs = snapshot.needs();
        needs.heap_bytes -= 2 * START_ROOM;
        snapshot.set_needs(needs);
        let limits = Limits {
            heap_bytes: needs.least_limits().heap_mib as usize * MIB,
            ..Limits::default()
        };
        crate::keep_a_spare(|_| std::process::abort());
        // One goes on while two with too little come.
        let (calls, called) = mpsc::channel();
        let waits = Program::new("export default (_, { go }) => go().catch(() => 0)");
        let waits = waits.host_function("go").snapshot(&snapshot);
        let waits = run::start(waits, Calls(calls)).unwrap();
        let call = called.recv().unwrap();
        for _ in 0..2 {
            let ended = snapshot.run_empty(limits.clone()).unwrap();
            assert!(matches!(ended[..], [2, 0, ..] | [4, ..]), "{ended:?}");
        }
        assert_eq!(counts::counts().isolates_ahead, 0);
        waits.answer(call, crate::Answer::Failed);
        drop(waits);
        assert!(called.recv().is_err());
        assert!(!spare::has_spare());
        let counts = counts::counts();
        assert_eq!((counts.isolates_ahead, counts.spares_dropped), (1, 1));
        assert_eq!(snapshot.run_empty(Limits::default()).unwrap()[0], 0);
    }

    /// The needs are written into the state when a run has shown what they are. Runs that a limit ended came before
    /// it, and their threads take down their isolates after they have said the end.
    #[test]
    fn a_run_that_was_too_small_has_let_go_of_the_state_when_its_end_is_known() {
        let mut snapshot = large();
        let mut needs = snapshot.needs();
        needs.heap_bytes -= 2 * START_ROOM;
        snapshot.set_needs(needs);
        let least = needs.least_limits();
        let limits = Limits {
            heap_bytes: least.heap_mib as usize * MIB,
            array_buffer_bytes: least.buffers_mib as usize * MIB,
            ..Limits::default()
        };
        let ended = snapshot.run_empty(limits).unwrap();
        assert!(matches!(ended[..], [2, 0, ..] | [4, ..]), "{ended:?}");
        assert!(Arc::get_mut(&mut snapshot.state).is_some());
    }

    /// Its thread never lets go of the outlet, so whoever waits for that waits for ever. And whatever end it said, also one
    /// after which a larger run is tried, it does not count: the thread may still have the state.
    #[test]
    fn nobody_waits_for_the_thread_of_a_run_that_is_lost() {
        // A value, the limit `memory`, and no room for the input.
        for end in [&[0][..], &[2, 0], &[4]] {
            for is_lost_first in [true, false] {
                let (says, said) = mpsc::channel();
                let kept = Proof(says);
                if is_lost_first {
                    kept.leaving(Lost::OutOfMemory);
                }
                kept.ended(end.to_vec());
                if !is_lost_first {
                    kept.leaving(Lost::OutOfMemory);
                }
                assert_eq!(end_of(&said), Err(Lost::OutOfMemory), "{end:?}");
                drop(kept);
            }
        }
    }

    #[test]
    fn why_no_program_runs_from_a_state_is_said_in_words() {
        assert_eq!(
            lost(Lost::OutOfMemory),
            "An empty program does not run from what the setup left: V8 had no memory left to go on."
        );
    }
}
