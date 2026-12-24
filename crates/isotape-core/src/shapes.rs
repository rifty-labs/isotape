//! Objects made in one call into V8, for names that came before.
//!
//! By the usual way an object takes two calls for each property: one for the name, one to define it. V8 has a template
//! for objects with names that are known, `v8::DictionaryTemplate`, and makes an object from it and the values at once.
//! What comes out is an ordinary object: its prototype is that of `{}`, and its properties are its own, in order, and
//! can be written, listed and deleted. No code of the program runs, and none is compiled.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::ptr::NonNull;

use isotape_protocol::Str;

use crate::counts;

// V8 is called here by the names its compiler made. They have the types of all arguments in them, so with others this
// does not link. What is inside `std::span`, `std::string_view` and `v8::Local` they do not say, nor what V8 takes for
// granted about the names of the properties.
const _: () = assert!(
    v8::MAJOR_VERSION == 15 && v8::MINOR_VERSION == 8,
    "another V8: compare `shapes.rs` with its `DictionaryTemplate`, see docs/v8-bump.md, then change this number"
);

/// Objects with more properties are made the usual way.
const MOST_NAMES: usize = 100;
const _: () = assert!(MOST_NAMES < 128, "V8 keeps larger objects in another form");

/// For fewer properties there is little to save.
const LEAST_NAMES: usize = 2;

/// Bytes of all names of an object together. Longer ones are made the usual way: we keep the names.
const LONGEST_NAMES: usize = 1024;

/// Objects are looked at only inside a list at least this long, whatever is between the two. So shorter ones do not pay for
/// this, not even for a look at the names. About here both ways take as long for objects with four properties.
pub(crate) const LONG_LIST: u32 = 64;

/// This many objects with the same names are made the usual way first. A template costs as much as a few objects save, and
/// names that came twice in a long list mostly go on.
const USUAL_FIRST: u32 = 2;

/// The rest of a message is made the usual way once this many more objects were than at once: its names do not come again.
const MOST_IN_VAIN: u32 = 256;

/// Places for templates. Once they are taken, they stay so until the program ends: V8 keeps something for each template in
/// the program's context, and never lets go of it.
const PLACES: usize = 128;

/// How many places a list of names may take.
const TRIES: usize = 4;

/// The templates of one isolate, in a slot of it.
pub(crate) struct Shapes {
    places: RefCell<Vec<Place>>,
    made: Cell<u32>,
    /// How many more objects of this message we looked at in vain than were made at once.
    in_vain: Cell<u32>,
}

enum Place {
    Free,
    /// Names with this hash came, and how often.
    Seen(u64, u32),
    /// Names with this hash came again, and there can be no template for them.
    Unfit(u64),
    Known(u64, Box<Template>),
}

struct Template {
    names: Box<[Box<[u8]>]>,
    template: v8::Global<v8::Data>,
}

impl Default for Shapes {
    fn default() -> Self {
        Self {
            places: RefCell::new(Vec::new()),
            made: Cell::new(0),
            in_vain: Cell::new(0),
        }
    }
}

impl Shapes {
    /// Whether to look at an object with this many properties at all.
    pub(crate) fn may_have(&self, names: usize) -> bool {
        (LEAST_NAMES..=MOST_NAMES).contains(&names) && self.in_vain.get() < MOST_IN_VAIN
    }

    /// An object with these properties, or `None` if it has to be made the usual way: the names have not come
    /// often enough, or V8 has no template for such names. There are as many `values` as `names`, all of them `Some`.
    ///
    /// Takes time for the names and values and no more, whoever chose them. V8 takes a few times longer than the usual way if
    /// the program has first made more kinds of objects than V8 keeps track of. That is time of the program too.
    pub(crate) fn object<'s>(
        &self,
        scope: &mut v8::PinScope<'s, '_>,
        context: v8::Local<'_, v8::Context>,
        names: &[Str<'_>],
        values: &mut [Option<v8::Local<'s, v8::Value>>],
    ) -> Option<v8::Local<'s, v8::Object>> {
        let object = self.known(scope, context, names, values);
        match object {
            Some(_) => {
                self.made.set(self.made.get() + 1);
                self.in_vain.set(self.in_vain.get().saturating_sub(1));
            }
            None => self.in_vain.set(self.in_vain.get() + 1),
        }
        object
    }

    fn known<'s>(
        &self,
        scope: &mut v8::PinScope<'s, '_>,
        context: v8::Local<'_, v8::Context>,
        names: &[Str<'_>],
        values: &mut [Option<v8::Local<'s, v8::Value>>],
    ) -> Option<v8::Local<'s, v8::Object>> {
        assert!(names.len() == values.len() && values.iter().all(Option::is_some));
        let hash = hash(names)?;
        let mut places = self.places.borrow_mut();
        if places.is_empty() {
            places.resize_with(PLACES, || Place::Free);
        }
        let place = place(&mut places, hash, names)?;
        match place {
            Place::Known(..) => {}
            Place::Unfit(_) => return None,
            Place::Seen(seen, times) if *seen == hash && *times < USUAL_FIRST => {
                *times += 1;
                return None;
            }
            Place::Seen(seen, _) if *seen == hash => match template(scope, names) {
                Some(template) => {
                    let names = names.iter().map(|name| one_byte(name).into()).collect();
                    *place = Place::Known(hash, Box::new(Template { names, template }));
                }
                None => *place = Place::Unfit(hash),
            },
            Place::Free | Place::Seen(..) => {
                *place = Place::Seen(hash, 1);
                return None;
            }
        }
        let Place::Known(_, known) = place else {
            return None;
        };
        Some(new_instance(scope, context, &known.template, values))
    }

    /// A message is read. Adds its objects to the [`counts`].
    pub(crate) fn message_is_over(&self) {
        self.in_vain.set(0);
        counts::objects_at_once(self.made.take());
    }
}

/// The place of these names, or the one they may take. `None` if there is none left for them.
fn place<'p>(places: &'p mut [Place], hash: u64, names: &[Str<'_>]) -> Option<&'p mut Place> {
    let at = |attempt: usize| (hash as usize).wrapping_add(attempt) % PLACES;
    let is_theirs = |place: &Place| match place {
        Place::Free => false,
        Place::Seen(seen, _) | Place::Unfit(seen) => *seen == hash,
        Place::Known(known, of_it) => {
            let of_it = &of_it.names;
            // Whoever knows how we hash can make two lists with one hash, so the names decide.
            *known == hash
                && of_it.len() == names.len()
                && of_it
                    .iter()
                    .zip(names)
                    .all(|(known, name)| **known == *one_byte(name))
        }
    };
    let theirs = (0..TRIES).map(at).find(|&at| is_theirs(&places[at]));
    let found = theirs.or_else(|| {
        // One that is only seen gives way if none is free. Which one depends on the names, so that two lists that take
        // turns do not always drive each other out.
        let first = (hash >> 32) as usize;
        let mut tries = (0..TRIES).map(|attempt| at((first + attempt) % TRIES));
        let free = tries.clone().find(|&at| matches!(places[at], Place::Free));
        free.or_else(|| tries.find(|&at| matches!(places[at], Place::Seen(..))))
    });
    found.map(|at| &mut places[at])
}

/// `None` if there can be no template for them, as far as one look at each byte tells.
fn hash(names: &[Str<'_>]) -> Option<u64> {
    const FACTOR: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut hash = names.len() as u64;
    let mut add = |word: u64| hash = (hash.rotate_left(5) ^ word).wrapping_mul(FACTOR);
    let mut length = 0;
    for name in names {
        let Str::OneByte(name) = name else {
            return None;
        };
        length += name.len();
        // V8 takes for granted that names are ASCII, and ends the process for one that is an index of an array.
        if length > LONGEST_NAMES
            || !name.is_ascii()
            || name.first().is_some_and(u8::is_ascii_digit)
        {
            return None;
        }
        add(name.len() as u64);
        let (words, rest) = name.as_chunks::<8>();
        for word in words {
            add(u64::from_le_bytes(*word));
        }
        let mut last = [0; 8];
        last[..rest.len()].copy_from_slice(rest);
        add(u64::from_le_bytes(last));
    }
    // The last bytes are only in the upper bits so far, and the places go by the lower ones.
    let hash = (hash ^ (hash >> 32)).wrapping_mul(FACTOR);
    Some(hash ^ (hash >> 32))
}

fn one_byte<'a>(name: &Str<'a>) -> &'a [u8] {
    match name {
        Str::OneByte(name) => name,
        Str::TwoByte(_) => unreachable!("`hash` lets none pass"),
    }
}

/// `std::string_view` of the C++ library that V8 is built with.
#[repr(C)]
struct View {
    start: *const u8,
    length: usize,
}

/// `None` if a name comes twice: V8 ends the process when it makes an object from such a template. `names` have passed [`hash`].
fn template(scope: &mut v8::PinScope<'_, '_>, names: &[Str<'_>]) -> Option<v8::Global<v8::Data>> {
    let mut sorted: Vec<&[u8]> = names.iter().map(one_byte).collect();
    sorted.sort_unstable();
    if sorted.windows(2).any(|pair| pair[0] == pair[1]) {
        return None;
    }
    let views: Vec<View> = names
        .iter()
        .map(|name| View {
            start: one_byte(name).as_ptr(),
            length: one_byte(name).len(),
        })
        .collect();
    v8::scope!(let scope, scope);
    // SAFETY: the isolate is entered on this thread, with a scope for the handle. `views` are as many as we say, each over
    // bytes that live until the call is over; V8 copies them. All are ASCII and none is an index of an array, which `hash`
    // has seen to.
    let template = unsafe { v8_template(v8_isolate(), views.as_ptr(), views.len()) };
    // SAFETY: a `v8::Local` is a pointer to a handle, and this one is of `scope`. V8's templates are `v8::Data`.
    let template: v8::Local<v8::Data> = unsafe { std::mem::transmute(template) };
    Some(v8::Global::new(scope, template))
}

fn new_instance<'s>(
    scope: &v8::PinScope<'s, '_>,
    context: v8::Local<'_, v8::Context>,
    template: &v8::Global<v8::Data>,
    values: &mut [Option<v8::Local<'s, v8::Value>>],
) -> v8::Local<'s, v8::Object> {
    let template = v8::Local::new(scope, template);
    // SAFETY: `template` is one of `v8_template`, of this isolate. `values` are as many as it has names, and none is empty.
    // `Option<Local>` is a pointer or null, as V8's `MaybeLocal`. V8 may put another handle in place of one, of the scope
    // that is open now, which is `scope`: all handles in `values` live as long as that.
    unsafe {
        let object = v8_new_instance(
            &raw const *template,
            &raw const *context,
            values.as_mut_ptr().cast(),
            values.len(),
        );
        // SAFETY: a handle of `scope`, see above.
        std::mem::transmute::<NonNull<v8::Object>, v8::Local<'s, v8::Object>>(object)
    }
}

unsafe extern "C" {
    // The `v8` crate does not have these. `std::span` goes as a pointer and a number, `v8::Local` as a pointer, each in a
    // register.
    #[link_name = "_ZN2v87Isolate13TryGetCurrentEv"]
    fn v8_isolate() -> *mut c_void;
    #[link_name = "_ZN2v818DictionaryTemplate3NewEPNS_7IsolateENSt4__Cr4spanIKNS3_17basic_string_viewIcNS3_11char_traitsIcEEEELm18446744073709551615EEE"]
    fn v8_template(isolate: *mut c_void, names: *const View, count: usize) -> NonNull<v8::Data>;
    #[link_name = "_ZN2v818DictionaryTemplate11NewInstanceENS_5LocalINS_7ContextEEENSt4__Cr4spanINS_10MaybeLocalINS_5ValueEEELm18446744073709551615EEE"]
    fn v8_new_instance(
        template: *const v8::Data,
        context: *const v8::Context,
        values: *mut c_void,
        count: usize,
    ) -> NonNull<v8::Object>;
}

#[cfg(test)]
mod tests {
    use isotape_protocol::EncodedValue;

    use super::*;
    use crate::codec::Maker;
    use crate::run::tests::{in_a_run, is_alone, with_6_mib_left};
    use crate::shared_bytes::SharedBytesById;

    /// Whoever writes a message knows how we hash, and can find two lists of names with one hash.
    #[test]
    fn names_with_the_same_hash_are_not_mixed_up() {
        if !is_alone("shapes::tests::names_with_the_same_hash_are_not_mixed_up") {
            return;
        }
        // After the first 8 bytes of the name, `hash` has `state(first)` in it, and the next 8 can undo the difference.
        let state = |word: u64| {
            let factor = 0x9e37_79b9_7f4a_7c15_u64;
            let start = (1_u64.rotate_left(5) ^ 16).wrapping_mul(factor);
            (start.rotate_left(5) ^ word)
                .wrapping_mul(factor)
                .rotate_left(5)
        };
        let [one, end] = [*b"someones", *b"property"].map(u64::from_le_bytes);
        // One in 256 gives a name that is ASCII.
        let mut others = (0..).map(|at| {
            let two = u64::from_le_bytes(*format!("n{at:07}").as_bytes().as_array().unwrap());
            (two, end ^ state(one) ^ state(two))
        });
        let (two, undone) = others.find(|(_, it)| it.to_le_bytes().is_ascii()).unwrap();
        let one = [one.to_le_bytes(), end.to_le_bytes()].concat();
        let two = [two.to_le_bytes(), undone.to_le_bytes()].concat();
        assert_eq!(hash(&[Str::OneByte(&one)]), hash(&[Str::OneByte(&two)]));

        in_a_run(
            || {},
            move |scope, _| {
                let context = scope.get_current_context();
                let shapes = Shapes::default();
                for (name, first) in [
                    (&one, USUAL_FIRST),
                    (&two, USUAL_FIRST),
                    (&one, 0),
                    (&two, 0),
                ] {
                    let mut times = 0;
                    let object = loop {
                        let mut values = [Some(v8::null(scope).into())];
                        let names = [Str::OneByte(name)];
                        if let Some(object) = shapes.object(scope, context, &names, &mut values) {
                            break object;
                        }
                        times += 1;
                    };
                    assert_eq!(times, first);
                    let key = v8::String::new_from_one_byte(scope, name, v8::NewStringType::Normal);
                    assert_eq!(
                        object.has_own_property(scope, key.unwrap().into()),
                        Some(true)
                    );
                }
            },
        );
    }

    /// Whoever sends a wrong message ends the process, so a run that is stopped must not read on to the wrong part.
    #[test]
    fn nothing_more_is_read_once_the_run_is_stopped() {
        if !is_alone("shapes::tests::nothing_more_is_read_once_the_run_is_stopped") {
            return;
        }
        // The first object has a text of UTF-16, and then a value of no kind there is. The text lies at an odd address, so we
        // copy it once more, and the program has too much memory.
        const UNITS: u32 = 8 << 20;
        let [one, two, three, four] = [0, 7, 14, 21].map(|shift| ((UNITS * 2 + 1) >> shift) as u8);
        let length = [one | 0x80, two | 0x80, three | 0x80, four];
        for count in [LONG_LIST as u8 - 1, LONG_LIST as u8] {
            let start = [&[0, 10, count, 11, 2, 2, b'a', 7][..], &length, &[0]].concat();
            let text = vec![b'x'; UNITS as usize * 2];
            let message = [&start[..], &text, &[2, b'b', 255]].concat();
            let result = with_6_mib_left(move |scope, control| {
                let context = scope.get_current_context();
                let shapes = Shapes::default();
                let mut maker = Maker {
                    scope,
                    control,
                    shared_bytes: &SharedBytesById::default(),
                    in_place: None,
                    file: None,
                    shapes: Some((&shapes, context)),
                    in_long_list: false,
                };
                let value = EncodedValue::at(&message[1..], 0).read(&mut maker);
                format!("{:?}", value.map(|_| ()))
            });
            assert_eq!(result, "Err(Sink(Heap))", "{count} objects");
        }
    }
}
