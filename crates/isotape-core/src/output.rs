//! What a program writes: `isotape.write` and `console`.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::codec;
use crate::inspect::{self, Line};
use crate::malloc;
use crate::ops::{throw, with_state};
use crate::outcome::Output;

/// What a program wrote so far, shared with whoever reports for a program that is lost.
#[derive(Clone)]
pub(crate) struct SharedOutput(Arc<Mutex<Writer>>);

struct Writer {
    room: usize,
    output: Output,
}

impl SharedOutput {
    pub(crate) fn new(limit: usize) -> Self {
        Self(Arc::new(Mutex::new(Writer {
            room: limit,
            output: Output::default(),
        })))
    }

    /// Whoever says that a thread is lost needs it too.
    fn lock(&self) -> MutexGuard<'_, Writer> {
        malloc::reach_ahead();
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What it wrote, for the message that says its end. Whatever a program that does not stop writes after that is dropped.
    pub(crate) fn take(&self) -> Output {
        let mut writer = self.lock();
        writer.room = 0;
        std::mem::take(&mut writer.output)
    }

    /// How many bytes [`append`](Self::append) still keeps.
    fn room(&self) -> usize {
        self.lock().room
    }

    /// Keeps `bytes` as far as there is room. `all` is false if something behind them was left
    /// out already. Once something is dropped, so is everything after it: what is kept is the
    /// beginning of what the program wrote.
    ///
    /// Takes bytes and nothing of V8: a call into V8 can run out of memory, and then the
    /// thread stops for ever and keeps our lock. Whoever reports for it takes the output too.
    fn append(&self, stream: Stream, bytes: &[u8], all: bool) {
        // It has a limit of its own. Around the lock: `uncounted` can be the end of a thread.
        malloc::uncounted(|| {
            let mut writer = self.lock();
            let Writer { room, output } = &mut *writer;
            let target = match stream {
                Stream::Out => &mut output.stdout,
                Stream::Err => &mut output.stderr,
            };
            let taken = &bytes[..bytes.len().min(*room)];
            inspect::reserve(target, taken.len(), *room);
            target.extend_from_slice(taken);
            *room -= taken.len();
            if !all || taken.len() < bytes.len() {
                output.truncated = true;
                *room = 0;
            }
        });
    }
}

#[derive(Clone, Copy)]
enum Stream {
    Out,
    Err,
}

/// `isotape.write('stdout' or 'stderr', string or Uint8Array)`
pub(crate) fn write(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _: v8::ReturnValue,
) {
    let mut name = [0; 6];
    if let Ok(text) = args.get(0).try_cast::<v8::String>()
        && text.length() == name.len()
    {
        text.write_utf8_v2(scope, &mut name, v8::WriteFlags::empty(), None);
    }
    let stream = match &name {
        b"stdout" => Stream::Out,
        b"stderr" => Stream::Err,
        _ => {
            let message = "isotape.write: the first argument must be 'stdout' or 'stderr'";
            return throw(scope, v8::Exception::type_error, message);
        }
    };
    let Some(output) = with_state(scope, "isotape.write", |state| state.output()) else {
        return;
    };
    let data = args.get(1);
    if let Ok(text) = data.try_cast::<v8::String>() {
        let room = output.room();
        if room == 0 {
            // V8 would copy a string put together from parts just to write nothing.
            return output.append(stream, &[], text.length() == 0);
        }
        let mut line = Line::new(room);
        line.text(scope, text);
        output.append(stream, line.bytes(), !line.is_cut());
    } else if let Ok(view) = data.try_cast::<v8::Uint8Array>() {
        let mut small = [0; v8::TYPED_ARRAY_MAX_SIZE_IN_HEAP];
        output.append(stream, view.get_contents(&mut small), true);
    } else {
        let message = "isotape.write: the second argument must be a string or a Uint8Array";
        throw(scope, v8::Exception::type_error, message);
    }
}

/// `console.log` and those that write where it does.
pub(crate) fn log(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _: v8::ReturnValue,
) {
    print(scope, &args, Stream::Out);
}

/// `console.error` and `console.warn`.
pub(crate) fn error(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _: v8::ReturnValue,
) {
    print(scope, &args, Stream::Err);
}

/// Makes the line here and not in JavaScript: so no code of the program runs meanwhile, and nothing
/// the program changes can change what is written.
fn print(scope: &mut v8::PinScope<'_, '_>, args: &v8::FunctionCallbackArguments, stream: Stream) {
    let Some(running) = with_state(scope, "console", |state| state.running.clone()) else {
        return;
    };
    let output = &running.output;
    let mut line = Line::new(output.room());
    if !line.is_full() {
        codec::without_code(scope, |scope| {
            for index in 0..args.length() {
                if index > 0 {
                    line.push(" ");
                }
                line.argument(scope, &running.control, args.get(index));
            }
        });
    }
    line.push("\n");
    output.append(stream, line.bytes(), !line.is_cut());
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a program writes byte by byte grows in few steps, and never past the limit.
    #[test]
    fn output_takes_no_more_room_than_its_limit() {
        const LIMIT: usize = 100_000;
        for first in [0, 1, LIMIT / 2 + 1, LIMIT - 1] {
            let output = SharedOutput::new(LIMIT);
            output.append(Stream::Out, &vec![b'x'; first], true);
            let mut line = Line::new(LIMIT);
            line.push(&"x".repeat(first));
            let (mut steps, mut last) = (0, [0; 2]);
            for _ in first..=LIMIT {
                output.append(Stream::Out, b"x", true);
                line.push("x");
                let rooms = [output.lock().output.stdout.capacity(), line.room_taken()];
                assert!(
                    rooms.iter().all(|&room| room <= LIMIT),
                    "{first}: {rooms:?}"
                );
                steps += usize::from(rooms != last);
                last = rooms;
            }
            // From 64 bytes on it doubles: 11 times to the limit.
            assert!(steps <= 12, "{first}: {steps}");
            let written = output.take();
            assert!(written.truncated && line.is_cut());
            assert_eq!([written.stdout.len(), line.bytes().len()], [LIMIT; 2]);
        }
    }

    /// Another thread says the end of a program that does not stop. Nobody would ever read what it writes then.
    #[test]
    fn what_is_written_after_the_end_was_said_is_not_kept() {
        let output = SharedOutput::new(1000);
        output.append(Stream::Out, b"before", true);
        assert_eq!(output.take().stdout, b"before");
        output.append(Stream::Out, &[b'x'; 500], true);
        assert_eq!(output.room(), 0);
        assert_eq!(output.lock().output.stdout.capacity(), 0);
    }
}
