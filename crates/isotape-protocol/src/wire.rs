use crate::Violation;

/// The longest string V8 can make, in UTF-16 units.
pub const MAX_STRING_UNITS: usize = (1 << 29) - 24;

/// A `Uint8Array` of this many bytes or more has its content at a multiple of [`ALIGNMENT`] in the message:
/// where an `ArrayBuffer` can lie without a copy. One that fits into a frame is quickly copied, and is not
/// padded.
pub const ALIGNED_FROM: usize = 64 * 1024;

/// The widest elements an `ArrayBuffer` can be seen as have 8 bytes.
pub const ALIGNMENT: usize = 8;

/// What a property name takes besides its text, by the charges of docs/protocol.md, or `None` if it
/// does not cross. The writer and the reader both ask here, and nowhere else is a name judged.
///
/// V8 hashes a name of more than 16,383 units by its length alone and compares it with every other
/// of that length, also those of earlier messages: no charge on one message bounds that.
pub fn name_charge(units: usize) -> Option<u32> {
    (units <= 16_383).then_some(128)
}

/// A string as V8 holds it, still in the message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Str<'a> {
    /// One byte a character, Latin-1.
    OneByte(&'a [u8]),
    /// UTF-16, little-endian, lone surrogates included. Starts at an even offset of the message,
    /// so in a body from [`FrameReader`](crate::FrameReader) it can usually be read as `[u16]` in
    /// place.
    TwoByte(&'a [u8]),
}

impl Str<'_> {
    /// Length in UTF-16 units: what `length` is in JavaScript.
    pub fn units(&self) -> usize {
        match self {
            Self::OneByte(bytes) => bytes.len(),
            Self::TwoByte(bytes) => bytes.len() / 2,
        }
    }

    /// Lone surrogates become `U+FFFD`.
    pub fn to_string_lossy(&self) -> String {
        match self {
            Self::OneByte(bytes) => bytes.iter().map(|&byte| char::from(byte)).collect(),
            Self::TwoByte(bytes) => {
                let units = bytes
                    .as_chunks()
                    .0
                    .iter()
                    .map(|&unit| u16::from_le_bytes(unit));
                char::decode_utf16(units)
                    .map(|unit| unit.unwrap_or(char::REPLACEMENT_CHARACTER))
                    .collect()
            }
        }
    }
}

/// Reads one message. Never past its end.
#[derive(Clone)]
pub struct Reader<'a> {
    body: &'a [u8],
    position: usize,
    /// The least number of bytes the arrays and objects around this point still need. A count is
    /// accepted only when it fits beside them, so all counts of a message together never pass its
    /// length, and room for `count` things may be made at once.
    owed: u64,
}

impl<'a> Reader<'a> {
    pub fn at(body: &'a [u8], position: usize) -> Self {
        Self {
            body,
            position,
            owed: 0,
        }
    }

    pub fn position(&self) -> usize {
        self.position
    }

    pub fn body(&self) -> &'a [u8] {
        self.body
    }

    pub fn take(&mut self, bytes: usize) -> Result<&'a [u8], Violation> {
        let taken = self.body[self.position..]
            .get(..bytes)
            .ok_or(Violation::Truncated)?;
        self.position += bytes;
        Ok(taken)
    }

    /// A count of things of at least `least` bytes each. [`Self::paid`] takes each off again.
    pub fn count(&mut self, least: u32) -> Result<u32, Violation> {
        let count = self.varint()?;
        let owed = self.owed + u64::from(count) * u64::from(least);
        if owed > (self.body.len() - self.position) as u64 {
            return Err(Violation::Truncated);
        }
        self.owed = owed;
        Ok(count)
    }

    pub fn paid(&mut self, least: u32) {
        self.owed -= u64::from(least);
    }

    /// `count` things of at least `least` bytes each.
    pub fn list<T>(
        &mut self,
        least: u32,
        mut item: impl FnMut(&mut Self) -> Result<T, Violation>,
    ) -> Result<Vec<T>, Violation> {
        let count = self.count(least)?;
        let mut items = Vec::with_capacity(count as usize);
        for _ in 0..count {
            self.paid(least);
            items.push(item(self)?);
        }
        Ok(items)
    }

    pub fn u8(&mut self) -> Result<u8, Violation> {
        Ok(self.take(1)?[0])
    }

    pub fn varint(&mut self) -> Result<u32, Violation> {
        let mut value = 0;
        for shift in [0, 7, 14, 21] {
            let byte = self.u8()?;
            value |= u32::from(byte & 0x7f) << shift;
            if byte < 0x80 {
                return Ok(value);
            }
        }
        let byte = self.u8()?;
        if byte > 0x0f {
            return Err(Violation::BadNumber);
        }
        Ok(value | u32::from(byte) << 28)
    }

    pub fn f64(&mut self) -> Result<f64, Violation> {
        let mut bytes = [0; 8];
        bytes.copy_from_slice(self.take(8)?);
        let value = f64::from_le_bytes(bytes);
        // V8 gives some NaN bit patterns a meaning of their own, such as "hole in an array".
        Ok(if value.is_nan() { f64::NAN } else { value })
    }

    /// The content of a `Uint8Array`.
    pub fn bytes(&mut self) -> Result<&'a [u8], Violation> {
        let length = self.varint()? as usize;
        if length >= ALIGNED_FROM {
            self.align(ALIGNMENT)?;
        }
        self.take(length)
    }

    /// Where the content of a long `Uint8Array` lies in the file, and its length.
    pub fn bytes_in_file(&mut self) -> Result<(u32, u32), Violation> {
        let (at, length) = (self.u32()?, self.u32()?);
        if (length as usize) < ALIGNED_FROM || !(at as usize).is_multiple_of(ALIGNMENT) {
            return Err(Violation::BadField);
        }
        // What follows stands as if the content were here, so that the writer can put it here without moving the rest
        // off its even offsets.
        while !(self.position as u32)
            .wrapping_sub(length)
            .is_multiple_of(ALIGNMENT as u32)
        {
            if self.u8()? != 0 {
                return Err(Violation::BadField);
            }
        }
        Ok((at, length))
    }

    fn u32(&mut self) -> Result<u32, Violation> {
        let mut bytes = [0; 4];
        bytes.copy_from_slice(self.take(4)?);
        Ok(u32::from_le_bytes(bytes))
    }

    pub fn string(&mut self) -> Result<Str<'a>, Violation> {
        let head = self.varint()? as usize;
        if head / 2 > MAX_STRING_UNITS {
            return Err(Violation::TooLong);
        }
        self.text(head)
    }

    /// The key of an object.
    pub fn name(&mut self) -> Result<Str<'a>, Violation> {
        let head = self.varint()? as usize;
        name_charge(head / 2).ok_or(Violation::TooLong)?;
        self.text(head)
    }

    fn text(&mut self, head: usize) -> Result<Str<'a>, Violation> {
        let units = head / 2;
        if head.is_multiple_of(2) {
            return Ok(Str::OneByte(self.take(units)?));
        }
        self.align(2)?;
        Ok(Str::TwoByte(self.take(units * 2)?))
    }

    /// Past the padding that puts what follows at a multiple of `to`.
    pub fn align(&mut self, to: usize) -> Result<(), Violation> {
        let padding = self.take(self.position.next_multiple_of(to) - self.position)?;
        if padding.iter().any(|&byte| byte != 0) {
            return Err(Violation::BadField);
        }
        Ok(())
    }

    pub fn end(&self) -> Result<(), Violation> {
        if self.position == self.body.len() {
            Ok(())
        } else {
            Err(Violation::TrailingBytes)
        }
    }
}

pub fn put_varint(out: &mut Vec<u8>, mut value: u32) {
    while value > 0x7f {
        out.push(value as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

/// How many bytes [`put_varint`] writes.
pub fn varint_len(value: usize) -> usize {
    value.max(1).ilog2() as usize / 7 + 1
}

/// Zeros up to a multiple of `to`.
pub fn put_padding(out: &mut Vec<u8>, to: usize) {
    out.resize(out.len().next_multiple_of(to), 0);
}

/// Length and content.
pub fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    let length = u32::try_from(bytes.len()).expect("no message is larger than 4 GiB");
    put_varint(out, length);
    out.extend_from_slice(bytes);
}

/// `text`, cut after `most` UTF-16 units.
pub fn put_text(out: &mut Vec<u8>, text: &str, most: usize) {
    let mut units = 0;
    let mut end = text.len();
    let mut latin1 = true;
    for (at, char) in text.char_indices() {
        if units + char.len_utf16() > most {
            end = at;
            break;
        }
        units += char.len_utf16();
        latin1 &= u32::from(char) <= 0xff;
    }
    let text = &text[..end];
    let units = u32::try_from(units).expect("`most` is small");
    if latin1 {
        put_varint(out, units * 2);
        out.extend(text.chars().map(|char| char as u8));
    } else {
        put_varint(out, units * 2 + 1);
        put_padding(out, 2);
        out.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
    }
}
