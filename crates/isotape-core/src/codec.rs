//! Values between V8's heap and a message. The format is `isotape-protocol`'s; here are the two
//! ends of it that know V8's handles.
//!
//! Reading a value out runs no code of the program. Three things see to it: a Proxy is refused
//! before anything is asked of it; the whole walk happens where V8 throws instead of entering
//! JavaScript, so a getter does not run; and V8 enters native functions even there, so ours look
//! at [`Walking`] and do nothing. V8 has one of its own that a program can put under any name: the getter of
//! `stack`. It finds nothing where [`Values::nobody`] is its `this`, and [`Values::has_stack`] tells of arrays.

use std::cell::{Cell, OnceCell};
use std::io;
use std::rc::Rc;

use isotape_protocol::{
    ALIGNED_FROM, DecodeError, Elements, Members, Problem, Shape, Sink, Source, Str,
};

use crate::classes::{self, Classes, Look, Names};
use crate::control::Control;
use crate::counts;
use crate::file::{self, BytesFile};
use crate::heap;
use crate::in_place::Message;
use crate::malloc;
use crate::shapes::{self, Shapes};
use crate::shared_bytes::{self, SharedBytesById};

/// Longer names of classes are cut in the text of a refusal.
const LONGEST_NAME: usize = 100;

/// Set in a slot of the isolate while a value is read out. A native function that is called then
/// was put there as a getter.
#[derive(Default)]
pub(crate) struct Walking {
    now: Cell<bool>,
    called: Cell<bool>,
    /// An error of ours, for its getter of `stack`, and that name. Made when the first array is read.
    error: OnceCell<(v8::Global<v8::Object>, v8::Global<v8::String>)>,
}

impl Walking {
    /// Every native function asks this first and returns at once if it is true.
    pub(crate) fn is_getter(scope: &v8::PinScope<'_, '_>) -> bool {
        let Some(walking) = scope.get_slot::<Self>() else {
            return false;
        };
        if walking.now.get() {
            walking.called.set(true);
        }
        walking.now.get()
    }
}

/// Lets `read` look at values of the program without running any of its code.
pub(crate) fn walk<R>(
    scope: &mut v8::PinScope<'_, '_>,
    control: &Control,
    read: impl FnOnce(&mut Values<'_, '_, '_>) -> R,
) -> R {
    without_code(scope, |scope| {
        classes::check(scope);
        let mut values = Values {
            scope,
            control,
            prototypes: [None; 4],
            nobody: None,
            ask_elements: None,
            classes: Classes::default(),
        };
        let result = read(&mut values);
        counts::known_names(values.classes.known);
        result
    })
}

/// No code of the program runs in `body`, whatever it asks of V8.
pub(crate) fn without_code<R>(
    scope: &mut v8::PinScope<'_, '_>,
    body: impl FnOnce(&mut v8::PinScope<'_, '_>) -> R,
) -> R {
    let set = |scope: &v8::PinScope<'_, '_>, now| {
        let walking = scope.get_slot::<Walking>().expect("set with the isolate");
        walking.now.set(now);
        walking.called.set(false);
    };
    set(scope, true);
    // The scopes inside take it over. Without it each call into V8 looks it up, for one more handle.
    scope.get_current_context();
    let result = {
        v8::scope!(let scope, scope);
        // Takes the exceptions of refused getters.
        v8::tc_scope!(let caught, scope);
        v8::disallow_javascript_execution_scope!(
            let scope, caught, v8::OnFailure::ThrowOnFailure
        );
        body(scope)
    };
    set(scope, false);
    result
}

/// Whose own instances cross.
#[derive(Clone, Copy)]
enum Class {
    Object,
    Array,
    Date,
    Uint8Array,
}

/// The program's values, for the codec to read.
pub(crate) struct Values<'a, 's, 'i> {
    scope: &'a mut v8::PinScope<'s, 'i>,
    control: &'a Control,
    /// See [`Self::is_direct`]. Looked up when first needed.
    prototypes: [Option<v8::Local<'s, v8::Value>>; 4],
    /// See [`Self::nobody`]. Made when first needed.
    nobody: Option<v8::Local<'s, v8::Object>>,
    /// Whether to ask of each element if it is a value of the array's own: the program put an element on
    /// a prototype of arrays, or an array of this message [`has_stack`](Self::has_stack). Looked up when first needed.
    ask_elements: Option<bool>,
    pub(crate) classes: Classes<'s>,
}

impl<'s> Values<'_, 's, '_> {
    /// Handles of the program live in outer scopes; the walk needs its own.
    pub(crate) fn own(&self, value: v8::Local<'_, v8::Value>) -> v8::Local<'s, v8::Value> {
        v8::Local::new(self.scope, value)
    }

    fn object(&mut self, value: v8::Local<'s, v8::Value>) -> Shape<Keys<'s>> {
        #[cfg(test)]
        self.classes.moves.pass(self.scope, value.cast());
        let learns = match self.classes.look(self.scope, value.cast()) {
            Look::Known(names) => {
                return Shape::Object {
                    count: names.count(),
                    keys: Keys::Known(names),
                };
            }
            Look::Usual => false,
            Look::Learn => true,
        };
        if value.is_proxy() {
            return refused("a Proxy");
        }
        if value.is_function() {
            return refused("a function");
        }
        let object = value.cast::<v8::Object>();
        let Some(prototype) = object.get_prototype(self.scope) else {
            return refused("not a plain object");
        };
        if prototype.is_null() {
            // An object of WebAssembly itself, a struct or an array, looks like an empty one from outside. V8 has
            // no question for it, but this changes nothing for any other object, and fails for one of those.
            if object.set_prototype(self.scope, prototype) != Some(true) {
                return refused("a WebAssembly object");
            }
            return self.plain(object);
        }
        if self.is_direct(prototype, Class::Object) {
            let shape = self.plain(object);
            let Shape::Object {
                count,
                keys: Keys::List(keys),
            } = shape
            else {
                return shape;
            };
            if !learns {
                self.classes.remember(object);
                return shape;
            }
            let names = self.names(object, keys);
            return match self.classes.learn(object, names) {
                Some(names) => Shape::Object {
                    count,
                    keys: Keys::Known(names),
                },
                None => shape,
            };
        }
        if let Ok(array) = value.try_cast::<v8::Array>()
            && self.is_direct(prototype, Class::Array)
        {
            let length = array.length();
            if length > 0 && self.ask_elements != Some(true) && self.has_stack(object) {
                self.ask_elements = Some(true);
            }
            return Shape::Array { length };
        }
        if let Ok(bytes) = value.try_cast::<v8::Uint8Array>()
            && self.is_direct(prototype, Class::Uint8Array)
        {
            return Shape::Bytes(bytes.byte_length());
        }
        if let Ok(date) = value.try_cast::<v8::Date>()
            && self.is_direct(prototype, Class::Date)
        {
            return Shape::Date(date.value_of());
        }
        self.instance(object)
    }

    /// The `keys` of `object`, for all of its hidden class. `None` if the usual way has to look at each.
    fn names(
        &mut self,
        object: v8::Local<'s, v8::Object>,
        keys: v8::Local<'s, v8::Array>,
    ) -> Option<Names<'s>> {
        if !Classes::may_have(keys.length()) {
            return None;
        }
        let mut names = Names::default();
        for index in 0..keys.length() {
            #[cfg(test)]
            self.classes.moves.pass(self.scope, object);
            let key = keys.get_index(self.scope, index)?;
            let text = key.try_cast::<v8::String>().ok()?;
            let units = text.length();
            if !names.has_room(units) || !text.contains_only_onebyte() {
                return None;
            }
            let attributes = object.get_property_attributes(self.scope, key)?;
            if attributes.is_dont_enum() {
                return None;
            }
            self.has_value(object, |scope| v8::Local::new(scope, key))
                .ok()?;
            let into = names.add(key, units);
            text.write_one_byte_v2(self.scope, 0, into, v8::WriteFlags::empty());
        }
        Some(names)
    }

    /// Whether an object with this prototype is of the class itself, not of a subclass. Asks a new
    /// object: V8 takes its prototype from where the program cannot change it.
    fn is_direct(&mut self, prototype: v8::Local<'s, v8::Value>, class: Class) -> bool {
        let scope = &*self.scope;
        let known = self.prototypes[class as usize].get_or_insert_with(|| {
            let new: Option<v8::Local<v8::Object>> = match class {
                Class::Object => Some(v8::Object::new(scope)),
                Class::Array => Some(v8::Array::new(scope, 0).into()),
                Class::Date => v8::Date::new(scope, 0.0).map(Into::into),
                Class::Uint8Array => v8::ArrayBuffer::maybe_new(scope, 0)
                    .and_then(|buffer| v8::Uint8Array::new(scope, buffer, 0, 0))
                    .map(Into::into),
            };
            new.and_then(|new| new.get_prototype(scope))
                .unwrap_or_else(|| v8::undefined(scope).into())
        });
        *known == prototype
    }

    fn plain(&mut self, object: v8::Local<'s, v8::Object>) -> Shape<Keys<'s>> {
        // Objects with content that is not in their properties, whose prototype was changed.
        if object.is_map()
            || object.is_set()
            || object.is_promise()
            || object.is_native_error()
            || object.is_array()
            || object.is_date()
            || object.is_reg_exp()
            || object.is_array_buffer_view()
            || object.is_array_buffer()
            || object.is_shared_array_buffer()
            || object.is_weak_map()
            || object.is_weak_set()
            || object.is_weak_ref()
            || object.is_generator_object()
            || object.is_map_iterator()
            || object.is_set_iterator()
            || object.is_module_namespace_object()
            || object.is_arguments_object()
            || object.is_string_object()
            || object.is_number_object()
            || object.is_boolean_object()
            || object.is_big_int_object()
            || object.is_symbol_object()
        {
            return self.instance(object);
        }
        let keys = object.get_own_property_names(
            self.scope,
            v8::GetPropertyNamesArgs {
                mode: v8::KeyCollectionMode::OwnOnly,
                property_filter: v8::PropertyFilter::ALL_PROPERTIES,
                index_filter: v8::IndexFilter::IncludeIndices,
                // Texts for all indices of a large object would fill the heap before its size is
                // known. `key` makes them one by one.
                key_conversion: v8::KeyConversionMode::KeepNumbers,
            },
        );
        match keys {
            Some(keys) => Shape::Object {
                count: keys.length(),
                keys: Keys::List(keys),
            },
            None => refused("not readable"),
        }
    }

    /// An empty object, the `this` of whatever is read from an object. For a value that changes nothing, and V8's
    /// getter of `stack` finds none there and gives `undefined`, which is then looked at as any other.
    fn nobody(&mut self) -> v8::Local<'s, v8::Object> {
        let scope = &*self.scope;
        *self.nobody.get_or_insert_with(|| v8::Object::new(scope))
    }

    /// Whether V8's getter of `stack` finds one in `array`, so that it could be the getter of an element. V8 reads
    /// an element with the array as `this` and no other.
    fn has_stack(&mut self, array: v8::Local<'s, v8::Object>) -> bool {
        // Of its own, so that the many arrays of a message do not keep all of this on the program's account.
        v8::scope!(let scope, &mut *self.scope);
        let walking = scope.get_slot::<Walking>().expect("set with the isolate");
        let (error, stack) = walking.error.get_or_init(|| {
            let error = v8::Exception::error(scope, v8::String::empty(scope));
            let stack = v8::String::new(scope, "stack").expect("it is short");
            (
                v8::Global::new(scope, error.cast::<v8::Object>()),
                v8::Global::new(scope, stack),
            )
        });
        let error = v8::Local::new(scope, error);
        let stack = v8::Local::new(scope, stack);
        let found = error.get_with_receiver(scope, stack.into(), array);
        // Nothing: it threw, for it wanted to run code of the program that shows stacks.
        !found.is_some_and(|found| found.is_undefined())
    }

    /// Whether an element that was read may be no value of the array's own: a hole may read as something else than
    /// `undefined` because the program put an element on a prototype of arrays, or an array has a stack.
    fn must_ask_elements(&mut self) -> bool {
        let scope = &*self.scope;
        *self.ask_elements.get_or_insert_with(|| {
            let mut object: v8::Local<v8::Object> = v8::Array::new(scope, 0).into();
            // Arrays, objects, null. Anything longer is the program's work.
            for _ in 0..2 {
                let prototype = object.get_prototype(scope).map(|it| it.try_cast());
                let Some(Ok(prototype)) = prototype else {
                    return true;
                };
                object = prototype;
                if object.is_proxy() {
                    return true;
                }
                let keys = object.get_own_property_names(
                    scope,
                    v8::GetPropertyNamesArgs {
                        mode: v8::KeyCollectionMode::OwnOnly,
                        property_filter: v8::PropertyFilter::SKIP_SYMBOLS,
                        index_filter: v8::IndexFilter::IncludeIndices,
                        key_conversion: v8::KeyConversionMode::KeepNumbers,
                    },
                );
                // Keys that are numbers come first.
                match keys.and_then(|keys| keys.get_index(scope, 0)) {
                    Some(first) if !first.is_number() => {}
                    _ => return true,
                }
            }
            !object.get_prototype(scope).is_some_and(|it| it.is_null())
        })
    }

    /// Fails if `object` has no value of its own under `key`, a name or a number. V8 reads a hole
    /// and a setter without a getter as `undefined`.
    fn has_value(
        &mut self,
        object: v8::Local<'s, v8::Object>,
        key: impl for<'k> FnOnce(&v8::PinScope<'k, '_>) -> v8::Local<'k, v8::Value>,
    ) -> Result<(), Problem> {
        // Of its own, so that a long array does not keep all of this on the program's account.
        v8::scope!(let scope, &mut *self.scope);
        let key = key(scope);
        let found = key.to_string(scope).and_then(|key| {
            // An object V8 made just now, with properties of its own; nothing of the program's.
            let found = object.get_own_property_descriptor(scope, key.into())?;
            let Ok(found) = found.try_cast::<v8::Object>() else {
                return Some(Err(Problem::Hole));
            };
            let value = v8::String::new(scope, "value")?;
            match found.has_own_property(scope, value.into())? {
                true => Some(Ok(())),
                false => Some(Err(Problem::Accessor)),
            }
        });
        // Nothing found: V8 has no room, and the run is being stopped.
        found.unwrap_or(Err(Problem::Accessor))
    }

    /// Names the class without running code: V8 looks at data properties only.
    fn instance(&self, object: v8::Local<'s, v8::Object>) -> Shape<Keys<'s>> {
        if object.is_map() {
            return refused("a Map");
        }
        if object.is_set() {
            return refused("a Set");
        }
        if object.is_promise() {
            return refused("a Promise");
        }
        let name = object.get_constructor_name();
        let mut units = [0; LONGEST_NAME];
        let length = name.length().min(LONGEST_NAME);
        name.write_v2(self.scope, 0, &mut units[..length], v8::WriteFlags::empty());
        let name = String::from_utf16_lossy(&units[..length]);
        Shape::Refused(Problem::NotPlain(format!("an instance of {name}").into()))
    }

    /// The exception of a getter that was refused is of no use to anybody.
    fn read(
        &self,
        value: Option<v8::Local<'s, v8::Value>>,
    ) -> Result<v8::Local<'s, v8::Value>, Problem> {
        let walking = self.scope.get_slot::<Walking>();
        match value {
            Some(value) if !walking.is_some_and(|walking| walking.called.get()) => Ok(value),
            _ => Err(Problem::Accessor),
        }
    }
}

/// The names of an object.
pub(crate) enum Keys<'s> {
    List(v8::Local<'s, v8::Array>),
    Known(Rc<Names<'s>>),
}

fn refused<Keys>(what: &'static str) -> Shape<Keys> {
    Shape::Refused(Problem::NotPlain(what.into()))
}

impl<'s> Source for Values<'_, 's, '_> {
    type Value = v8::Local<'s, v8::Value>;
    type Keys = Keys<'s>;

    fn shape(&mut self, value: &Self::Value) -> Shape<Self::Keys> {
        let value = *value;
        if self.control.is_stopped() {
            // The outcome is known already, and a large value would keep it waiting.
            return refused("left behind");
        }
        if let Ok(text) = value.try_cast::<v8::String>() {
            // A part of a text beyond Latin-1 may be held as two bytes a character without need. The
            // size must not depend on that, so such a text is read up to the first that needs them.
            return Shape::String {
                units: text.length(),
                two_byte: !text.is_onebyte() && !text.contains_only_onebyte(),
            };
        }
        if let Ok(int) = value.try_cast::<v8::Int32>() {
            return Shape::Int(int.value());
        }
        if let Ok(number) = value.try_cast::<v8::Number>() {
            return Shape::Number(number.value());
        }
        if value.is_undefined() {
            return Shape::Undefined;
        }
        if value.is_null() {
            return Shape::Null;
        }
        if value.is_boolean() {
            return Shape::Bool(value.is_true());
        }
        if let Ok(int) = value.try_cast::<v8::BigInt>() {
            let words = int.word_count();
            return Shape::BigInt {
                negative: int.to_words_array(&mut []).0,
                words,
            };
        }
        if value.is_symbol() {
            return refused("a symbol");
        }
        self.object(value)
    }

    fn copy_bigint(&mut self, value: &Self::Value, into: &mut [u64]) {
        value.cast::<v8::BigInt>().to_words_array(into);
    }

    fn copy_string(&mut self, value: &Self::Value, into: &mut [u8]) {
        let text = value.cast::<v8::String>();
        let flags = v8::WriteFlags::empty();
        if into.len() == text.length() {
            return text.write_one_byte_v2(self.scope, 0, into, flags);
        }
        // SAFETY: any two bytes are a `u16`; the parts that are not aligned come apart.
        let (before, units, after) = unsafe { into.align_to_mut::<u16>() };
        if before.is_empty() && after.is_empty() {
            return text.write_v2(self.scope, 0, units, flags);
        }
        // The message itself begins at an odd address. No allocator does that.
        let mut units = vec![0; text.length()];
        text.write_v2(self.scope, 0, &mut units, flags);
        for (pair, unit) in into.as_chunks_mut::<2>().0.iter_mut().zip(units) {
            *pair = unit.to_ne_bytes();
        }
    }

    fn copy_bytes(&mut self, value: &Self::Value, into: &mut [u8]) {
        value.cast::<v8::Uint8Array>().copy_contents(into);
    }

    fn element(&mut self, array: &Self::Value, index: u32) -> Result<Self::Value, Problem> {
        let array = array.cast::<v8::Object>();
        let element = self.read(array.get_index(self.scope, index))?;
        if element.is_undefined() || self.must_ask_elements() {
            self.has_value(array, |scope| {
                v8::Integer::new_from_unsigned(scope, index).into()
            })?;
        }
        Ok(element)
    }

    fn known_key<'k>(&self, keys: &'k Self::Keys, index: u32) -> Option<(usize, &'k [u8])> {
        match keys {
            Keys::Known(names) => Some(names.written(index)),
            Keys::List(_) => None,
        }
    }

    fn known_property(
        &mut self,
        object: &Self::Value,
        keys: &Self::Keys,
        index: u32,
    ) -> Result<Self::Value, Problem> {
        let Keys::Known(names) = keys else {
            unreachable!("only known keys have known properties");
        };
        let object = object.cast::<v8::Object>();
        self.read(object.get(self.scope, names.key(index)))
    }

    fn key(&mut self, keys: &Self::Keys, index: u32) -> Self::Value {
        let Keys::List(keys) = keys else {
            unreachable!("nobody asks for a known key");
        };
        let key = keys
            .get_index(self.scope, index)
            .expect("an array V8 made has all its elements");
        if !key.is_number() {
            return key;
        }
        // Without room for the text the run is being stopped, and nobody reads the refusal.
        key.to_string(self.scope).map_or(key, Into::into)
    }

    fn property(
        &mut self,
        object: &Self::Value,
        key: &Self::Value,
    ) -> Result<Self::Value, Problem> {
        let object = object.cast::<v8::Object>();
        let attributes = object.get_property_attributes(self.scope, *key);
        if attributes.is_none_or(|attributes| attributes.is_dont_enum()) {
            // Not read. If it is a getter too, that is the better word for it.
            self.has_value(object, |scope| v8::Local::new(scope, *key))?;
            return Err(Problem::NotEnumerable);
        }
        let nobody = self.nobody();
        let value = self.read(object.get_with_receiver(self.scope, *key, nobody))?;
        if value.is_undefined() {
            self.has_value(object, |scope| v8::Local::new(scope, *key))?;
        }
        Ok(value)
    }

    /// Values have a limit of their own, up to 1 GiB, so a message does not count as what V8 holds
    /// for the program.
    fn make_room(&mut self, message: &mut Vec<u8>, bytes: usize) {
        malloc::uncounted(|| message.reserve_exact(bytes));
        file::get_in_large_pages(message.spare_capacity_mut());
    }
}

/// Why a value from the service was not made.
#[derive(Debug)]
pub(crate) enum NoRoom {
    /// The heap is full; the run is being stopped, or V8 cannot make anything that long.
    Heap,
    /// Its bytes do not fit into the limit for `ArrayBuffer`s.
    Buffers,
    /// The service named shared bytes it has not sent, or a place that is not in the file.
    UnknownBytes,
    /// The system does not map shared bytes.
    Unmappable(io::Error),
}

/// The list of its elements takes 256 MiB, which count for the run. So a run that is not over its mark
/// can be given it and is not lost for it: see `malloc.rs`. V8 could make an array four times as long,
/// and ends the process if asked for more.
const LONGEST_ARRAY: u32 = 32 * 1024 * 1024;

/// Makes the program's values from a message.
///
/// Each value has a handle, 8 bytes outside the heap that count for the program. So those inside an array
/// or an object end with it, and only that of the whole value stays.
///
/// **No code of the program may run in here.** With `in_place`, a `Uint8Array` may already lie in the message that we
/// still read, and a write to it would be undefined behaviour. So define properties on new objects, as `set` does, and
/// call no getter, setter or constructor that the program can replace.
pub(crate) struct Maker<'a, 's, 'i> {
    pub(crate) scope: &'a mut v8::PinScope<'s, 'i>,
    pub(crate) control: &'a Control,
    pub(crate) shared_bytes: &'a SharedBytesById,
    /// The message, if the program may have its bytes.
    pub(crate) in_place: Option<&'a Message>,
    /// Where long bytes lie that are not in the message.
    pub(crate) file: Option<&'a BytesFile>,
    /// For objects whose names came before, and the context to make them in.
    pub(crate) shapes: Option<(&'a Shapes, v8::Local<'a, v8::Context>)>,
    /// Inside a list of so many values that it pays to look for names that come again.
    pub(crate) in_long_list: bool,
}

impl<'s> Maker<'_, 's, '_> {
    /// V8 goes a little over its limit while it stops, and must not be asked for more then. Before the
    /// program starts nobody stops it for what it holds outside the heap, so we look ourselves.
    fn go_on(&self) -> Result<(), NoRoom> {
        if self.control.is_stopped() || self.control.memory.is_over() {
            Err(NoRoom::Heap)
        } else {
            Ok(())
        }
    }

    /// Makes all values, and then the object: in one call if its names came before.
    fn object_at_once(
        &mut self,
        members: &mut Members<'_, '_>,
        (shapes, context): (&Shapes, v8::Local<'_, v8::Context>),
    ) -> Result<v8::Local<'s, v8::Value>, DecodeError<NoRoom>> {
        // On the stack for most objects. The message can have 100 of them one inside the other.
        const FEW: usize = 8;
        let count = members.left() as usize;
        v8::escapable_handle_scope!(let scope, self.scope);
        let object = {
            let (mut few_names, mut many_names) = ([Str::OneByte(&[]); FEW], Vec::new());
            let (mut few_values, mut many_values) = ([None; FEW], Vec::new());
            let (names, values) = if count <= FEW {
                (&mut few_names[..count], &mut few_values[..count])
            } else {
                many_names.resize(count, Str::OneByte(&[]));
                many_values.resize(count, None);
                (&mut many_names[..], &mut many_values[..])
            };
            let mut inner = Maker {
                scope,
                control: self.control,
                shared_bytes: self.shared_bytes,
                in_place: self.in_place,
                file: self.file,
                shapes: self.shapes,
                in_long_list: self.in_long_list,
            };
            for (name, value) in names.iter_mut().zip(values.iter_mut()) {
                let (its_name, its_value) = members.next(&mut inner)?.expect("we counted them");
                (*name, *value) = (its_name, Some(its_value));
                inner.go_on().map_err(DecodeError::Sink)?;
            }
            match shapes.object(inner.scope, context, names, values) {
                Some(object) => object,
                None => {
                    let object = v8::Object::new(inner.scope);
                    for (&name, value) in names.iter().zip(values.iter().flatten()) {
                        inner.set(object, name, *value).map_err(DecodeError::Sink)?;
                    }
                    object
                }
            }
        };
        Ok(scope.escape(object).into())
    }

    /// Defines a property, whatever setters there are, and whatever its name is.
    fn set(
        &self,
        object: v8::Local<v8::Object>,
        key: Str<'_>,
        value: v8::Local<v8::Value>,
    ) -> Result<(), NoRoom> {
        self.go_on()?;
        let key = string(self.scope, key, v8::NewStringType::Internalized).ok_or(NoRoom::Heap)?;
        match object.create_data_property(self.scope, key.into(), value) {
            Some(true) => Ok(()),
            _ => Err(NoRoom::Heap),
        }
    }
}

/// `None` if it is longer than V8 can make.
pub(crate) fn string<'s>(
    scope: &v8::PinScope<'s, '_>,
    text: Str<'_>,
    kind: v8::NewStringType,
) -> Option<v8::Local<'s, v8::String>> {
    let bytes = match text {
        Str::OneByte(bytes) => return v8::String::new_from_one_byte(scope, bytes, kind),
        Str::TwoByte(bytes) => bytes,
    };
    // SAFETY: any two bytes are a `u16`; the parts that are not aligned come apart.
    let (before, units, after) = unsafe { bytes.align_to::<u16>() };
    if before.is_empty() && after.is_empty() {
        return v8::String::new_from_two_byte(scope, units, kind);
    }
    let units: Vec<u16> = bytes
        .as_chunks()
        .0
        .iter()
        .map(|&pair| u16::from_ne_bytes(pair))
        .collect();
    v8::String::new_from_two_byte(scope, &units, kind)
}

#[cfg(target_endian = "big")]
compile_error!("messages hold UTF-16 in little-endian order, and it goes to V8 as it is");

impl<'s> Sink for Maker<'_, 's, '_> {
    type Value = v8::Local<'s, v8::Value>;
    type Error = NoRoom;

    fn undefined(&mut self) -> Self::Value {
        v8::undefined(self.scope).into()
    }

    fn null(&mut self) -> Self::Value {
        v8::null(self.scope).into()
    }

    fn bool(&mut self, value: bool) -> Self::Value {
        v8::Boolean::new(self.scope, value).into()
    }

    fn int(&mut self, value: i32) -> Self::Value {
        v8::Integer::new(self.scope, value).into()
    }

    fn number(&mut self, value: f64) -> Self::Value {
        v8::Number::new(self.scope, value).into()
    }

    fn bigint(&mut self, negative: bool, words: &[u64]) -> Result<Self::Value, NoRoom> {
        self.go_on()?;
        let value = v8::BigInt::new_from_words(self.scope, negative, words);
        Ok(value.ok_or(NoRoom::Heap)?.into())
    }

    fn string(&mut self, value: Str<'_>) -> Result<Self::Value, NoRoom> {
        self.go_on()?;
        let fits = match value {
            Str::OneByte(bytes) => heap::fits(bytes.len()),
            // V8 keeps one byte for each unit if that is enough for all of them.
            Str::TwoByte(bytes) => {
                heap::fits(bytes.len())
                    || heap::fits(bytes.len() / 2)
                        && bytes.as_chunks::<2>().0.iter().all(|unit| unit[1] == 0)
            }
        };
        if !fits {
            return Err(NoRoom::Heap);
        }
        let value = string(self.scope, value, v8::NewStringType::Normal);
        Ok(value.ok_or(NoRoom::Heap)?.into())
    }

    fn date(&mut self, time: f64) -> Result<Self::Value, NoRoom> {
        self.go_on()?;
        Ok(v8::Date::new(self.scope, time).ok_or(NoRoom::Heap)?.into())
    }

    fn bytes(&mut self, value: &[u8]) -> Result<Self::Value, NoRoom> {
        self.go_on()?;
        if let Some(place) = self.in_place.and_then(|message| message.place(value)) {
            return Ok(place.array(self.scope)?.into());
        }
        if value.len() >= ALIGNED_FROM {
            counts::long_copy();
        }
        let buffer = v8::ArrayBuffer::maybe_new(self.scope, value.len()).ok_or(NoRoom::Buffers)?;
        if let Some(data) = buffer.data() {
            // SAFETY: the new buffer has `value.len()` bytes there, and nobody else knows it yet.
            unsafe {
                std::ptr::copy_nonoverlapping(value.as_ptr(), data.as_ptr().cast(), value.len());
            }
        }
        let array = v8::Uint8Array::new(self.scope, buffer, 0, value.len());
        Ok(array.ok_or(NoRoom::Buffers)?.into())
    }

    fn bytes_in_file(&mut self, at: u32, len: u32) -> Result<Self::Value, NoRoom> {
        self.go_on()?;
        let file = self.file.ok_or(NoRoom::UnknownBytes)?;
        let len = len as usize;
        // V8 asks our allocator, which counts them, and collects garbage if there is no room, as for any array of the
        // program. Only the zeros are left out.
        // SAFETY: nobody reads the memory before `copy` has written all of it. If that refuses, it goes back unread.
        let store = unsafe {
            v8::ArrayBuffer::new_backing_store_uninitialized(
                self.scope,
                len,
                v8::BackingStoreOnFailureMode::ReturnNull,
            )
        };
        let store = store.ok_or(NoRoom::Buffers)?;
        let data = store.data().ok_or(NoRoom::Buffers)?.cast();
        // SAFETY: `store` has `len` bytes there, and nobody else knows them. Any byte is a `MaybeUninit`.
        let room = unsafe { std::slice::from_raw_parts_mut(data.as_ptr(), len) };
        counts::long_copy();
        // SAFETY: the caller of `Input::file` has promised both for each place in the value, until this thread is done.
        unsafe { file.copy(at as usize, room)? };
        let buffer = v8::ArrayBuffer::with_backing_store(self.scope, &store.make_shared());
        let array = v8::Uint8Array::new(self.scope, buffer, 0, len);
        Ok(array.ok_or(NoRoom::Buffers)?.into())
    }

    fn shared_bytes(&mut self, id: u32) -> Result<Self::Value, NoRoom> {
        self.go_on()?;
        let bytes = self.shared_bytes.get(id).ok_or(NoRoom::UnknownBytes)?;
        let view = shared_bytes::view(self.scope, bytes).map_err(NoRoom::Unmappable)?;
        Ok(view.ok_or(NoRoom::Heap)?.into())
    }

    fn array(
        &mut self,
        elements: &mut Elements<'_, '_>,
    ) -> Result<Self::Value, DecodeError<NoRoom>> {
        self.go_on().map_err(DecodeError::Sink)?;
        if elements.left() > LONGEST_ARRAY {
            return Err(DecodeError::Sink(NoRoom::Heap));
        }
        v8::escapable_handle_scope!(let scope, self.scope);
        let array = {
            let mut inner = Maker {
                scope,
                control: self.control,
                shared_bytes: self.shared_bytes,
                in_place: self.in_place,
                file: self.file,
                shapes: self.shapes,
                in_long_list: self.in_long_list || elements.left() >= shapes::LONG_LIST,
            };
            let mut array = Vec::with_capacity(elements.left() as usize);
            while let Some(value) = elements.next(&mut inner)? {
                array.push(value);
                // A number has a handle too.
                inner.go_on().map_err(DecodeError::Sink)?;
            }
            v8::Array::new_with_elements(inner.scope, &array)
        };
        Ok(scope.escape(array).into())
    }

    fn object(
        &mut self,
        members: &mut Members<'_, '_>,
    ) -> Result<Self::Value, DecodeError<NoRoom>> {
        self.go_on().map_err(DecodeError::Sink)?;
        if self.in_long_list
            && let Some(shapes) = self.shapes
            && shapes.0.may_have(members.left() as usize)
        {
            return self.object_at_once(members, shapes);
        }
        let object = v8::Object::new(self.scope);
        v8::scope!(let scope, self.scope);
        let mut inner = Maker {
            scope,
            control: self.control,
            shared_bytes: self.shared_bytes,
            in_place: self.in_place,
            file: self.file,
            shapes: self.shapes,
            in_long_list: self.in_long_list,
        };
        while let Some((key, value)) = members.next(&mut inner)? {
            inner.set(object, key, value).map_err(DecodeError::Sink)?;
        }
        Ok(object.into())
    }
}
