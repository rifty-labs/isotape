use std::rc::Rc;
use std::sync::Arc;

use isotape_protocol::{Code, DecodeError, EncodedValue, KeepReady};

use crate::codec::{Maker, NoRoom};
use crate::control::Control;
use crate::file::BytesFile;
use crate::in_place::Message;
use crate::kept_text::KeptText;
use crate::limits::Limits;
use crate::shapes::Shapes;
use crate::shared_bytes::SharedBytesById;
use crate::snapshot::Snapshot;
use crate::text::Text;

/// A program and what it runs with. Cheap to clone.
#[derive(Clone)]
pub struct Program {
    pub(crate) code: KeptText,
    pub(crate) modules: Vec<(Text, KeptText)>,
    pub(crate) host: Vec<Text>,
    /// `None`: `undefined`.
    pub(crate) input: Option<Input>,
    pub(crate) limits: Limits,
    pub(crate) tenant: u32,
    pub(crate) snapshot: Option<Snapshot>,
    pub(crate) keep_ready: KeepReady,
    pub(crate) among_strangers: bool,
}

/// A value of the wire protocol, not looked at yet.
#[derive(Clone)]
pub struct Input {
    message: Arc<Vec<u8>>,
    at: usize,
    shared_bytes: SharedBytesById,
    in_place: Option<Message>,
    file: Option<BytesFile>,
}

impl Input {
    /// The value that starts at `at` and goes to the end of `message`.
    pub fn in_message(message: &Arc<Vec<u8>>, at: usize) -> Self {
        Self {
            message: message.clone(),
            at,
            shared_bytes: SharedBytesById::default(),
            in_place: None,
            file: None,
        }
    }

    /// The program may get long bytes where they lie in the message, without a copy. It writes to them.
    ///
    /// Only a `Uint8Array` that is nearly all of its message is given so, since the message stays in memory as
    /// long as the array does. It counts toward [`Limits::array_buffer_bytes`] like any other.
    ///
    /// # Safety
    ///
    /// `start` is what [`Vec::as_mut_ptr`] gave for the message before it was shared, and the message was not
    /// changed since. This value goes to one program, once: neither it nor the [`Program`] is cloned. From
    /// [`start`](crate::start), [`Run::answer_all`](crate::Run::answer_all) or the return of
    /// [`Outlet::reads`](crate::Outlet::reads) on nobody but the program uses the message, not even to read it. So there is no [`Text`] in it: that would also keep the whole message after the
    /// program has let go of the array.
    pub unsafe fn in_place(mut self, start: *mut u8) -> Self {
        // SAFETY: the caller promises more than that.
        self.in_place = Some(unsafe { Message::new(self.message.clone(), start) });
        self
    }

    /// Long bytes in it may stand in `file`, and the value has their place there. The program gets a copy. Without this,
    /// there may be none in it.
    ///
    /// ```no_run
    /// # use std::{fs::File, os::fd::AsFd, sync::Arc};
    /// use isotape_core::{BytesFile, Input};
    ///
    /// // The value "64 KiB in the file, from byte 0 on", as docs/protocol.md writes it.
    /// let message = Arc::new(vec![13, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0]);
    /// let file = BytesFile::map(File::open("/dev/shm/bytes")?.as_fd())?;
    /// // SAFETY: whoever wrote the message keeps the rules below.
    /// let input = unsafe { Input::in_message(&message, 0).file(&file) };
    /// # let _ = input;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    ///
    /// # Safety
    ///
    /// Each place in the value lies inside the file, and the file is never made shorter while this process lives: the system
    /// ends a process that reads behind the end. So do not wait for the end of the run with that: its thread may be late.
    ///
    /// Nobody writes to such a place until [`Outlet::ended`](crate::Outlet::ended) was called for the run that has the
    /// value. If that message says that the program did not stop, nobody does until [`Outlet::back`](crate::Outlet::back)
    /// either: the thread may still read there. For a run that is lost that never comes. A thread that only makes compiled forms
    /// reads nothing there any more.
    pub unsafe fn file(mut self, file: &BytesFile) -> Self {
        self.file = Some(file.clone());
        self
    }

    /// What the ids of shared bytes in it stand for. Without this, there may be none in it.
    pub fn shared_bytes(mut self, by_id: &SharedBytesById) -> Self {
        self.shared_bytes = by_id.clone();
        self
    }

    /// Makes the value for the program. No code of the program runs meanwhile, see [`Maker`]. After this, if the value
    /// is [`in_place`](Self::in_place), the program may write to the message, so we must not read it again.
    pub(crate) fn read<'s>(
        &self,
        scope: &mut v8::PinScope<'s, '_>,
        control: &Control,
    ) -> Result<v8::Local<'s, v8::Value>, DecodeError<NoRoom>> {
        let shapes = scope.get_slot::<Rc<Shapes>>().cloned();
        let context = scope.get_current_context();
        let value = EncodedValue::at(&self.message, self.at).read(&mut Maker {
            scope,
            control,
            shared_bytes: &self.shared_bytes,
            in_place: self.in_place.as_ref(),
            file: self.file.as_ref(),
            shapes: shapes.as_deref().map(|shapes| (shapes, context)),
            in_long_list: false,
        });
        if let Some(shapes) = shapes {
            shapes.message_is_over();
        }
        value
    }
}

/// How a host call ended.
pub enum Answer {
    /// The function returned this.
    Value(Input),
    /// The function told the program what went wrong.
    Error { message: Text, code: Code<Text> },
    /// It failed, and the program learns no more than that.
    Failed,
}

/// An answer on its way to the program.
pub struct Answered {
    /// The id that [`Outlet::call`](crate::Outlet::call) gave.
    pub call: u32,
    /// How the call ended.
    pub answer: Answer,
    /// What it takes here until the program is given it. [`Outlet::taken`](crate::Outlet::taken) says it then.
    pub bytes: u32,
}

impl Program {
    /// `code` is the source of an ES module. Give a clone of the same [`KeptText`] each time a program runs
    /// again, and V8 need not compile it each time.
    pub fn new(code: impl Into<KeptText>) -> Self {
        Self {
            code: code.into(),
            modules: Vec::new(),
            host: Vec::new(),
            input: None,
            limits: Limits::default(),
            tenant: 0,
            snapshot: None,
            keep_ready: KeepReady::Auto,
            among_strangers: false,
        }
    }

    /// Let the program import `text` by this name.
    pub fn module(mut self, name: impl Into<Text>, text: impl Into<KeptText>) -> Self {
        self.modules.push((name.into(), text.into()));
        self
    }

    /// Give the program a host function of this name. A call says which one by the number of
    /// functions added before it.
    pub fn host_function(mut self, name: impl Into<Text>) -> Self {
        self.host.push(name.into());
        self
    }

    /// The first argument of the program's function. Without it, `undefined`.
    pub fn input(mut self, input: Input) -> Self {
        self.input = Some(input);
        self
    }

    pub fn limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    /// Who the program belongs to: any number, the same for two programs of one tenant. Without it, 0.
    ///
    /// When the programs of a process hold too much memory [together](Limits::heap_bytes), one of the
    /// tenant who holds the most is stopped. And what V8 compiled is kept for one program of a tenant at a
    /// time, see [`KeptText`], so nobody can put off that of others. It changes nothing else.
    ///
    /// ```
    /// use isotape_core::Program;
    ///
    /// let program = Program::new("export default 6 * 7").tenant(42);
    /// # let _ = program;
    /// ```
    pub fn tenant(mut self, tenant: u32) -> Self {
        self.tenant = tenant;
        self
    }

    /// Start from this state instead of an empty context.
    pub fn snapshot(mut self, snapshot: &Snapshot) -> Self {
        self.snapshot = Some(snapshot.clone());
        self
    }

    /// What may be made ahead for the next program like this one, if [`keep_a_spare`](crate::keep_a_spare) was called. The same for
    /// all programs from one [`Snapshot`]: one that asks for something else does not get what was made for the others.
    ///
    /// ```
    /// # use isotape_core::Program;
    /// use isotape_protocol::KeepReady;
    ///
    /// // It uses no memory after its end.
    /// let program = Program::new("export default 1").keep_ready(KeepReady::Nothing);
    /// ```
    pub fn keep_ready(mut self, what: KeepReady) -> Self {
        self.keep_ready = what;
        self
    }

    /// For a process that runs programs of several tenants. There one must not spy on another, nor
    /// hold it up:
    ///
    /// - Every clock the program can read goes in steps of 0.1 ms.
    /// - No run waits for its thread. One that is not back [`STOP_GRACE`](crate::STOP_GRACE) after the
    ///   stop is lost, and the process has to end: see [`Outlet::leaving`](crate::Outlet::leaving).
    /// - The thread of the program gives back the memory that it has kept before it takes another program. Else that
    ///   stays for the next one, or for a second.
    /// - V8 gets the memory for an `ArrayBuffer` filled with zeros, also where it is about to fill it itself. If it ever
    ///   left a gap there, the program would read what another had in this memory.
    ///
    /// ```
    /// # use isotape_core::Program;
    /// let program = Program::new("export default Date.now()").among_strangers();
    /// ```
    pub fn among_strangers(mut self) -> Self {
        self.among_strangers = true;
        self
    }
}
