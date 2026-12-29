//! The rules of `profile.sb` in the form the kernel takes, made once and used by many processes.
//!
//! `sandbox_init` starts an interpreter of the system for the language of the rules, each time and for a text of one line too.
//! That takes several milliseconds, and then a small part of one to put the rules on. Here the two steps are apart, by the
//! functions that Chromium uses for the same (`sandbox/mac/seatbelt.cc`). Apple documents them as little as the language.

use std::ffi::{CStr, c_char, c_int, c_void};
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicU32, Ordering};

use crate::Unavailable;

unsafe extern "C" {
    fn sandbox_init(profile: *const c_char, flags: u64, error: *mut *mut c_char) -> c_int;
}

const TEXT: &str = concat!(include_str!("profile.sb"), "\0");

/// Far more than the rules take, which is less than 1 KiB. And not more than finds room in a new pipe or socket, which is 8 KiB
/// here: the starter does not wait until a worker has read them.
const MOST: usize = 4 * 1024;

static TIMES_MADE: AtomicU32 = AtomicU32::new(0);

/// What a process may do under the lock, for [`lock_down_by`](crate::lock_down_by).
///
/// All rules are those of `src/macos/profile.sb`. The one who starts workers makes them [once](Self::make) and
/// [sends](Self::send) them to each, which saves it the longest part of its start.
#[derive(Debug, PartialEq, Eq)]
pub struct Rules(
    /// None: the process that locks itself makes them, by `sandbox_init`.
    Option<Vec<u8>>,
);

/// `sandbox_profile_t`.
#[repr(C)]
struct Profile {
    /// The name of rules that come with the system. None here.
    builtin: *mut c_char,
    data: *const u8,
    size: usize,
}

type Compile = unsafe extern "C" fn(*const c_char, *mut c_void, *mut *mut c_char) -> *mut Profile;
type Apply = unsafe extern "C" fn(*const Profile) -> c_int;
type Free = unsafe extern "C" fn(*mut Profile);

/// The functions of the system's library, which `sandbox_init` loads as well.
struct Library {
    compile: Compile,
    apply: Apply,
    free: Free,
}

impl Library {
    fn load() -> Option<Self> {
        // SAFETY: both texts end in zero. The library stays loaded.
        unsafe {
            let library = libc::dlopen(
                c"/usr/lib/libsandbox.1.dylib".as_ptr(),
                libc::RTLD_NOW | libc::RTLD_LOCAL,
            );
            if library.is_null() {
                return None;
            }
            let find = |name: &CStr| {
                let found = libc::dlsym(library, name.as_ptr());
                (!found.is_null()).then_some(found)
            };
            Some(Self {
                // SAFETY: the types are those by which Chromium calls them.
                compile: std::mem::transmute::<*mut c_void, Compile>(find(
                    c"sandbox_compile_string",
                )?),
                apply: std::mem::transmute::<*mut c_void, Apply>(find(c"sandbox_apply")?),
                free: std::mem::transmute::<*mut c_void, Free>(find(c"sandbox_free_profile")?),
            })
        }
    }
}

impl Rules {
    /// Each process that locks itself by these makes the rules itself, as [`lock_down`](crate::lock_down) does.
    pub const MADE_BY_EACH: Self = Self(None);

    /// Makes the rules. If this macOS does not let us do it apart from the lock, these are [`MADE_BY_EACH`](Self::MADE_BY_EACH):
    /// the lock is the same, only slower, and says what is wrong if something is.
    pub fn make() -> Self {
        TIMES_MADE.fetch_add(1, Ordering::Relaxed);
        Self(Library::load().and_then(Self::compile))
    }

    /// For tests: how often this process has called [`make`](Self::make).
    #[doc(hidden)]
    pub fn times_made() -> u32 {
        TIMES_MADE.load(Ordering::Relaxed)
    }

    fn compile(library: Library) -> Option<Vec<u8>> {
        let mut error = std::ptr::null_mut();
        // SAFETY: the text ends in zero, there are no parameters, and `error` is alive. What comes back is valid until it is
        // given back, and nobody else has it. A text about an error stays: the process makes one at most.
        unsafe {
            let made = (library.compile)(TEXT.as_ptr().cast(), std::ptr::null_mut(), &mut error);
            if made.is_null() {
                return None;
            }
            let Profile {
                builtin,
                data,
                size,
            } = *made;
            // `apply` passes on the bytes alone. If there is a name too, they are not all of the rules.
            let is_known = builtin.is_null() && !data.is_null() && (1..=MOST).contains(&size);
            let bytes = is_known.then(|| std::slice::from_raw_parts(data, size).to_vec());
            (library.free)(made);
            bytes
        }
    }

    /// For [`receive`](Self::receive) in the process that is to lock itself. It takes less than 1 KiB.
    ///
    /// # Errors
    ///
    /// Those of `to`.
    pub fn send(&self, mut to: impl Write) -> io::Result<()> {
        let bytes = self.0.as_deref().unwrap_or_default();
        // `compile` gives no more than `MOST`.
        let mut message = (bytes.len() as u32).to_le_bytes().to_vec();
        message.extend_from_slice(bytes);
        to.write_all(&message)
    }

    /// Takes just what [`send`](Self::send) has written, and nothing that comes behind it. Only from the process that has
    /// started this one, and before anybody else can write there: whoever writes the rules decides what is allowed.
    ///
    /// # Errors
    ///
    /// Those of `from`, or it is something else.
    pub fn receive(mut from: impl Read) -> io::Result<Self> {
        let mut len = [0; 4];
        from.read_exact(&mut len)?;
        let len = u32::from_le_bytes(len) as usize;
        if len > MOST {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "these are no rules",
            ));
        }
        let mut bytes = vec![0; len];
        from.read_exact(&mut bytes)?;
        Ok(Self((len > 0).then_some(bytes)))
    }

    /// Puts them on this process, for good.
    pub(super) fn put_on(&self) -> Result<(), Unavailable> {
        match &self.0 {
            None => init(),
            Some(bytes) => apply(bytes),
        }
    }
}

fn apply(bytes: &[u8]) -> Result<(), Unavailable> {
    let library = Library::load()
        .ok_or_else(|| Unavailable::Profile("its library lacks a function".into()))?;
    let profile = Profile {
        builtin: std::ptr::null_mut(),
        data: bytes.as_ptr(),
        size: bytes.len(),
    };
    // SAFETY: the function only reads `profile` and the bytes, which are alive.
    match unsafe { (library.apply)(&profile) } {
        0 => Ok(()),
        _ => Err(Unavailable::Profile(io::Error::last_os_error().to_string())),
    }
}

fn init() -> Result<(), Unavailable> {
    let mut error = std::ptr::null_mut();
    // SAFETY: the text ends in zero, and `error` is alive.
    if unsafe { sandbox_init(TEXT.as_ptr().cast(), 0, &mut error) } == 0 {
        return Ok(());
    }
    let why = if error.is_null() {
        io::Error::last_os_error().to_string()
    } else {
        // SAFETY: the system gives a text that ends in zero. The process ends soon, so nobody gives it
        // back.
        unsafe { CStr::from_ptr(error) }
            .to_string_lossy()
            .into_owned()
    };
    Err(Unavailable::Profile(why))
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixStream;

    use super::*;

    fn sent(rules: &Rules) -> Vec<u8> {
        let mut bytes = Vec::new();
        rules.send(&mut bytes).unwrap();
        bytes
    }

    #[test]
    fn what_is_received_is_what_was_sent_and_the_rest_stays() {
        for rules in [Rules(Some(vec![7; 1000])), Rules::MADE_BY_EACH] {
            let bytes = [&sent(&rules)[..], b"hello"].concat();
            let mut rest = &bytes[..];
            assert_eq!(Rules::receive(&mut rest).unwrap(), rules);
            assert_eq!(rest, b"hello");
        }
    }

    #[test]
    fn what_ends_too_early_or_is_too_long_is_no_rules() {
        let whole = sent(&Rules(Some(vec![7; 1000])));
        for len in [0, 3, 4, 1003] {
            let error = Rules::receive(&whole[..len]).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof, "{len}");
        }
        let long = [&(MOST as u32 + 1).to_le_bytes()[..], &[7; MOST + 1]].concat();
        let error = Rules::receive(&long[..]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn the_longest_find_room_in_a_new_socket() {
        let (ours, _theirs) = UnixStream::pair().unwrap();
        ours.set_nonblocking(true).unwrap();
        Rules(Some(vec![7; MOST])).send(&ours).unwrap();
    }

    /// Whatever a later macOS lacks, there are never rules that are none: each process makes them itself then.
    #[test]
    fn without_what_makes_them_each_process_does_it_itself() {
        unsafe extern "C" fn nothing(
            _: *const c_char,
            _: *mut c_void,
            _: *mut *mut c_char,
        ) -> *mut Profile {
            std::ptr::null_mut()
        }
        unsafe extern "C" fn gives<
            const HAS_NAME: bool,
            const HAS_DATA: bool,
            const SIZE: usize,
        >(
            _: *const c_char,
            _: *mut c_void,
            _: *mut *mut c_char,
        ) -> *mut Profile {
            static BYTE: u8 = 0;
            Box::into_raw(Box::new(Profile {
                // Nobody writes there, nor reads it.
                builtin: if HAS_NAME {
                    c"name".as_ptr().cast_mut()
                } else {
                    std::ptr::null_mut()
                },
                data: if HAS_DATA { &BYTE } else { std::ptr::null() },
                size: SIZE,
            }))
        }
        unsafe extern "C" fn free(made: *mut Profile) {
            // SAFETY: `gives` made it, and `compile` uses it no more.
            drop(unsafe { Box::from_raw(made) });
        }
        unsafe extern "C" fn apply(_: *const Profile) -> c_int {
            panic!("nothing is put on here")
        }
        let made = |compile| {
            Rules::compile(Library {
                compile,
                apply,
                free,
            })
        };
        assert_eq!(made(gives::<false, true, 1>), Some(vec![0]));
        for compile in [
            nothing as Compile,
            gives::<false, true, 0>,
            gives::<false, false, 1>,
            gives::<false, true, { MOST + 1 }>,
            gives::<true, true, 1>,
        ] {
            assert_eq!(made(compile), None);
        }
    }

    /// Otherwise each worker makes them itself, and only a clock would show it. The weekly run on the newest macOS speaks of
    /// this test.
    #[test]
    fn this_macos_lets_us_make_them_ahead_and_they_are_the_same_each_time() {
        let rules = Rules::make();
        assert_ne!(rules, Rules::MADE_BY_EACH);
        assert_eq!(rules, Rules::make());
    }
}
