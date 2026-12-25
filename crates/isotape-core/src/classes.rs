//! The names of an object, known from another one that V8 keeps in the same way.
//!
//! V8 gives objects that were made alike one hidden class, which it calls a map. Two objects with the same class have the
//! same prototype, the same names in the same order, enumerable or not in the same places, and getters in the same places.
//! So all that is read once, and for the next object only the values.
//!
//! V8's API does not tell the class, so we read it from the object: [`words`].
//!
//! **What is known lives for one value.** It is found out and used in one [`walk`](crate::codec::walk), in which V8 runs no
//! code of the program, and dropped after it. So nobody can change an object between the look at a class and its use.
//!
//! **What V8 itself may change on a class meanwhile,** in place and without making a new one, by its sources
//! (`objects/map.h`, `map.cc`, `map-updater.cc`, `keys.cc`, `heap/mark-compact.cc`). Classes that come from one another share
//! one list of properties, and each has the number of those that are its own:
//!
//! - Where it lies: a collection moves it. So we keep an object that has it, never its address.
//! - The list of enumerable names, once somebody has asked for it (`InitializeFastPropertyEnumCache`). A copy.
//! - The list behind its own properties: a new class adds one there (`ShareDescriptor`), and what only classes that are gone
//!   had is cut off (`TrimDescriptorArray`). V8 then sorts its index of the names anew, by which it searches. The
//!   properties themselves stay in their places.
//! - Which list it has: a copy with more room, the same up to its number (`EnsureDescriptorSlack`).
//! - What kinds of values a field may hold, that it is no constant any more, that the class is out of date
//!   (`UpdateFieldType`, `ReplaceDescriptors`, `set_is_deprecated`). For that somebody has to write to an object. No
//!   program does meanwhile. V8 does when it makes the text of an error's `stack`, and isotape to new objects of its own: in
//!   [`check`], before any class is known, and for a global of ours that is asked for the first time. Even then names,
//!   order, attributes and whether it is a getter stay: `UpdateFieldType` checks that the property is a value, and all else
//!   makes a new class.
//! - The size of its objects, once enough of a constructor's were made (`CompleteInobjectSlackTracking`), and what V8 keeps
//!   about it for itself: which classes came from it, what compiled code relies on it, whose the list is. Nothing of that is
//!   about its properties.
//!
//! Its names, their order, their attributes and its prototype are never changed in place. Another prototype, another name
//! or a getter instead of a value is another class. Reading a value does not move an object to another class: a write does
//! (`JSObject::MigrateInstance`), and the first look at one of V8's own properties that are made only then, as `globalThis` has
//! them (`ReplaceAccessorWithDataProperty`). We read the class of each object anew, so that would be another one from then on.

use std::rc::Rc;
use std::sync::Once;

use crate::engine;

/// So many objects of a message, lists among them, are read the usual way without a look for others of their class. The last
/// of them is the first that others can be compared with. With fewer there is nothing to gain, and even the little that a
/// look costs showed in runs with a handful of objects.
const NO_LOOK_FIRST: u32 = 16;

/// This many objects of a class are read the usual way then. To read the names for all others costs as much as three or
/// four objects save.
const USUAL_FIRST: u32 = 4;

/// Classes that are known at a time, in groups. Which group a class belongs to follows from its address. If its group is
/// full, it takes the place of another.
const PLACES: usize = 64;
const GROUP: usize = 4;

/// Objects with more names, or more bytes of them, are read the usual way: what is known of a class takes memory of the
/// program.
const MOST_NAMES: u32 = 100;
const LONGEST_NAMES: usize = 1024;

/// What was found out while one value is read. No code of the program runs meanwhile, so it stays true.
pub(crate) struct Classes<'s> {
    /// How many objects are still to be read without a look at their class.
    no_look: u32,
    /// How many elements of arrays V8 is still asked about one by one, before the words are tried for them: see [`check`].
    ask_first: u32,
    /// Whether the words have been tried, so that the class of an array may be read.
    are_tried: bool,
    places: Vec<Option<Seen<'s>>>,
    /// An object without elements. There is one as soon as the words may be read: see [`check`].
    empty: Option<v8::Local<'s, v8::Object>>,
    /// Objects whose names were not read.
    pub(crate) known: u32,
    #[cfg(all(test, feature = "ptrcomp"))]
    pub(crate) moves: tests::Moves,
}

impl Default for Classes<'_> {
    fn default() -> Self {
        Self {
            no_look: NO_LOOK_FIRST,
            ask_first: NO_LOOK_FIRST,
            are_tried: CHECK.is_completed(),
            places: Vec::new(),
            empty: None,
            known: 0,
            #[cfg(all(test, feature = "ptrcomp"))]
            moves: tests::Moves::default(),
        }
    }
}

struct Seen<'s> {
    /// One that was read the usual way. It has the class, wherever that is now.
    object: v8::Local<'s, v8::Object>,
    names: Is<'s>,
}

enum Is<'s> {
    Read(u32),
    Unfit,
    Known(Rc<Names<'s>>),
}

/// The names of all objects of one class.
#[derive(Default)]
pub(crate) struct Names<'s> {
    all: Vec<Name<'s>>,
    /// As they stand in a message, one after another: the length, then Latin-1.
    written: Vec<u8>,
}

struct Name<'s> {
    key: v8::Local<'s, v8::Value>,
    units: usize,
    /// Where it ends in `written`.
    end: usize,
}

impl<'s> Names<'s> {
    /// Whether there may be one more, with so many units.
    pub(crate) fn has_room(&self, units: usize) -> bool {
        self.written.len() + units <= LONGEST_NAMES
    }

    /// The caller fills in the text.
    pub(crate) fn add(&mut self, key: v8::Local<'s, v8::Value>, units: usize) -> &mut [u8] {
        isotape_protocol::put_text_head(&mut self.written, units);
        let start = self.written.len();
        self.written.resize(start + units, 0);
        self.all.push(Name {
            key,
            units,
            end: start + units,
        });
        &mut self.written[start..]
    }

    pub(crate) fn count(&self) -> u32 {
        self.all.len() as u32
    }

    /// Its units, and how it stands in a message.
    pub(crate) fn written(&self, index: u32) -> (usize, &[u8]) {
        let index = index as usize;
        let start = index.checked_sub(1).map_or(0, |last| self.all[last].end);
        let name = &self.all[index];
        (name.units, &self.written[start..name.end])
    }

    pub(crate) fn key(&self, index: u32) -> v8::Local<'s, v8::Value> {
        self.all[index as usize].key
    }
}

/// What to do with an object.
pub(crate) enum Look<'s> {
    /// These are its names, and each has a value of its own.
    Known(Rc<Names<'s>>),
    /// Read it the usual way.
    Usual,
    /// So too, and [`Classes::learn`] its names.
    Learn,
}

impl<'s> Classes<'s> {
    pub(crate) fn look(
        &mut self,
        scope: &mut v8::PinScope<'s, '_>,
        object: v8::Local<'s, v8::Object>,
    ) -> Look<'s> {
        self.no_look = self.no_look.saturating_sub(1);
        if !words::ARE_READ || self.no_look > 0 {
            return Look::Usual;
        }
        // Before anything is read: this may collect garbage.
        let empty = if let Some(empty) = self.empty {
            empty
        } else if self.try_words(scope) {
            *self.empty.insert(v8::Object::new(scope))
        } else {
            return Look::Usual;
        };
        if self.places.is_empty() {
            return Look::Usual;
        }
        // Asked of each object, not only of the first of its class: what V8 keeps as a table can share a class with objects of
        // other names.
        if !words::class_has_names(object) {
            return Look::Usual;
        }
        let (true, Some(seen)) = self.place(object) else {
            return Look::Usual;
        };
        match &mut seen.names {
            Is::Read(times) if *times < USUAL_FIRST => {
                *times += 1;
                Look::Usual
            }
            Is::Unfit => Look::Usual,
            // Names that are numbers are not in the class.
            _ if !words::have_the_same_elements(object, empty) => Look::Usual,
            Is::Read(_) => Look::Learn,
            Is::Known(names) => {
                let names = names.clone();
                self.known += 1;
                Look::Known(names)
            }
        }
    }

    /// `object` is a plain one, and is being read the usual way.
    pub(crate) fn remember(&mut self, object: v8::Local<'s, v8::Object>) {
        if self.empty.is_none() || !words::class_has_names(object) {
            return;
        }
        if self.places.is_empty() {
            self.places.resize_with(PLACES, || None);
        }
        if let (false, place) = self.place(object) {
            let names = Is::Read(1);
            *place = Some(Seen { object, names });
        }
    }

    /// `names` are those of `object`, or `None` if they are not for others to have.
    pub(crate) fn learn(
        &mut self,
        object: v8::Local<'s, v8::Object>,
        names: Option<Names<'s>>,
    ) -> Option<Rc<Names<'s>>> {
        let names = names.map(Rc::new);
        // The collector may have moved the class since `look`: then it has another place.
        let is = names.clone().map_or(Is::Unfit, Is::Known);
        *self.place(object).1 = Some(Seen { object, names: is });
        names
    }

    /// Whether the class of `object` has a place, and that, or the one it can take.
    fn place(&mut self, object: v8::Local<'s, v8::Object>) -> (bool, &mut Option<Seen<'s>>) {
        let group = words::mixed(object) % (PLACES / GROUP);
        let group = &mut self.places[group * GROUP..][..GROUP];
        let has = |seen: &Seen| words::have_one_class(object, seen.object);
        let found = group
            .iter()
            .position(|place| place.as_ref().is_some_and(has));
        let free = || group.iter().position(Option::is_none).unwrap_or(0);
        let at = found.unwrap_or_else(free);
        (found.is_some(), &mut group[at])
    }

    pub(crate) fn may_have(names: u32) -> bool {
        names <= MOST_NAMES
    }

    /// Whether an element of `array` can be a getter. V8 has a getter only in arrays whose elements it keeps as a table, as
    /// it does those with an index far behind the others.
    pub(crate) fn may_have_getters(
        &mut self,
        scope: &mut v8::PinScope<'s, '_>,
        array: v8::Local<'s, v8::Object>,
    ) -> bool {
        if !self.are_tried {
            self.ask_first = self.ask_first.saturating_sub(1);
            self.are_tried = self.ask_first == 0 && self.try_words(scope);
        }
        !self.are_tried || words::elements_are_a_table(array)
    }

    /// Whether the words may be read. If not, nobody asks once more for each object and element of this value.
    fn try_words(&mut self, scope: &mut v8::PinScope<'_, '_>) -> bool {
        let may_be_read = check(scope);
        if !may_be_read {
            (self.no_look, self.ask_first) = (u32::MAX, u32::MAX);
        }
        may_be_read
    }
}

/// What we read of V8's memory. Each address is used at once: every function begins with the handle, and nothing in here
/// asks V8 for anything, so no collection comes in between.
#[cfg(all(
    feature = "ptrcomp",
    any(target_os = "linux", target_os = "macos"),
    target_endian = "little",
    target_pointer_width = "64"
))]
mod words {
    // Where the words are is in V8's sources. The first two are in `include/v8-internal.h` too, for whoever builds on V8.
    const _: () = assert!(
        crate::engine::is_v8([15, 8, 62, 113]),
        "another V8. If cargo runs outside the repository of isotape, it has not read `.cargo/config.toml`: see `How a build gets it` in docs/v8-bump.md. Else compare `classes.rs` with its `Map` and `JSObject`, see docs/v8-bump.md, then change the numbers"
    );

    /// `kHeapObjectMapOffset`: the class of whatever lies on V8's heap.
    const CLASS: usize = 0;
    /// `kMapInstanceTypeOffset`: in a class, 16 bits that say what its objects are.
    const TYPE: usize = 8;
    /// `kJSObjectType`: an object without content of its own kind, without interceptors and access checks.
    const PLAIN: u16 = 0x421;
    /// `JSObject::elements_`: the properties whose names are numbers.
    const ELEMENTS: usize = 8;
    /// `Map::bit_field2_`: 8 bits, of which `Bits2::ElementsKindBits` begin at the third.
    const ELEMENTS_KIND: usize = 11;
    const ELEMENTS_KIND_SHIFT: u8 = 2;
    /// `HOLEY_FROZEN_ELEMENTS`: up to this kind the elements of an array are a list of values. Behind it is the table.
    const LAST_LIST: u8 = 11;
    /// `Map::bit_field3_`
    const BITS: usize = 12;
    /// `Map::Bits3::IsDictionaryMapBit`: V8 keeps objects with many names, or from which some were deleted, as tables.
    /// Then the names are not in the class, and an object with others may have it too.
    const IS_TABLE: u32 = 1 << 21;

    pub(super) const ARE_READ: bool = true;

    /// The address of its class, mixed. Another after a collection has moved that.
    pub(super) fn mixed(object: v8::Local<'_, v8::Object>) -> usize {
        // Classes lie side by side, a few words each.
        (class(object).wrapping_mul(0x9e37_79b9) >> 16) as usize
    }

    pub(super) fn have_one_class(
        one: v8::Local<'_, v8::Object>,
        other: v8::Local<'_, v8::Object>,
    ) -> bool {
        class(one) == class(other)
    }

    /// Both are plain objects: `{}`, or one of which [`class_has_names`] is true.
    pub(super) fn have_the_same_elements(
        one: v8::Local<'_, v8::Object>,
        other: v8::Local<'_, v8::Object>,
    ) -> bool {
        // SAFETY: a plain object has three words before its own properties: the class, the properties that did not fit, the
        // elements. The addresses come from the handles just now, and nothing here can move the objects.
        let elements =
            |object| unsafe { address(object).wrapping_add(ELEMENTS).cast::<u32>().read() };
        elements(one) == elements(other)
    }

    /// Whether every object of its class has its names, and is plain.
    pub(super) fn class_has_names(object: v8::Local<'_, v8::Object>) -> bool {
        let class = whole_class(object);
        // SAFETY: nothing here can move the class. It is longer than what we read of it. V8's other threads may mark it
        // meanwhile; they write to none of these fields.
        let (kind, bits) = unsafe {
            let kind = class.wrapping_add(TYPE).cast::<u16>().read();
            (kind, class.wrapping_add(BITS).cast::<u32>().read())
        };
        kind == PLAIN && bits & IS_TABLE == 0
    }

    pub(super) fn class(object: v8::Local<'_, v8::Object>) -> u32 {
        // SAFETY: whatever lies on V8's heap begins with its class. The address comes from the handle just now, and nothing
        // here can move the object.
        unsafe { address(object).wrapping_add(CLASS).cast::<u32>().read() }
    }

    pub(super) fn elements_are_a_table(array: v8::Local<'_, v8::Object>) -> bool {
        // SAFETY: as in `class_has_names`. V8 writes this field only while it makes a class.
        let bits = unsafe { whole_class(array).wrapping_add(ELEMENTS_KIND).read() };
        bits >> ELEMENTS_KIND_SHIFT > LAST_LIST
    }

    /// The address of its class. Good until V8 is asked for anything.
    fn whole_class(object: v8::Local<'_, v8::Object>) -> *const u8 {
        let class = class(object) as usize;
        // All of a program's heap lies in the same 4 GiB, and a compressed pointer, which has its lowest bit set, is the
        // lower half of the whole one.
        address(object).map_addr(|address| address & !0xffff_ffff | (class - 1))
    }

    /// Good until V8 is asked for anything.
    fn address(object: v8::Local<'_, v8::Object>) -> *const u8 {
        // SAFETY: a `v8::Local` points to a place that V8's collector keeps up to date, with the address of the object and
        // its lowest bit set. It is alive as long as the scope it is borrowed from.
        let tagged = unsafe { (&raw const *object).cast::<*const u8>().read() };
        tagged.wrapping_sub(1)
    }
}

/// Without pointer compression, or on another system, nothing is read, and every object is read the usual way.
#[cfg(not(all(
    feature = "ptrcomp",
    any(target_os = "linux", target_os = "macos"),
    target_endian = "little",
    target_pointer_width = "64"
)))]
mod words {
    type Object<'s> = v8::Local<'s, v8::Object>;

    pub(super) const ARE_READ: bool = false;

    pub(super) fn mixed(_: Object<'_>) -> usize {
        0
    }
    pub(super) fn have_one_class(_: Object<'_>, _: Object<'_>) -> bool {
        false
    }
    pub(super) fn have_the_same_elements(_: Object<'_>, _: Object<'_>) -> bool {
        false
    }
    pub(super) fn class_has_names(_: Object<'_>) -> bool {
        false
    }
    pub(super) fn elements_are_a_table(_: Object<'_>) -> bool {
        true
    }
}

static CHECK: Once = Once::new();

/// Ends the process if the words are not where we read them. Once for a process, before the first is used, with objects of
/// our own. `false` if V8 did not make those: then nobody may read a word yet. This does not keep a run that is being stopped
/// from being read: V8 may well make them there. `Values::shape` in `codec.rs` does, it asks before each value.
fn check(scope: &mut v8::PinScope<'_, '_>) -> bool {
    if words::ARE_READ && !CHECK.is_completed() {
        v8::scope!(let scope, scope);
        if let Some(wrong) = what_is_wrong(scope) {
            if let Some(wrong) = wrong {
                engine::die(format!(
                    "this build of V8 keeps its objects in another way than isotape reads them ({wrong}); build \
                     isotape with the V8 that `.cargo/config.toml` in its repository names"
                ));
            }
            CHECK.call_once(|| {});
        }
    }
    CHECK.is_completed()
}

/// `None` if V8 did not make the objects as we asked.
fn what_is_wrong(scope: &mut v8::PinScope<'_, '_>) -> Option<Option<&'static str>> {
    use words::{class_has_names, elements_are_a_table, have_one_class, have_the_same_elements};

    #[cfg(all(test, feature = "ptrcomp"))]
    if tests::V8_MAKES_NONE.take() {
        return None;
    }
    let runs = v8::Function::new(
        scope,
        |_: &mut v8::PinScope, _: v8::FunctionCallbackArguments, _: v8::ReturnValue| {},
    )?;
    let scope = &*scope;
    let value = v8::null(scope).into();
    let key = |name: &str| v8::String::new(scope, name).map(v8::Local::<v8::Name>::from);
    let with = |names: &[&str]| {
        let object = v8::Object::new(scope);
        for name in names {
            let is_made = object.create_data_property(scope, key(name)?, value);
            is_made.filter(|is_made| *is_made)?;
        }
        Some(object)
    };
    let (none, also_none) = (v8::Object::new(scope), v8::Object::new(scope));
    let (one, other) = (with(&["one"])?, with(&["other"])?);
    let numbers = with(&["one", "0"])?;
    // V8 marks the class of an object with this name, in the same word, and that of every table too.
    let marked = with(&["then"])?;
    let getter = with(&[])?;
    let nothing = v8::undefined(scope).into();
    let runs = v8::PropertyDescriptor::new_from_get_set(runs.into(), nothing);
    let is_made = getter.define_property(scope, key("one")?, &runs);
    is_made.filter(|is_made| *is_made)?;
    let table = v8::Object::with_prototype_and_properties(
        scope,
        none.get_prototype(scope)?,
        &[key("one")?],
        &[value],
    );
    let array = v8::Array::new(scope, 0).into();
    let list = v8::Array::new_with_elements(scope, &[value, value]);
    let array_with_getter = v8::Array::new_with_elements(scope, &[value, value]);
    let is_made = array_with_getter.define_property(scope, key("1")?, &runs);
    is_made.filter(|is_made| *is_made)?;
    // A program may have run in here before. V8 notes at the class of `{}` which others came from it, up to a bound, and
    // behind that each object gets a class of its own. So nothing here counts on one class for two objects with names.
    let expected = [
        ("the class", have_one_class(none, also_none)),
        ("the class with a name", !have_one_class(one, none)),
        ("the class of other names", !have_one_class(one, other)),
        ("the class with a getter", !have_one_class(one, getter)),
        ("no elements", have_the_same_elements(one, none)),
        ("the elements", !have_the_same_elements(one, numbers)),
        (
            "a class with names",
            [none, one, marked].into_iter().all(class_has_names),
        ),
        ("a table", !class_has_names(table)),
        ("the type", !class_has_names(array)),
        (
            "the elements of an array",
            !elements_are_a_table(list.into()),
        ),
        (
            "an array with a getter",
            elements_are_a_table(array_with_getter.into()),
        ),
    ];
    Some(
        expected
            .iter()
            .find(|(_, is_so)| !is_so)
            .map(|(what, _)| *what),
    )
}

#[cfg(all(test, feature = "ptrcomp"))]
mod tests {
    use std::cell::Cell;

    use isotape_protocol::write_value;

    use super::{Classes, GROUP, Look, NO_LOOK_FIRST, Names, PLACES, words};
    use crate::codec;
    use crate::control::Stop;
    use crate::counts;
    use crate::outcome::Limit;
    use crate::run::tests::{in_a_run, is_alone, is_alone_with_flag};

    thread_local! {
        /// The next check on this thread gets no objects from V8.
        pub(super) static V8_MAKES_NONE: Cell<bool> = const { Cell::new(false) };
    }

    /// Makes one random value at each call: lists of objects that were made alike, with something odd here and there.
    /// Between two calls it changes objects of the values before.
    const PROGRAM: &str = include_str!("classes/random.js");

    /// Moves the hidden classes in the middle of a message: V8 collects all garbage at one of the places where the codec
    /// asks V8 for something about an object.
    #[derive(Default)]
    pub(crate) struct Moves {
        /// So many places are passed before.
        at: Option<u32>,
        passed: u32,
        has_moved: bool,
    }

    impl Moves {
        pub(crate) fn pass<'s>(
            &mut self,
            scope: &mut v8::PinScope<'s, '_>,
            object: v8::Local<'s, v8::Object>,
        ) {
            if self.at == Some(self.passed) {
                let before = words::class(object);
                // One collection: a second one could move it back.
                scope.request_garbage_collection_for_testing(v8::GarbageCollectionType::Full);
                self.has_moved = words::class(object) != before;
            }
            self.passed += 1;
        }
    }

    /// Between two objects, and while the names of one are read for its class: a collection at each of these places in turn.
    #[test]
    fn a_class_may_move_in_the_middle_of_a_message() {
        let name = "classes::tests::a_class_may_move_in_the_middle_of_a_message";
        // Otherwise V8 moves only what lies on pages with much garbage, and does not collect when a test asks for it.
        if !is_alone_with_flag(name, "--compact-on-every-full-gc --expose-gc") {
            return;
        }
        in_a_run(
            || {},
            |scope, control| {
                leave_the_first_pages(scope);
                // Two kinds in turn, with the same names in another order.
                let program = "Array.from({ length: 24 }, (_, i) => (i % 2 ? { a: i, b: 'x' } : { b: i, a: 'x' }))";
                let list = run(scope, program);
                let mut read = |no_look, at| {
                    let mut message = Vec::new();
                    let seen = codec::walk(scope, control, |values| {
                        values.classes.no_look = no_look;
                        values.classes.moves.at = at;
                        let list = values.own(list);
                        write_value(&mut message, values, &list, u32::MAX).unwrap();
                        let classes = &values.classes;
                        (classes.known, classes.moves.passed, classes.moves.has_moved)
                    });
                    (message, seen)
                };
                let (usual, _) = read(u32::MAX, None);
                let (message, (known, places, _)) = read(0, None);
                assert!(message == usual);
                // The list, 24 objects, and the two names of each kind.
                assert_eq!((known, places), (24 - 2 * 5, 25 + 2 * 2));
                // The first is the list. Its class has been there since before the program.
                let mut stayed = Vec::new();
                for at in 1..places {
                    let (message, (known, _, has_moved)) = read(0, Some(at));
                    assert!(message == usual, "{at}");
                    // What has moved is not found again, and learned once more.
                    assert!(known >= 4, "{at}: {known}");
                    if !has_moved {
                        stayed.push(at);
                    }
                }
                assert!(
                    stayed.is_empty(),
                    "no class moved at {stayed:?} of {places}"
                );
            },
        );
    }

    /// Where a class was, another can lie after a collection. So nobody may go by its old address. Here nobody does: a class
    /// that has moved is still known.
    #[test]
    fn a_class_is_known_by_an_object_and_not_by_its_address() {
        let name = "classes::tests::a_class_is_known_by_an_object_and_not_by_its_address";
        if !is_alone_with_flag(name, "--compact-on-every-full-gc --expose-gc") {
            return;
        }
        let known = in_a_run(
            || {},
            |scope, _| {
                leave_the_first_pages(scope);
                let program = "Array.from({ length: 400 }, (_, i) => [1, 2, 3, 4, 5, 6].map((it) => ({ ['name' + i]: it })))";
                let kinds = run(scope, program).cast::<v8::Array>();
                let mut all = Vec::new();
                for kind in 0..kinds.length() {
                    let objects = kinds.get_index(scope, kind).unwrap().cast::<v8::Array>();
                    let mut classes = Classes {
                        no_look: 0,
                        ..Classes::default()
                    };
                    let [.., last] = [0, 1, 2, 3, 4, 5].map(|at| {
                        let object = objects.get_index(scope, at).unwrap().cast();
                        match classes.look(scope, object) {
                            Look::Usual => classes.remember(object),
                            Look::Learn => {
                                classes.learn(object, Some(Names::default()));
                            }
                            Look::Known(_) => {}
                        }
                        object
                    });
                    assert_eq!(classes.known, 1);
                    all.push((classes, last, words::class(last), words::mixed(last)));
                }
                scope.request_garbage_collection_for_testing(v8::GarbageCollectionType::Full);
                let mut known = 0;
                for (mut classes, object, class, mixed) in all {
                    if words::class(object) == class {
                        continue;
                    }
                    // Its new address mostly leads to another group. We want to know what is found there, so all move along.
                    let groups = PLACES / GROUP;
                    let further =
                        (groups + words::mixed(object) % groups - mixed % groups) % groups;
                    classes.places.rotate_right(further * GROUP);
                    assert!(matches!(classes.look(scope, object), Look::Known(_)));
                    known += 1;
                }
                known
            },
        );
        assert!(known > 200, "only {known} of 400 classes have moved");
    }

    /// V8 keeps objects with the same getter or setter under one class. Here each lies in the next, so the names of the fifth
    /// would be learned before anybody has read its `last`. A setter alone would then be read as `undefined`.
    #[test]
    fn a_class_with_a_name_that_does_not_cross_is_not_learned() {
        if !is_alone("classes::tests::a_class_with_a_name_that_does_not_cross_is_not_learned") {
            return;
        }
        in_a_run(
            || {},
            |scope, control| {
                for last in [
                    "{ set: runs, enumerable: true }",
                    "{ get: runs, enumerable: true }",
                    "{ value: 1, enumerable: false }",
                ] {
                    let program = format!(
                        "(() => {{ const runs = () => {{}}; let it = null; for (let i = 0; i < 20; i++) {{ \
                         it = {{ a: 1, inner: it }}; Object.defineProperty(it, 'last', {last}); }} return it; }})()"
                    );
                    let value = run(scope, &program);
                    let object = value.cast::<v8::Object>();
                    let inner = v8::String::new(scope, "inner").unwrap().into();
                    let next = object.get(scope, inner).unwrap().cast();
                    assert!(words::have_one_class(object, next), "{last}");
                    let mut read = |no_look| {
                        codec::walk(scope, control, |values| {
                            values.classes.no_look = no_look;
                            let value = values.own(value);
                            let end = write_value(&mut Vec::new(), values, &value, u32::MAX);
                            // It names the place, which is the innermost.
                            format!("{:?}", end.unwrap_err())
                        })
                    };
                    assert_eq!(read(u32::MAX), read(0), "{last}");
                }
            },
        );
    }

    /// The pages that V8 fills before a program starts never move. A collection finds more room on them, and moves classes from
    /// other pages there. So this takes what room they have, and once more after a collection. Each prototype has a class
    /// of its own, and so has what inherits from it.
    fn leave_the_first_pages(scope: &mut v8::PinScope<'_, '_>) {
        run(scope, "globalThis.kept = []");
        let program = "kept.push(Array.from({ length: 5000 }, () => Object.create({}))); 0";
        run(scope, program);
        scope.request_garbage_collection_for_testing(v8::GarbageCollectionType::Full);
        run(scope, program);
    }

    fn run<'s>(scope: &v8::PinScope<'s, '_>, program: &str) -> v8::Local<'s, v8::Value> {
        let source = v8::String::new(scope, program).unwrap();
        let name = v8::String::new(scope, "program.js").unwrap().into();
        let origin =
            v8::ScriptOrigin::new(scope, name, 0, 0, false, 0, None, false, false, false, None);
        let script = counts::script(scope, source, &origin).unwrap();
        script.run(scope).unwrap()
    }

    /// V8 notes at the class of `{}` what became of objects that began with it, up to a bound. Behind that, objects made
    /// alike have a class of their own each.
    #[test]
    fn no_program_can_make_the_check_fail() {
        if !is_alone("classes::tests::no_program_can_make_the_check_fail") {
            return;
        }
        let have_one_class = in_a_run(
            || {},
            |scope, _| {
                let program =
                    "const kept = Array.from({ length: 2000 }, (_, i) => ({ ['n' + i]: null }));
                    const heirs = kept.map((it) => Object.setPrototypeOf({}, it));
                    [0, 1].map(() => { const it = {}; it.one = null; return it; })";
                let made = run(scope, program).cast::<v8::Array>();
                let [one, same] = [0, 1].map(|at| made.get_index(scope, at).unwrap().cast());
                assert!(super::check(scope));
                words::have_one_class(one, same)
            },
        );
        assert!(!have_one_class, "the program has to reach the bound");
    }

    /// The words are tried with objects made in the program's isolate. Whoever has no use for them, or is being stopped, does
    /// not pay for that.
    #[test]
    fn the_words_are_tried_only_when_they_are_read() {
        if !is_alone("classes::tests::the_words_are_tried_only_when_they_are_read") {
            return;
        }
        let [few, many] = [NO_LOOK_FIRST - 2, 100].map(|count| {
            format!("Object.fromEntries(Array.from({{ length: {count} }}, (_, i) => ['n' + i, {{ a: 1 }}]))")
        });
        assert_eq!(are_tried_after([few, many]), [false, true]);
    }

    #[test]
    fn the_words_are_tried_too_when_the_class_of_an_array_is_read() {
        if !is_alone("classes::tests::the_words_are_tried_too_when_the_class_of_an_array_is_read") {
            return;
        }
        let [few, many] = [NO_LOOK_FIRST - 1, NO_LOOK_FIRST]
            .map(|count| format!("Array.from({{ length: {count} }}, () => 1)"));
        assert_eq!(are_tried_after([few, many]), [false, true]);
    }

    /// Reads these values, and says after each whether the words have been tried in this process.
    fn are_tried_after(programs: [String; 2]) -> [bool; 2] {
        in_a_run(
            || {},
            move |scope, control| {
                programs.map(|program| {
                    let value = run(scope, &program);
                    codec::walk(scope, control, |values| {
                        let value = values.own(value);
                        write_value(&mut Vec::new(), values, &value, u32::MAX).unwrap();
                    });
                    super::CHECK.is_completed()
                })
            },
        )
    }

    #[test]
    fn the_words_are_not_tried_in_a_run_that_is_stopped() {
        if !is_alone("classes::tests::the_words_are_not_tried_in_a_run_that_is_stopped") {
            return;
        }
        in_a_run(
            || {},
            |scope, control| {
                let many = run(scope, "Array.from({ length: 100 }, () => ({ a: 1 }))");
                control.stop(Stop::Limit(Limit::Wall));
                let end = codec::walk(scope, control, |values| {
                    let many = values.own(many);
                    write_value(&mut Vec::new(), values, &many, u32::MAX)
                });
                assert!(end.is_err() && !super::CHECK.is_completed());
            },
        );
    }

    /// As long as the words were not tried, none is read. Within one message nobody tries again, in the next one they do.
    #[test]
    fn without_the_check_all_is_read_the_usual_way() {
        if !is_alone("classes::tests::without_the_check_all_is_read_the_usual_way") {
            return;
        }
        in_a_run(
            || {},
            |scope, control| {
                // In the first list an object asks first, in the second an element: by then there was only one object, the list.
                let [many, numbers] = ["({ a: 1 })", "1"]
                    .map(|it| run(scope, &format!("Array.from({{ length: 100 }}, () => {it})")));
                V8_MAKES_NONE.set(true);
                codec::walk(scope, control, |values| {
                    let numbers = values.own(numbers);
                    write_value(&mut Vec::new(), values, &numbers, u32::MAX).unwrap();
                });
                assert!(!V8_MAKES_NONE.get() && !super::CHECK.is_completed());
                let mut read = || {
                    let mut message = Vec::new();
                    let known = codec::walk(scope, control, |values| {
                        let many = values.own(many);
                        write_value(&mut message, values, &many, u32::MAX).unwrap();
                        values.classes.known
                    });
                    (message, known, super::CHECK.is_completed())
                };
                // Only the first try fails, so a second one in the same message would show.
                V8_MAKES_NONE.set(true);
                let (usual, known, are_tried) = read();
                assert!(!V8_MAKES_NONE.get(), "nobody tried");
                assert_eq!((known, are_tried), (0, false));
                let (message, known, are_tried) = read();
                assert!(known > 50 && are_tried, "{known}");
                assert!(message == usual);
            },
        );
    }

    /// Random programs, ordinary and hostile. What crosses must not depend on what was read before it: the same bytes with the
    /// same size, or the same refusal of the same place.
    #[test]
    fn an_object_is_read_the_same_whatever_was_read_before() {
        if !is_alone("classes::tests::an_object_is_read_the_same_whatever_was_read_before") {
            return;
        }
        let (known, written, refused) = in_a_run(
            || {},
            |scope, control| {
                let made = run(scope, PROGRAM);
                let made = made.try_cast::<v8::Array>().unwrap();
                let [next, ran] = [0, 1].map(|at| {
                    let function = made.get_index(scope, at).unwrap();
                    function.try_cast::<v8::Function>().unwrap()
                });
                let nothing: v8::Local<v8::Value> = v8::undefined(scope).into();
                let (mut known, mut written, mut refused) = (0, 0, 0);
                for round in 0..4000 {
                    v8::scope!(let scope, scope);
                    let value = next
                        .call(scope, nothing, &[])
                        .expect("the program does not throw");
                    // Often it ends for this in the middle of an object.
                    let most = if round % 4 == 0 { round * 7 } else { u32::MAX };
                    let mut read = |no_look: u32| {
                        let mut message = Vec::new();
                        let end = codec::walk(scope, control, |values| {
                            values.classes.no_look = no_look;
                            if no_look == u32::MAX {
                                // Without any word of V8's memory, so V8 is asked about each element too.
                                values.classes.ask_first = u32::MAX;
                                values.classes.are_tried = false;
                            }
                            let value = values.own(value);
                            let end = write_value(&mut message, values, &value, most);
                            known += values.classes.known;
                            end
                        });
                        end.map(|size| (size, message))
                            .map_err(|error| format!("{error:?}"))
                    };
                    // Never by the class, as early as can be, and as in a run.
                    let [usual, by_class, as_in_a_run] =
                        [u32::MAX, 0, NO_LOOK_FIRST].map(&mut read);
                    let ran = ran.call(scope, nothing, &[]).unwrap();
                    assert_eq!(ran.int32_value(scope), Some(0), "code of the program ran");
                    assert!(
                        usual == by_class,
                        "round {round}: {usual:?}, by class {by_class:?}"
                    );
                    assert!(
                        usual == as_in_a_run,
                        "round {round}: {usual:?}, in a run {as_in_a_run:?}"
                    );
                    match usual {
                        Ok(_) => written += 1,
                        Err(_) => refused += 1,
                    }
                }
                (known, written, refused)
            },
        );
        assert!(super::CHECK.is_completed(), "nobody tried the words");
        assert!(
            known > 20_000 && written > 1000 && refused > 1000,
            "{known} {written} {refused}"
        );
    }
}
