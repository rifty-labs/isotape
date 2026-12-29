//! Values as text for people, for `console`. Runs no code of the program: getters are named and not
//! called, a Proxy is not asked, and names of classes are V8's own knowledge.
//!
//! Not everything is shown. What is left out says so in the text, so that a large object makes a
//! readable line, and the text is bounded by the room for output. The work is not: V8 has no way to list
//! only the first names or entries of an object. It lists all of them first, on the heap of the program,
//! as `Object.keys` does.

use crate::control::Control;
use crate::guest_error;
use crate::malloc;

type Scope<'s, 'i, 'a> = &'a mut v8::PinScope<'s, 'i>;

/// Objects deeper than this are only named.
const DEEPEST: usize = 4;
/// Elements, entries or properties of one object.
const MOST: u32 = 100;
/// UTF-16 units of a string inside an object. A string that is an argument itself is not cut.
const LONGEST_STRING: usize = 10_000;
const LONGEST_NAME: usize = 100;

/// The text so far, never longer than there is room for.
pub(crate) struct Line {
    bytes: Vec<u8>,
    room: usize,
    cut: bool,
}

/// Makes room for `more` bytes of output. It doubles, but never takes more than the `left` bytes that may still come. Most
/// lines are short, and get their room at once.
pub(crate) fn reserve(bytes: &mut Vec<u8>, more: usize, left: usize) {
    if bytes.capacity() - bytes.len() < more {
        bytes.reserve_exact(more.max(bytes.capacity().max(64).min(left)));
    }
}

/// The objects around the one that is shown.
struct Around<'a> {
    object: v8::Local<'a, v8::Object>,
    next: Option<&'a Around<'a>>,
    depth: usize,
}

impl Around<'_> {
    fn has(&self, object: v8::Local<v8::Object>) -> bool {
        let same = self.object.strict_equals(object.into());
        same || self.next.is_some_and(|next| next.has(object))
    }
}

/// Writes what is between the parts of a list.
struct List {
    open: &'static str,
    close: &'static str,
    any: bool,
}

impl List {
    const OBJECT: Self = Self::new("{", "}");
    const ARRAY: Self = Self::new("[", "]");

    const fn new(open: &'static str, close: &'static str) -> Self {
        Self {
            open,
            close,
            any: false,
        }
    }

    fn next(&mut self, line: &mut Line) {
        if !self.any {
            line.push(self.open);
        }
        line.push(if self.any { ", " } else { " " });
        self.any = true;
    }

    fn end(self, line: &mut Line) {
        if self.any {
            line.push(" ");
        } else {
            line.push(self.open);
        }
        line.push(self.close);
    }
}

impl Line {
    pub(crate) fn new(room: usize) -> Self {
        Self {
            bytes: Vec::new(),
            room,
            cut: false,
        }
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    #[cfg(test)]
    pub(crate) fn room_taken(&self) -> usize {
        self.bytes.capacity()
    }

    /// Whether something did not fit.
    pub(crate) fn is_cut(&self) -> bool {
        self.cut
    }

    pub(crate) fn is_full(&self) -> bool {
        self.bytes.len() == self.room
    }

    /// Whether nothing more of a value can be shown. To be asked before V8 is asked for anything large. If
    /// the last word just fitted, the end of the line does not, and says that the line was cut.
    fn is_over(&self, control: &Control) -> bool {
        self.cut || self.is_full() || control.is_stopped()
    }

    /// Once something was cut, nothing more is added: what is kept is a beginning.
    pub(crate) fn push(&mut self, text: &str) {
        if self.cut {
            return;
        }
        let left = self.room - self.bytes.len();
        if text.len() <= left {
            self.reserve(text.len());
            return self.bytes.extend_from_slice(text.as_bytes());
        }
        self.reserve(left);
        let end = (0..=left).rev().find(|&at| text.is_char_boundary(at));
        self.bytes
            .extend_from_slice(&text.as_bytes()[..end.unwrap_or(0)]);
        self.cut = true;
    }

    /// Output has a limit of its own, which bounds this too.
    fn reserve(&mut self, more: usize) {
        if self.bytes.capacity() - self.bytes.len() < more {
            let left = self.room - self.bytes.len();
            malloc::uncounted(|| reserve(&mut self.bytes, more, left));
        }
    }

    /// The whole string as UTF-8, straight from V8.
    pub(crate) fn text(&mut self, scope: &v8::PinScope<'_, '_>, text: v8::Local<v8::String>) {
        let length = text.length();
        if self.cut || length == 0 {
            return;
        }
        let start = self.bytes.len();
        // A UTF-16 unit is at most 3 bytes of UTF-8.
        let most = length.saturating_mul(3).min(self.room - start);
        if most == 0 {
            // V8 would copy a string put together from parts just to write nothing.
            self.cut = true;
            return;
        }
        self.reserve(most);
        self.bytes.resize(start + most, 0);
        let mut taken = 0;
        let flags = v8::WriteFlags::kReplaceInvalidUtf8;
        let into = &mut self.bytes[start..];
        let written = text.write_utf8_v2(scope, into, flags, Some(&mut taken));
        self.bytes.truncate(start + written);
        self.cut = taken < length;
    }

    /// An argument of `console.log`. Call it in [`codec::without_code`](crate::codec::without_code).
    pub(crate) fn argument(
        &mut self,
        scope: Scope<'_, '_, '_>,
        control: &Control,
        value: v8::Local<v8::Value>,
    ) {
        v8::scope!(let scope, scope);
        if let Ok(text) = value.try_cast::<v8::String>() {
            return self.text(scope, text);
        }
        self.value(scope, control, value, None);
    }

    fn value(
        &mut self,
        scope: Scope<'_, '_, '_>,
        control: &Control,
        value: v8::Local<v8::Value>,
        around: Option<&Around<'_>>,
    ) {
        if self.is_over(control) {
            return;
        }
        if let Ok(object) = value.try_cast::<v8::Object>() {
            return self.object(scope, control, object, around);
        }
        if let Ok(text) = value.try_cast::<v8::String>() {
            return self.quoted(scope, text);
        }
        if let Ok(symbol) = value.try_cast::<v8::Symbol>() {
            return self.symbol(scope, symbol);
        }
        if let Ok(number) = value.try_cast::<v8::Number>()
            && number.value() == 0.0
            && number.value().is_sign_negative()
        {
            return self.push("-0");
        }
        // The rest has a text of its own, and asking for it runs no code. A large bigint has none if the
        // program is stopped on the way.
        if let Some(text) = value.to_string(scope) {
            self.text(scope, text);
            if value.is_big_int() {
                self.push("n");
            }
        }
    }

    fn quoted(&mut self, scope: &v8::PinScope<'_, '_>, text: v8::Local<v8::String>) {
        self.push("'");
        if self.cut || self.is_full() {
            // Even the closing quote won't fit. Don't ask V8 for the string.
            self.cut = true;
            return;
        }
        let value = guest_error::cut(scope, text, LONGEST_STRING);
        // Copy plain text in runs. Once the pending run fills the line, push clips the rest.
        let mut start = 0;
        for (at, char) in value.char_indices() {
            if at - start >= self.room - self.bytes.len() {
                break;
            }
            if char != '\'' && char != '\\' && !char.is_control() {
                continue;
            }
            if start < at {
                self.push(&value[start..at]);
            }
            match char {
                '\'' => self.push("\\'"),
                '\\' => self.push("\\\\"),
                '\t' => self.push("\\t"),
                '\n' => self.push("\\n"),
                '\r' => self.push("\\r"),
                _ => {
                    for part in char.escape_default() {
                        self.push(part.encode_utf8(&mut [0; 4]));
                    }
                }
            }
            if self.cut {
                return;
            }
            start = at + char.len_utf8();
        }
        self.push(&value[start..]);
        if self.cut {
            return;
        }
        self.push("'");
        if text.length() > LONGEST_STRING {
            let more = text.length() - LONGEST_STRING;
            self.push(&format!("... {more} more characters"));
        }
    }

    fn symbol(&mut self, scope: &v8::PinScope<'_, '_>, symbol: v8::Local<v8::Symbol>) {
        self.push("Symbol(");
        if let Ok(text) = symbol.description(scope).try_cast::<v8::String>() {
            self.push(&guest_error::cut(scope, text, LONGEST_NAME));
        }
        self.push(")");
    }

    fn object(
        &mut self,
        scope: Scope<'_, '_, '_>,
        control: &Control,
        object: v8::Local<v8::Object>,
        around: Option<&Around<'_>>,
    ) {
        if object.is_proxy() {
            return self.push("[Proxy]");
        }
        if around.is_some_and(|around| around.has(object)) {
            return self.push("[Circular]");
        }
        v8::scope!(let scope, scope);
        let class = guest_error::cut(scope, object.get_constructor_name(), LONGEST_NAME);
        if object.is_native_error() {
            return self.error(scope, control, object, around);
        }
        if let Ok(date) = object.try_cast::<v8::Date>() {
            let time = date.value_of();
            return if time.is_nan() {
                self.push("Invalid Date")
            } else {
                self.text(scope, date.to_iso_string(scope))
            };
        }
        if let Ok(expression) = object.try_cast::<v8::RegExp>() {
            // V8 has no way to ask for the flags without running code.
            self.push("RegExp /");
            self.text(scope, expression.get_source(scope));
            return self.push("/");
        }
        let depth = around.map_or(1, |around| around.depth + 1);
        if depth > DEEPEST {
            return self.push(&format!("[{class}]"));
        }
        let object = v8::Local::new(scope, object);
        let around = Around {
            object,
            next: around,
            depth,
        };
        if object.is_function() {
            self.push("[Function");
            let name = guest_error::data(scope, object, "name")
                .and_then(|name| name.try_cast::<v8::String>().ok())
                .filter(|name| name.length() > 0);
            match name {
                Some(name) => {
                    self.push(": ");
                    self.push(&guest_error::cut(scope, name, LONGEST_NAME));
                }
                None => self.push(" (anonymous)"),
            }
            self.push("]");
            return self.more(scope, control, &around);
        }
        if let Ok(array) = object.try_cast::<v8::Array>() {
            let length = array.length();
            if class != "Array" {
                self.push(&format!("{class}({length}) "));
            }
            return self.elements(scope, control, &around, length as usize);
        }
        if let Ok(array) = object.try_cast::<v8::TypedArray>() {
            self.push(&format!("{class}({}) ", array.length()));
            return self.elements(scope, control, &around, array.length());
        }
        if object.is_number_object()
            || object.is_boolean_object()
            || object.is_string_object()
            || object.is_big_int_object()
            || object.is_symbol_object()
        {
            self.push(&format!("[{class}: "));
            self.primitive(scope, control, object);
            self.push("]");
            return self.more(scope, control, &around);
        }
        self.content(scope, control, &around, &class);
    }

    /// What an object such as `new Number(5)` stands for.
    fn primitive(
        &mut self,
        scope: Scope<'_, '_, '_>,
        control: &Control,
        object: v8::Local<v8::Object>,
    ) {
        if object.is_string_object() {
            let length = characters(scope, object);
            if length as usize > LONGEST_STRING {
                // V8 would copy a string put together from parts to give us the first character.
                return self.push(&format!("<{length} characters>"));
            }
            let mut units = vec![0; length as usize];
            for (index, unit) in (0..length).zip(&mut units) {
                v8::scope!(let scope, scope);
                // The characters are properties of the object that a program cannot change.
                let char = object.get_index(scope, index);
                if let Some(char) = char.and_then(|char| char.try_cast::<v8::String>().ok()) {
                    char.write_v2(
                        scope,
                        0,
                        std::slice::from_mut(unit),
                        v8::WriteFlags::empty(),
                    );
                }
            }
            if let Some(text) =
                v8::String::new_from_two_byte(scope, &units, v8::NewStringType::Normal)
            {
                self.quoted(scope, text);
            }
            return;
        }
        // The only thing that reads the value of the others without running code. Not for a bigint: it
        // would copy all of it, up to 128 MiB, outside the heap.
        if object.is_number_object() || object.is_boolean_object() {
            let serializer = v8::ValueSerializer::new(scope, Box::new(NoObjects));
            let context = scope.get_current_context();
            if serializer.write_value(context, object.into()) == Some(true) {
                match serializer.release()[..] {
                    [b'y'] => return self.push("true"),
                    [b'x'] => return self.push("false"),
                    [b'n', ref number @ ..] if let Ok(number) = number.try_into() => {
                        let number = v8::Number::new(scope, f64::from_ne_bytes(number));
                        return self.value(scope, control, number.into(), None);
                    }
                    _ => {}
                }
            }
        }
        self.push("<not readable>");
    }

    /// With the stack if the error is an argument itself, else in one line.
    fn error(
        &mut self,
        scope: Scope<'_, '_, '_>,
        control: &Control,
        object: v8::Local<v8::Object>,
        around: Option<&Around<'_>>,
    ) {
        let error = guest_error::read(scope, object.into(), None);
        let nested = around.is_some();
        if nested {
            self.push("[");
        }
        self.push(&error.name);
        if !error.name.is_empty() && !error.message.is_empty() {
            self.push(": ");
        }
        self.push(&error.message);
        if nested {
            self.push("]");
        } else {
            for place in error.stack.lines() {
                self.push("\n    ");
                self.push(place);
            }
        }
        let depth = around.map_or(1, |around| around.depth + 1);
        if depth > DEEPEST {
            return;
        }
        let around = Around {
            object,
            next: around,
            depth,
        };
        let mut list = List::new(" {", "}");
        self.properties(scope, control, &around, &mut list);
        if !nested && list.any {
            list.end(self);
            list = List::new("", "");
        }
        for name in ["cause", "errors"] {
            if self.is_over(control) {
                return;
            }
            v8::scope!(let scope, scope);
            let Some(found) = hidden(scope, object, name) else {
                continue;
            };
            if nested {
                list.next(self);
            } else {
                self.push("\n    ");
            }
            self.push(name);
            self.push(": ");
            self.found(scope, control, &around, found);
        }
        if list.any {
            list.end(self);
        }
    }

    /// Everything that is not a list of elements.
    fn content(
        &mut self,
        scope: Scope<'_, '_, '_>,
        control: &Control,
        around: &Around<'_>,
        class: &str,
    ) {
        let object = around.object;
        let mut list = List::OBJECT;
        if object.is_map() || object.is_set() {
            let size = match (object.try_cast::<v8::Map>(), object.try_cast::<v8::Set>()) {
                (Ok(map), _) => map.size(),
                (_, Ok(set)) => set.size(),
                _ => 0,
            };
            self.push(&format!("{class}({size}) "));
            self.entries(scope, control, around, &mut list);
        } else if let Ok(promise) = object.try_cast::<v8::Promise>() {
            self.push(&format!("{class} "));
            list.next(self);
            match promise.state() {
                v8::PromiseState::Pending => self.push("<pending>"),
                state => {
                    if state == v8::PromiseState::Rejected {
                        self.push("<rejected> ");
                    }
                    let result = promise.result(scope);
                    self.value(scope, control, result, Some(around));
                }
            }
        } else if let Some(length) = bytes_of(object) {
            self.push(&format!("{class} "));
            list.next(self);
            self.push(&format!("byteLength: {length}"));
        } else if object.is_weak_map() || object.is_weak_set() || object.is_weak_ref() {
            self.push(&format!("{class} "));
            list.next(self);
            self.push("<items unknown>");
        } else if object
            .get_prototype(scope)
            .is_some_and(|prototype| prototype.is_null())
        {
            self.push(&format!("[{class}: null prototype] "));
        } else if class != "Object" {
            self.push(&format!("{class} "));
        }
        self.properties(scope, control, around, &mut list);
        list.end(self);
    }

    /// The properties of something that is shown already, if it has any.
    fn more(&mut self, scope: Scope<'_, '_, '_>, control: &Control, around: &Around<'_>) {
        let mut list = List::new(" {", "}");
        self.properties(scope, control, around, &mut list);
        if list.any {
            list.end(self);
        }
    }

    fn elements(
        &mut self,
        scope: Scope<'_, '_, '_>,
        control: &Control,
        around: &Around<'_>,
        length: usize,
    ) {
        let mut list = List::ARRAY;
        let shown = length.min(MOST as usize) as u32;
        let mut holes = 0;
        for index in 0..=shown {
            if self.is_over(control) {
                return;
            }
            v8::scope!(let scope, scope);
            let found = if index < shown {
                let key = v8::Integer::new_from_unsigned(scope, index);
                match key.to_string(scope) {
                    Some(key) => property(scope, around.object, key.into()),
                    None => return,
                }
            } else {
                Property::Unreadable
            };
            if let Property::Missing = found {
                holes += 1;
                continue;
            }
            if holes > 0 {
                list.next(self);
                self.push(&format!("<{holes} empty>"));
                holes = 0;
            }
            if index < shown {
                list.next(self);
                self.found(scope, control, around, found);
            }
        }
        if length > shown as usize {
            list.next(self);
            self.push(&format!("... {} more", length - shown as usize));
        }
        self.properties(scope, control, around, &mut list);
        list.end(self);
    }

    fn entries(
        &mut self,
        scope: Scope<'_, '_, '_>,
        control: &Control,
        around: &Around<'_>,
        list: &mut List,
    ) {
        if self.is_over(control) {
            return;
        }
        let (Some(entries), pairs) = around.object.preview_entries(scope) else {
            return;
        };
        let step = if pairs { 2 } else { 1 };
        let count = entries.length() / step;
        for index in 0..count.min(MOST) {
            if self.is_over(control) {
                return;
            }
            v8::scope!(let scope, scope);
            list.next(self);
            for part in 0..step {
                if part == 1 {
                    self.push(" => ");
                }
                // An array V8 made just now, with all its elements.
                if let Some(value) = entries.get_index(scope, index * step + part) {
                    self.value(scope, control, value, Some(around));
                }
            }
        }
        if count > MOST {
            list.next(self);
            self.push(&format!("... {} more", count - MOST));
        }
    }

    /// Without the elements of an array and the characters of a string. Of a string too long to be shown,
    /// also without any other index: V8 would list them after a name for each character.
    fn properties(
        &mut self,
        scope: Scope<'_, '_, '_>,
        control: &Control,
        around: &Around<'_>,
        list: &mut List,
    ) {
        if self.is_over(control) {
            return;
        }
        let object = around.object;
        let characters = if object.is_string_object() {
            characters(scope, object)
        } else {
            0
        };
        let has_elements =
            object.is_array() || object.is_typed_array() || characters as usize > LONGEST_STRING;
        let names = v8::GetPropertyNamesArgs {
            mode: v8::KeyCollectionMode::OwnOnly,
            property_filter: v8::PropertyFilter::ONLY_ENUMERABLE,
            index_filter: if has_elements {
                v8::IndexFilter::SkipIndices
            } else {
                v8::IndexFilter::IncludeIndices
            },
            key_conversion: v8::KeyConversionMode::ConvertToString,
        };
        let Some(names) = object.get_property_names(scope, names) else {
            // Such as more names than fit into an array.
            list.next(self);
            return self.push("<not readable>");
        };
        // The characters come first.
        let first = if has_elements { 0 } else { characters };
        let count = names.length().saturating_sub(first);
        for index in 0..count.min(MOST) {
            if self.is_over(control) {
                return;
            }
            v8::scope!(let scope, scope);
            let name = names.get_index(scope, first + index);
            let Some(name) = name.and_then(|name| name.try_cast::<v8::Name>().ok()) else {
                continue;
            };
            list.next(self);
            self.key(scope, name);
            self.push(": ");
            let found = property(scope, object, name);
            self.found(scope, control, around, found);
        }
        if count > MOST {
            list.next(self);
            self.push(&format!("... {} more", count - MOST));
        }
    }

    fn key(&mut self, scope: &v8::PinScope<'_, '_>, name: v8::Local<v8::Name>) {
        if let Ok(symbol) = name.try_cast::<v8::Symbol>() {
            self.push("[");
            self.symbol(scope, symbol);
            return self.push("]");
        }
        let text = name.cast::<v8::String>();
        let start = guest_error::cut(scope, text, LONGEST_NAME + 1);
        let plain = |char: char| char == '_' || char == '$' || char.is_alphanumeric();
        if text.length() <= LONGEST_NAME && !start.is_empty() && start.chars().all(plain) {
            self.push(&start);
        } else {
            self.quoted(scope, text);
        }
    }

    fn found(
        &mut self,
        scope: Scope<'_, '_, '_>,
        control: &Control,
        around: &Around<'_>,
        found: Property<'_>,
    ) {
        match found {
            Property::Value(value) => self.value(scope, control, value, Some(around)),
            Property::Accessor => self.push("[Getter/Setter]"),
            Property::Missing | Property::Unreadable => self.push("<not readable>"),
        }
    }
}

/// How many a string object such as `new String('ab')` has. A program cannot change its `length`.
fn characters(scope: &v8::PinScope<'_, '_>, object: v8::Local<v8::Object>) -> u32 {
    v8::String::new(scope, "length")
        .and_then(|name| object.get(scope, name.into()))
        .and_then(|length| length.uint32_value(scope))
        .unwrap_or(0)
}

enum Property<'s> {
    Value(v8::Local<'s, v8::Value>),
    /// Its value is known only to code of the program.
    Accessor,
    Missing,
    /// Such as an export of a module that has not run yet.
    Unreadable,
}

fn property<'s>(
    scope: &v8::PinScope<'s, '_>,
    object: v8::Local<v8::Object>,
    name: v8::Local<v8::Name>,
) -> Property<'s> {
    // An object V8 made just now, with properties of its own; nothing of the program's.
    let Some(found) = object.get_own_property_descriptor(scope, name) else {
        return Property::Unreadable;
    };
    let Ok(found) = found.try_cast::<v8::Object>() else {
        return Property::Missing;
    };
    let Some(value) = v8::String::new(scope, "value") else {
        return Property::Unreadable;
    };
    // An accessor has no `value`, and `get` would go on to `Object.prototype`.
    match found.has_own_property(scope, value.into()) {
        Some(true) => found
            .get(scope, value.into())
            .map_or(Property::Unreadable, Property::Value),
        Some(false) => Property::Accessor,
        None => Property::Unreadable,
    }
}

/// A property that a list of properties leaves out: it is not enumerable, or inherited.
fn hidden<'s>(
    scope: &v8::PinScope<'s, '_>,
    object: v8::Local<'s, v8::Object>,
    key: &str,
) -> Option<Property<'s>> {
    let name = v8::String::new(scope, key)?;
    let found = property(scope, object, name.into());
    if let Property::Missing = found {
        return guest_error::data(scope, object, key).map(Property::Value);
    }
    let attributes = object.get_property_attributes(scope, name.into())?;
    attributes.is_dont_enum().then_some(found)
}

/// For a value that has no objects in it.
struct NoObjects;

impl v8::ValueSerializerImpl for NoObjects {
    fn throw_data_clone_error<'s>(
        &self,
        scope: &mut v8::PinScope<'s, '_>,
        message: v8::Local<'s, v8::String>,
    ) {
        let error = v8::Exception::error(scope, message);
        scope.throw_exception(error);
    }
}

fn bytes_of(object: v8::Local<v8::Object>) -> Option<usize> {
    if let Ok(buffer) = object.try_cast::<v8::ArrayBuffer>() {
        return Some(buffer.byte_length());
    }
    if let Ok(buffer) = object.try_cast::<v8::SharedArrayBuffer>() {
        return Some(buffer.byte_length());
    }
    let view = object.try_cast::<v8::DataView>().ok()?;
    Some(view.byte_length())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::malloc::Account;

    #[test]
    fn quoted_strings_keep_the_utf8_prefix_that_fits_even_inside_an_escape() {
        crate::engine::start(crate::engine::abort);
        let isolate = &mut crate::counts::isolate(Default::default());
        v8::scope!(let scope, isolate);
        let context = crate::counts::context(scope);
        let scope = &mut v8::ContextScope::new(scope, context);
        let controls: String = ('\0'..='\u{9f}').filter(|c| c.is_control()).collect();
        let escaped: String = controls.chars().flat_map(char::escape_default).collect();
        let text = v8::String::new(scope, &format!("é'abc\\\"{controls}😀tail\t")).unwrap();
        let expected = format!("'é\\'abc\\\\\"{escaped}😀tail\\t'");
        for room in 0..=expected.len() + 1 {
            let mut line = Line::new(room);
            line.quoted(scope, text);
            let end = expected.floor_char_boundary(room);
            assert_eq!(line.bytes(), &expected.as_bytes()[..end], "room {room}");
            assert_eq!(line.is_cut(), room < expected.len(), "room {room}");
            assert!(line.room_taken() <= room);
        }
    }

    /// Such a list is as large as the object, however little room there is.
    #[test]
    fn v8_lists_nothing_for_a_line_that_is_full() {
        /// V8 counts whole pieces of its heap. Each list here takes more.
        const LITTLE: u64 = 1 << 20;
        crate::engine::start(crate::engine::abort);
        let isolate = &mut crate::counts::isolate(Default::default());
        v8::scope!(let scope, isolate);
        let context = crate::counts::context(scope);
        let scope = &mut v8::ContextScope::new(scope, context);
        let control = Control::new(Duration::MAX, Duration::MAX, Account::default());
        for (source, begin) in [
            ("[map]", "[ Map(400000) "),
            ("[new Set(map)]", "[ Set(400000) "),
            (
                "[new Error('a', { cause: map })]",
                "[ [Error: a] { cause: Map(400000) ",
            ),
            ("[many]", "[ "),
            ("[Object.assign(new Error('a'), many)]", "[ [Error: a]"),
            ("[Object.assign(() => 1, many)]", "[ [Function (anonymous)]"),
            ("[Object.assign(new Number(5), many)]", "[ [Number: 5]"),
        ] {
            let source = format!(
                "{{ const list = Array.from({{ length: 400000 }}, (_, i) => i);
                   const map = new Map(list.entries()), many = Object.assign({{}}, list); {source} }}"
            );
            let source = v8::String::new(scope, &source).unwrap();
            let name = v8::String::empty(scope).into();
            let origin =
                v8::ScriptOrigin::new(scope, name, 0, 0, false, 0, None, false, false, false, None);
            let value = crate::counts::script(scope, source, &origin)
                .and_then(|script| script.run(scope))
                .unwrap();
            let mut allocated = |room| {
                let before = scope.get_heap_statistics().total_allocated_bytes();
                let mut line = Line::new(room);
                line.argument(scope, &control, value);
                let after = scope.get_heap_statistics().total_allocated_bytes();
                (line, after - before)
            };
            for room in 1..=begin.len() {
                let (line, bytes) = allocated(room);
                assert_eq!(line.bytes(), &begin.as_bytes()[..room]);
                assert!(
                    bytes < LITTLE,
                    "{begin}: {bytes} bytes for a line of {room}"
                );
            }
            let (_, bytes) = allocated(begin.len() + 1);
            assert!(bytes > LITTLE, "{begin}: {bytes} bytes for the list");
        }
    }
}
