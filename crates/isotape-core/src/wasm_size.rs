//! What a WebAssembly module will cost, told from its bytes before V8 compiles it.
//!
//! What V8 really takes is counted, see `malloc`. This is for a refusal the program can catch, before V8
//! begins: once it has begun it cannot be refused, and it holds a lock of the process while it reads
//! types. It leaves out what V8 needs only for a moment, such as to check the body of a function.
//!
//! The factors were measured with modules made of one kind of section, in V8 15.8, and rounded up.
//! `tests/wasm.rs` in this crate has such a module for each.

use std::hash::Hasher;

/// What V8 keeps for any module.
const MODULE: usize = 16 * 1024;

/// What V8 keeps for each entry of a section, on top of [`per_byte`]. It also makes room for as
/// many entries as the section claims to have, before it looks whether they are there.
const ENTRY: usize = 64;

/// The same for a segment of elements: V8 does not make room before, so it moves them as they grow.
const SEGMENT: usize = 256;

/// V8 refuses a section that claims more, before it makes room: `kV8Max…` in its
/// `src/wasm/wasm-limits.h`.
const MOST_ENTRIES: usize = 1_000_000;

/// The same for the name of a function: 48 for a place in a map, and 8 to 32 in a list that V8 makes of it, depending on how far apart the
/// numbers of the functions are. That can be 80, and then what a program may have past its bound for a moment covers the rest.
const NAME: usize = 64;
/// What V8 needs for a name at the most, once an error has been made in the module: see [`Size::later`]. The same for the place of a name
/// that it copies.
pub(crate) const MOST_OF_A_NAME: usize = 80;

/// What V8 needs for a moment for each byte of the longest name in the section `name`, when it makes a string of it: it writes the name into
/// a place of twice the size, and decodes it from there to two bytes for each if it is not all Latin-1. See `GetWasmFunctionDebugName` in
/// its `src/debug/debug-wasm-objects.cc` and `Factory::InternalizeUtf8String`.
const LONGEST_NAME: usize = 4;

/// For each byte of a name that V8 copies: one that stays, and up to five for a moment. It decodes the name to two bytes for each, and
/// writes it into a place that doubles. See `NamesProvider::ComputeExportName` in its `src/wasm/names-provider.cc`.
const COPIED_NAME: usize = 6;

/// What V8 keeps for each byte of a section. The entries of most kinds can be tiny.
fn per_byte(section: u8) -> usize {
    match section {
        TYPES => 48,
        IMPORTS => 80,
        FUNCTIONS => 100,
        TABLES => 16,
        MEMORIES => 32,
        GLOBALS => 8,
        EXPORTS => 12,
        TAGS => 12,
        // The bytes themselves. Large entries are the rule, tiny ones are counted.
        _ => 1,
    }
}

const CUSTOM: u8 = 0;
const TYPES: u8 = 1;
const IMPORTS: u8 = 2;
const FUNCTIONS: u8 = 3;
const TABLES: u8 = 4;
const MEMORIES: u8 = 5;
const GLOBALS: u8 = 6;
const EXPORTS: u8 = 7;
const ELEMENTS: u8 = 9;
const TAGS: u8 = 13;

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Size {
    /// Bytes V8 keeps as long as the module lives.
    pub(crate) kept: usize,
    /// See [`type_weight`].
    pub(crate) types: usize,
    /// Those that it defines. V8 has a [place](crate::wasm_places) for each.
    pub(crate) functions: usize,
    /// Bytes that V8 can need for names when an error is made in a function of the module, long after it has made the module. isotape
    /// asks for the names of the functions that an error came through. For the first one, V8 makes a map of all names of functions in the
    /// section `name`. If the function has none there, it also copies the names of all functions that the module imports or exports.
    pub(crate) later: usize,
}

/// V8 keeps types for the whole process, and for ever: 40 for each and one for each byte of its
/// definition.
pub(crate) const fn type_weight(types: usize, bytes: usize) -> usize {
    types.saturating_mul(40).saturating_add(bytes)
}

/// Each parameter of a function after the eighth, and each result after the first, counts as so many bytes, not as one. When an instance imports
/// a function that is not a usual one, V8 compiles a piece of machine code for its type: up to 140 bytes for a parameter and 370 for a result on x64.
/// All that one program can have of these has to fit into `malloc::MOST_OF_AN_INSTANCE`.
const FURTHER_PARAMETER: usize = 3;
const FURTHER_RESULT: usize = 8;

/// Never too little for a module that V8 accepts. For anything else V8 stops at the first error,
/// and what it has read by then is counted. `types` gets all sections with types.
pub(crate) fn of(module: &[u8], types: &mut impl Hasher) -> Size {
    let mut size = Size {
        kept: module.len().saturating_add(MODULE),
        ..Size::default()
    };
    // The header has 8 bytes. V8 reads nothing if it is wrong.
    let mut rest = Reader(module.get(8..).unwrap_or_default());
    while let Some(id) = rest.byte() {
        let Some(len) = rest.number() else { break };
        // V8 reads a section that is longer than the module up to its end.
        let section = rest.take(len as usize);
        let kept = if id == CUSTOM {
            let (kept, later) = custom(section);
            size.later = size.later.saturating_add(later);
            kept
        } else {
            let entries = Reader(section).number().unwrap_or(0) as usize;
            let entries = entries.min(MOST_ENTRIES);
            size.kept = size
                .kept
                .saturating_add(entries * if id == ELEMENTS { SEGMENT } else { ENTRY });
            if matches!(id, IMPORTS | EXPORTS) {
                // Whatever they are, and all bytes as if they were names.
                let places = entries.min(section.len()).saturating_mul(MOST_OF_A_NAME);
                let names = section.len().saturating_mul(COPIED_NAME);
                size.later = size.later.saturating_add(places).saturating_add(names);
            }
            if id == FUNCTIONS {
                // Each takes a byte. V8 refuses a module that says it has more, and gives those no place.
                let functions = entries.min(section.len());
                size.functions = size.functions.saturating_add(functions);
            }
            section.len().saturating_mul(per_byte(id))
        };
        size.kept = size.kept.saturating_add(kept);
        if id == TYPES {
            // With its length: the same bytes cut into other sections are other types, of another weight.
            types.write_usize(section.len());
            types.write(section);
            let (types, more) = count_types(section);
            let weight = type_weight(types, section.len().saturating_add(more));
            size.types = size.types.saturating_add(weight);
        }
    }
    size
}

/// How many imports a module has that V8 has accepted. V8 takes no more than the section says: see the test
/// `v8_takes_no_groups_of_imports`.
pub(crate) fn imports(module: &[u8]) -> usize {
    let mut rest = Reader(module.get(8..).unwrap_or_default());
    while let Some(id) = rest.byte() {
        let Some(len) = rest.number() else { break };
        let section = rest.take(len as usize);
        if id == IMPORTS {
            return Reader(section).number().unwrap_or(0) as usize;
        }
    }
    0
}

/// What V8 keeps of a section for tools, and what it needs [later](Size::later). It makes tables from the names of functions and from
/// hints for the compiler. Others, such as what debuggers need, stay bytes.
///
/// Of hints it keeps a map for each function that has a part of its own there, also if that is empty. In a section with more than some
/// thousand functions such a part has 4 bytes or more, and takes some 100. That is so for hints about branches, the only ones that V8 reads
/// without `--wasm-compilation-hints`. The targets of calls would need some 40 for each byte.
fn custom(section: &[u8]) -> (usize, usize) {
    let mut reader = Reader(section);
    let len = reader.number().unwrap_or(0) as usize;
    let name = reader.take(len);
    if name == b"name" {
        let (names, longest) = read_names(reader);
        let kept = section.len().saturating_add(names.saturating_mul(NAME));
        let later = names.saturating_mul(MOST_OF_A_NAME);
        (
            kept,
            later.saturating_add(longest.saturating_mul(LONGEST_NAME)),
        )
    } else if name.starts_with(b"metadata.") {
        (section.len().saturating_mul(32), 0)
    } else {
        (section.len(), 0)
    }
}

/// How many names of functions there are, or more, if we do not understand it, and how long the longest is. It takes the first part with such
/// names, and reads on to the end of the section, whatever length the part says it has. See `DecodeFunctionNames` in V8's
/// `src/wasm/module-decoder.cc`.
fn read_names(mut reader: Reader) -> (usize, usize) {
    const OF_FUNCTIONS: u8 = 1;
    while let Some(kind) = reader.byte() {
        let Some(len) = reader.number() else { break };
        if kind == OF_FUNCTIONS {
            let claimed = reader.number().unwrap_or(0) as usize;
            // Each has a number and a length.
            let names = claimed.min(reader.0.len() / 2);
            let mut longest = 0;
            for _ in 0..names {
                let (Some(_), Some(len)) = (reader.number(), reader.number()) else {
                    break;
                };
                longest = longest.max(reader.take(len as usize).len());
            }
            return (names, longest);
        }
        reader.take(len as usize);
    }
    (0, 0)
}

/// How many types the section defines, and for how many bytes more they count than they have. If we do not understand it, as many types
/// as it could: the shortest definition has two bytes.
fn count_types(section: &[u8]) -> (usize, usize) {
    read_types(section).unwrap_or((section.len() / 2, 0))
}

/// See `DecodeTypeSection` in V8's `src/wasm/module-decoder-impl.h`.
fn read_types(section: &[u8]) -> Option<(usize, usize)> {
    const GROUP: u8 = 0x4e;
    const SUBTYPE: u8 = 0x50;
    const FINAL_SUBTYPE: u8 = 0x4f;
    const FUNCTION: u8 = 0x60;
    const STRUCT: u8 = 0x5f;
    const ARRAY: u8 = 0x5e;

    let mut reader = Reader(section);
    let groups = reader.number()?;
    let (mut types, mut more) = (0, 0_usize);
    for _ in 0..groups {
        let members = if reader.0.first() == Some(&GROUP) {
            reader.byte();
            reader.number()?
        } else {
            1
        };
        for _ in 0..members {
            let mut kind = reader.byte()?;
            if kind == SUBTYPE || kind == FINAL_SUBTYPE {
                for _ in 0..reader.number()? {
                    reader.number()?;
                }
                kind = reader.byte()?;
            }
            match kind {
                FUNCTION => {
                    for (as_one, further) in [(8, FURTHER_PARAMETER), (1, FURTHER_RESULT)] {
                        let values = reader.number()?;
                        for _ in 0..values {
                            reader.value_type()?;
                        }
                        let further = values.saturating_sub(as_one) as usize * (further - 1);
                        more = more.saturating_add(further);
                    }
                }
                STRUCT => {
                    for _ in 0..reader.number()? {
                        reader.value_type()?;
                        reader.byte()?;
                    }
                }
                ARRAY => {
                    reader.value_type()?;
                    reader.byte()?;
                }
                _ => return None,
            }
            types += 1;
        }
    }
    reader.0.is_empty().then_some((types, more))
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn byte(&mut self) -> Option<u8> {
        let (first, rest) = self.0.split_first()?;
        self.0 = rest;
        Some(*first)
    }

    /// An unsigned LEB128 number of at most 32 bits. V8 takes no more than 5 bytes either.
    fn number(&mut self) -> Option<u32> {
        let mut number = 0;
        for shift in (0..35).step_by(7) {
            let byte = self.byte()?;
            number |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return u32::try_from(number).ok();
            }
        }
        None
    }

    /// As many of the next `len` bytes as there are.
    fn take(&mut self, len: usize) -> &'a [u8] {
        let (taken, rest) = self.0.split_at(len.min(self.0.len()));
        self.0 = rest;
        taken
    }

    fn value_type(&mut self) -> Option<()> {
        const REF: u8 = 0x64;
        const REF_NULL: u8 = 0x63;
        if matches!(self.byte()?, REF | REF_NULL) {
            // The number of a type, or one byte for a type that has a name.
            self.number()?;
        }
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use std::hash::DefaultHasher;

    use super::*;

    fn module(sections: &[(u8, &[u8])]) -> Vec<u8> {
        let mut bytes = b"\0asm\x01\0\0\0".to_vec();
        for (id, section) in sections {
            bytes.push(*id);
            let mut len = section.len();
            while len > 127 {
                bytes.push(len as u8 | 0x80);
                len >>= 7;
            }
            bytes.push(len as u8);
            bytes.extend_from_slice(section);
        }
        bytes
    }

    #[test]
    fn types_of_all_kinds_are_counted() {
        for (section, count) in [
            (&b"\x00"[..], 0),
            (b"\x01\x60\x00\x00", 1),
            (b"\x02\x60\x02\x7f\x64\x00\x01\x7e\x5f\x00", 2),
            // A group of a struct with two fields and a final subtype of it.
            (
                b"\x01\x4e\x02\x50\x00\x5f\x02\x7f\x00\x63\x70\x01\x4f\x01\x00\x5e\x78\x01",
                2,
            ),
            (b"\x02\x4e\x00\x5e\x7f\x00", 1),
        ] {
            assert_eq!(read_types(section), Some((count, 0)), "{section:x?}");
        }
        // A form we do not know, a section that ends too early, and one that ends too late.
        assert_eq!(count_types(b"\x01\x5d\x00\x00\x00\x00"), (3, 0));
        assert_eq!(count_types(b"\x05\x5f\x00\x5f\x00"), (2, 0));
        assert_eq!(count_types(b"\x01\x5f\x00\x5f\x00"), (2, 0));
    }

    #[test]
    fn names_count_for_what_v8_makes_of_them_later() {
        let later = |id: u8, section: &[u8]| size(&module(&[(id, section)])).later;
        let own = |names: &[u8]| later(CUSTOM, &[b"\x04name", names].concat());
        assert_eq!(own(b"\x00\x02\x01m"), 0);
        let two = 2 * MOST_OF_A_NAME;
        assert_eq!(
            own(b"\x01\x00\x02\x00\x03abc\x01\x01d"),
            two + 3 * LONGEST_NAME
        );
        // The second says it is longer than there is room for.
        assert_eq!(
            own(b"\x01\x00\x02\x00\x01a\x01\x7fbcde"),
            two + 4 * LONGEST_NAME
        );
        for id in [IMPORTS, EXPORTS] {
            let section = b"\x02\x01a\x01b\x00\x00\x01a\x01c\x00\x00";
            assert_eq!(later(id, section), two + section.len() * COPIED_NAME);
            // More than there can be.
            assert_eq!(later(id, b"\x7f\x00"), two + 2 * COPIED_NAME);
        }
        assert_eq!(later(FUNCTIONS, b"\x01\x00"), 0);
    }

    #[test]
    fn names_of_functions_count_each() {
        let kept = |parts: &[u8]| {
            let section = [b"\x04name", parts].concat();
            size(&module(&[(CUSTOM, &section)])).kept - 2 * section.len()
        };
        let none = kept(b"");
        // The name of the module, and those of two functions: one is empty.
        assert_eq!(
            kept(b"\x00\x02\x01m\x01\x06\x02\x00\x01f\x01\x00"),
            none + 2 * NAME
        );
        // V8 reads on to the end of the section, however short the part says it is.
        assert_eq!(kept(b"\x01\x00\x02\x00\x00\x01\x00"), none + 2 * NAME);
        // It says it has more than there is room for, and ends too early.
        assert_eq!(kept(b"\x01\x7f\x7f\x00\x00\x01\x00"), none + 2 * NAME);
        // V8 makes nothing of the names of other things before somebody debugs.
        assert_eq!(kept(b"\x04\x05\x02\x00\x00\x01\x00"), none);
    }

    /// What V8 compiles for such a type is larger than for as many parameters.
    #[test]
    fn many_parameters_and_results_count_more() {
        let weight = |section: &[u8]| {
            let mut module = b"\0asm\x01\0\0\0\x01".to_vec();
            module.push(section.len() as u8);
            module.extend(section);
            size(&module).types
        };
        assert_eq!(
            weight(b"\x01\x60\x08\x7d\x7d\x7d\x7d\x7d\x7d\x7d\x7d\x01\x7d"),
            40 + 13
        );
        let ten = b"\x01\x60\x0a\x7d\x7d\x7d\x7d\x7d\x7d\x7d\x7d\x7d\x7d\x00";
        assert_eq!(weight(ten), 40 + 14 + 2 * 2);
        assert_eq!(weight(b"\x01\x60\x01\x7d\x03\x7d\x7d\x7d"), 40 + 8 + 2 * 7);
        // In a group, and references of more than one byte.
        let two = b"\x01\x4e\x02\x60\x00\x02\x7f\x7f\x60\x00\x02\x63\x00\x7f";
        assert_eq!(weight(two), 2 * 40 + 14 + 2 * 7);
    }

    fn size(module: &[u8]) -> Size {
        of(module, &mut DefaultHasher::new())
    }

    #[test]
    fn every_section_with_types_counts() {
        let types: (u8, &[u8]) = (TYPES, b"\x01\x5f\x00");
        let twice = module(&[types, (FUNCTIONS, b"\x00"), types]);
        assert_eq!(size(&twice).types, 2 * type_weight(1, 3));
        // And they are known again by their bytes, whatever is around them.
        let known_as = |module: &[u8]| {
            let mut hasher = DefaultHasher::new();
            of(module, &mut hasher);
            hasher.finish()
        };
        let once = module(&[types]);
        assert_eq!(
            known_as(&once),
            known_as(&module(&[types, (CUSTOM, b"\x01x")]))
        );
        assert_ne!(known_as(&once), known_as(&twice));
        assert_ne!(
            known_as(&once),
            known_as(&module(&[(TYPES, b"\x01\x5e\x7f\x00")]))
        );
        // The same bytes cut in two are not the same types, and can count for far less.
        let whole = module(&[(TYPES, b"\x04\x5f\x00\x5f\x00\x5f\x00\x5f\x00")]);
        let cut = module(&[
            (TYPES, b"\x04\x5f\x00"),
            (TYPES, b"\x5f\x00\x5f\x00\x5f\x00"),
        ]);
        assert_ne!(known_as(&whole), known_as(&cut));
    }

    #[test]
    fn imports_are_found_behind_other_sections() {
        let types: (u8, &[u8]) = (TYPES, b"\x01\x60\x00\x00");
        let imports_of = |sections: &[(u8, &[u8])]| imports(&module(sections));
        assert_eq!(imports_of(&[]), 0);
        assert_eq!(imports_of(&[types, (FUNCTIONS, b"\x01\x00")]), 0);
        let long = [&b"\x01x"[..], &[IMPORTS; 200]].concat();
        let two = [(CUSTOM, &long[..]), types, (IMPORTS, b"\x80\x02\x00")];
        assert_eq!(imports_of(&two), 256);
    }

    #[test]
    fn what_a_section_claims_to_have_is_counted() {
        // One million functions, and not one is there. V8 does not make room for more.
        let claimed = |section: &[u8]| size(&module(&[(FUNCTIONS, section)])).kept / ENTRY;
        assert!(claimed(b"\xc0\x84\x3d") >= MOST_ENTRIES);
        let functions = |section: &[u8]| size(&module(&[(FUNCTIONS, section)])).functions;
        assert_eq!(functions(b"\x03\0\0\0"), 3);
        assert_eq!(functions(b"\xc0\x84\x3d"), 3);
        assert!(claimed(b"\xff\xff\xff\xff\x0f") < MOST_ENTRIES + 1000);
    }

    #[test]
    fn nonsense_is_no_problem() {
        for bytes in [
            &b""[..],
            b"\0asm",
            b"\0asm\x01\0\0\0\x01",
            b"\0asm\x01\0\0\0\x01\xff\xff\xff\xff\xff\xff",
            b"\0asm\x01\0\0\0\x01\xff\xff\xff\xff\x0f\x01",
            b"\0asm\x01\0\0\0\x0a\x03\xff\xff\xff",
        ] {
            size(bytes);
        }
    }
}
