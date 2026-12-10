//! The parts of the FlatBuffers wire format SolarXR uses: tables, vectors of
//! tables, strings, scalars, structs and unions
//! (<https://flatbuffers.dev/internals/>). Reading checks every offset
//! against the buffer, so a malformed message is an error rather than a
//! panic.

use thiserror::Error;

use crate::{Quat, Vec3};

/// A message that does not follow the FlatBuffers format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum DecodeError {
    #[error("an offset points outside the message")]
    OutOfBounds,
    #[error("a string is not UTF-8")]
    InvalidUtf8,
}

type Result<T> = std::result::Result<T, DecodeError>;

fn bytes<const N: usize>(buf: &[u8], pos: usize) -> Result<[u8; N]> {
    buf.get(pos..pos.checked_add(N).ok_or(DecodeError::OutOfBounds)?)
        .and_then(|b| b.try_into().ok())
        .ok_or(DecodeError::OutOfBounds)
}

fn read_u16(buf: &[u8], pos: usize) -> Result<u16> {
    bytes(buf, pos).map(u16::from_le_bytes)
}

fn read_u32(buf: &[u8], pos: usize) -> Result<u32> {
    bytes(buf, pos).map(u32::from_le_bytes)
}

fn read_f32(buf: &[u8], pos: usize) -> Result<f32> {
    bytes(buf, pos).map(f32::from_le_bytes)
}

/// Follows the unsigned offset stored at `pos`.
fn follow(buf: &[u8], pos: usize) -> Result<usize> {
    let offset = usize::try_from(read_u32(buf, pos)?).map_err(|_| DecodeError::OutOfBounds)?;
    pos.checked_add(offset).ok_or(DecodeError::OutOfBounds)
}

/// A table in a received message.
#[derive(Debug, Clone, Copy)]
pub struct Table<'a> {
    buf: &'a [u8],
    pos: usize,
    vtable: usize,
    vtable_len: u16,
}

impl<'a> Table<'a> {
    /// The root table of a message.
    pub fn root(buf: &'a [u8]) -> Result<Self> {
        Self::at(buf, follow(buf, 0)?)
    }

    fn at(buf: &'a [u8], pos: usize) -> Result<Self> {
        let soffset = i64::from(i32::from_le_bytes(bytes(buf, pos)?));
        let vtable =
            usize::try_from(i64::try_from(pos).map_err(|_| DecodeError::OutOfBounds)? - soffset)
                .map_err(|_| DecodeError::OutOfBounds)?;
        let vtable_len = read_u16(buf, vtable)?;
        Ok(Self {
            buf,
            pos,
            vtable,
            vtable_len,
        })
    }

    /// Where field `id` starts, or `None` if the table leaves it out.
    fn field(&self, id: u16) -> Result<Option<usize>> {
        let entry = 4 + 2 * u32::from(id);
        if entry + 2 > u32::from(self.vtable_len) {
            return Ok(None);
        }
        let offset = read_u16(self.buf, self.vtable + entry as usize)?;
        Ok((offset != 0).then(|| self.pos + usize::from(offset)))
    }

    pub fn u8(&self, id: u16) -> Result<Option<u8>> {
        self.field(id)?
            .map(|pos| self.buf.get(pos).copied().ok_or(DecodeError::OutOfBounds))
            .transpose()
    }

    pub fn bool(&self, id: u16) -> Result<bool> {
        Ok(self.u8(id)?.is_some_and(|value| value != 0))
    }

    pub fn u16(&self, id: u16) -> Result<Option<u16>> {
        self.field(id)?
            .map(|pos| read_u16(self.buf, pos))
            .transpose()
    }

    pub fn u32(&self, id: u16) -> Result<Option<u32>> {
        self.field(id)?
            .map(|pos| read_u32(self.buf, pos))
            .transpose()
    }

    pub fn f32(&self, id: u16) -> Result<Option<f32>> {
        self.field(id)?
            .map(|pos| read_f32(self.buf, pos))
            .transpose()
    }

    /// A struct of `N` little-endian `f32`s, such as `Vec3f` or `Quat`.
    pub fn f32_struct<const N: usize>(&self, id: u16) -> Result<Option<[f32; N]>> {
        let Some(pos) = self.field(id)? else {
            return Ok(None);
        };
        let mut values = [0.0; N];
        for (i, value) in values.iter_mut().enumerate() {
            *value = read_f32(self.buf, pos + 4 * i)?;
        }
        Ok(Some(values))
    }

    /// A SolarXR `Quat { x, y, z, w }`.
    pub fn quat(&self, id: u16) -> Result<Option<Quat>> {
        Ok(self.f32_struct(id)?.map(|[x, y, z, w]| Quat { x, y, z, w }))
    }

    /// A SolarXR `Vec3f { x, y, z }`.
    pub fn vec3(&self, id: u16) -> Result<Option<Vec3>> {
        Ok(self.f32_struct(id)?.map(|[x, y, z]| Vec3 { x, y, z }))
    }

    pub fn table(&self, id: u16) -> Result<Option<Table<'a>>> {
        self.field(id)?
            .map(|pos| Self::at(self.buf, follow(self.buf, pos)?))
            .transpose()
    }

    pub fn string(&self, id: u16) -> Result<Option<&'a str>> {
        let Some(pos) = self.field(id)? else {
            return Ok(None);
        };
        let start = follow(self.buf, pos)?;
        let len =
            usize::try_from(read_u32(self.buf, start)?).map_err(|_| DecodeError::OutOfBounds)?;
        let text = self
            .buf
            .get(
                start + 4
                    ..(start + 4)
                        .checked_add(len)
                        .ok_or(DecodeError::OutOfBounds)?,
            )
            .ok_or(DecodeError::OutOfBounds)?;
        std::str::from_utf8(text)
            .map(Some)
            .map_err(|_| DecodeError::InvalidUtf8)
    }

    /// The vector of bytes or `u8` enums at field `id`, empty if the field is
    /// left out.
    pub fn u8s(&self, id: u16) -> Result<&'a [u8]> {
        let Some(pos) = self.field(id)? else {
            return Ok(&[]);
        };
        let start = follow(self.buf, pos)?;
        let len =
            usize::try_from(read_u32(self.buf, start)?).map_err(|_| DecodeError::OutOfBounds)?;
        self.buf
            .get(
                start + 4
                    ..(start + 4)
                        .checked_add(len)
                        .ok_or(DecodeError::OutOfBounds)?,
            )
            .ok_or(DecodeError::OutOfBounds)
    }

    /// The tables in the vector at field `id`, empty if the field is left out.
    pub fn tables(&self, id: u16) -> Result<Tables<'a>> {
        let Some(pos) = self.field(id)? else {
            return Ok(Tables {
                buf: self.buf,
                next: 0,
                remaining: 0,
            });
        };
        let start = follow(self.buf, pos)?;
        let len = read_u32(self.buf, start)?;
        // Each element is a 4-byte offset, so a length the buffer cannot hold
        // is malformed, and checking it here bounds the iteration.
        if u64::from(len) * 4 > (self.buf.len() - start.min(self.buf.len())) as u64 {
            return Err(DecodeError::OutOfBounds);
        }
        Ok(Tables {
            buf: self.buf,
            next: start + 4,
            remaining: len,
        })
    }

    /// A union, stored as a type field `id` followed by its value at `id + 1`.
    pub fn union(&self, id: u16) -> Result<Option<(u8, Table<'a>)>> {
        match (self.u8(id)?, self.table(id + 1)?) {
            (Some(kind), Some(value)) if kind != 0 => Ok(Some((kind, value))),
            _ => Ok(None),
        }
    }
}

/// The tables in a vector.
#[derive(Debug, Clone)]
pub struct Tables<'a> {
    buf: &'a [u8],
    next: usize,
    remaining: u32,
}

impl<'a> Iterator for Tables<'a> {
    type Item = Result<Table<'a>>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining == 0 {
            return None;
        }
        let pos = self.next;
        self.next += 4;
        self.remaining -= 1;
        Some(follow(self.buf, pos).and_then(|table| Table::at(self.buf, table)))
    }
}

/// A value to write into a table field or a vector.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Bool(bool),
    U8(u8),
    U16(u16),
    U32(u32),
    #[cfg(test)]
    F32(f32),
    /// A SolarXR `Quat { x, y, z, w }` struct stored inline.
    #[cfg(test)]
    Quat([f32; 4]),
    /// A SolarXR `Vec3f { x, y, z }` struct stored inline.
    #[cfg(test)]
    Vec3([f32; 3]),
    Table(TableValue),
    Tables(Vec<TableValue>),
    /// A vector of bytes or `u8` enums.
    #[cfg(test)]
    U8s(Vec<u8>),
    String(String),
}

impl Value {
    #[cfg(test)]
    pub fn quat(q: Quat) -> Self {
        Self::Quat([q.x, q.y, q.z, q.w])
    }

    #[cfg(test)]
    pub fn vec3(v: Vec3) -> Self {
        Self::Vec3([v.x, v.y, v.z])
    }

    /// The size and alignment of the value inside its table.
    fn inline_layout(&self) -> (usize, usize) {
        match self {
            Self::Bool(_) | Self::U8(_) => (1, 1),
            Self::U16(_) => (2, 2),
            #[cfg(test)]
            Self::Quat(_) => (16, 4),
            #[cfg(test)]
            Self::Vec3(_) => (12, 4),
            #[cfg(test)]
            Self::F32(_) | Self::U8s(_) => (4, 4),
            Self::U32(_) | Self::Table(_) | Self::Tables(_) | Self::String(_) => (4, 4),
        }
    }
}

/// A table to write, as a list of fields by id.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TableValue {
    fields: Vec<(u16, Value)>,
}

impl TableValue {
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with(mut self, id: u16, value: Value) -> Self {
        self.fields.push((id, value));
        self
    }

    /// Adds a union: its type at field `id` and its value at `id + 1`.
    #[must_use]
    pub fn with_union(self, id: u16, kind: u8, value: TableValue) -> Self {
        self.with(id, Value::U8(kind))
            .with(id + 1, Value::Table(value))
    }

    /// Writes the table as the root of a message.
    pub fn finish(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(128);
        buf.resize(4, 0);
        let mut writer = Writer { buf };
        let root = writer.table(self);
        writer.patch(0, root);
        writer.buf
    }
}

/// Lays a message out front to back. Each table, vector and string is written
/// after the offset that refers to it, since FlatBuffers offsets point forward.
struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    fn align(&mut self, alignment: usize) {
        let padded = self.buf.len().next_multiple_of(alignment);
        self.buf.resize(padded, 0);
    }

    fn patch(&mut self, at: usize, target: usize) {
        let offset = u32::try_from(target - at).expect("messages stay under 4 GiB");
        self.buf[at..at + 4].copy_from_slice(&offset.to_le_bytes());
    }

    fn u32(&mut self, value: usize) {
        let value = u32::try_from(value).expect("messages stay under 4 GiB");
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    fn table(&mut self, table: &TableValue) -> usize {
        let mut layout = Vec::with_capacity(table.fields.len());
        let mut size: usize = 4;
        for (id, value) in &table.fields {
            let (len, alignment) = value.inline_layout();
            let at = size.next_multiple_of(alignment);
            layout.push((*id, at));
            size = at + len;
        }
        let size = size.next_multiple_of(4);
        let field_count = table.fields.iter().map(|(id, _)| id + 1).max().unwrap_or(0);

        self.align(2);
        let vtable = self.buf.len();
        let mut entries = vec![0u16; usize::from(field_count)];
        for &(id, at) in &layout {
            entries[usize::from(id)] = u16::try_from(at).expect("tables stay under 64 KiB");
        }
        for value in [
            4 + 2 * field_count,
            u16::try_from(size).expect("tables stay under 64 KiB"),
        ]
        .into_iter()
        .chain(entries)
        {
            self.buf.extend_from_slice(&value.to_le_bytes());
        }

        self.align(4);
        let start = self.buf.len();
        let soffset = i32::try_from(start - vtable).expect("vtables sit next to their tables");
        self.buf.resize(start + size, 0);
        self.buf[start..start + 4].copy_from_slice(&soffset.to_le_bytes());

        let mut children = Vec::new();
        for ((_, value), &(_, at)) in table.fields.iter().zip(&layout) {
            let at = start + at;
            let inline: &mut [u8] = &mut self.buf[at..];
            match value {
                Value::Bool(v) => inline[0] = u8::from(*v),
                Value::U8(v) => inline[0] = *v,
                Value::U16(v) => inline[..2].copy_from_slice(&v.to_le_bytes()),
                Value::U32(v) => inline[..4].copy_from_slice(&v.to_le_bytes()),
                #[cfg(test)]
                Value::F32(v) => inline[..4].copy_from_slice(&v.to_le_bytes()),
                #[cfg(test)]
                Value::Quat(values) => {
                    for (i, v) in values.iter().enumerate() {
                        inline[4 * i..4 * i + 4].copy_from_slice(&v.to_le_bytes());
                    }
                }
                #[cfg(test)]
                Value::Vec3(values) => {
                    for (i, v) in values.iter().enumerate() {
                        inline[4 * i..4 * i + 4].copy_from_slice(&v.to_le_bytes());
                    }
                }
                Value::Table(_) | Value::Tables(_) | Value::String(_) => {
                    children.push((at, value));
                }
                #[cfg(test)]
                Value::U8s(_) => children.push((at, value)),
            }
        }
        for (at, value) in children {
            let target = match value {
                Value::Table(child) => self.table(child),
                Value::Tables(children) => self.tables(children),
                Value::String(text) => self.string(text),
                #[cfg(test)]
                Value::U8s(bytes) => self.u8s(bytes),
                _ => unreachable!("only offsets are written out of line"),
            };
            self.patch(at, target);
        }
        start
    }

    fn tables(&mut self, tables: &[TableValue]) -> usize {
        self.align(4);
        let start = self.buf.len();
        self.u32(tables.len());
        let elements = self.buf.len();
        self.buf.resize(elements + 4 * tables.len(), 0);
        for (i, table) in tables.iter().enumerate() {
            let target = self.table(table);
            self.patch(elements + 4 * i, target);
        }
        start
    }

    fn string(&mut self, text: &str) -> usize {
        self.align(4);
        let start = self.buf.len();
        self.u32(text.len());
        self.buf.extend_from_slice(text.as_bytes());
        self.buf.push(0);
        start
    }

    #[cfg(test)]
    fn u8s(&mut self, bytes: &[u8]) -> usize {
        self.align(4);
        let start = self.buf.len();
        self.u32(bytes.len());
        self.buf.extend_from_slice(bytes);
        start
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Vec<u8> {
        TableValue::new()
            .with(0, Value::U8(7))
            .with(2, Value::Vec3([1.0, 2.0, 3.0]))
            .with(3, Value::String("knee".into()))
            .with(
                4,
                Value::Tables(vec![
                    TableValue::new().with(0, Value::U16(513)),
                    TableValue::new().with(1, Value::Bool(true)),
                ]),
            )
            .with_union(5, 3, TableValue::new().with(0, Value::F32(0.5)))
            .with(7, Value::U32(70_000))
            .with(8, Value::U8s(vec![0, 2]))
            .finish()
    }

    #[test]
    fn reads_what_it_writes() -> Result<()> {
        let buf = sample();
        let root = Table::root(&buf)?;
        assert_eq!(root.u8(0)?, Some(7));
        assert_eq!(root.u8(1)?, None);
        assert_eq!(root.f32_struct::<3>(2)?, Some([1.0, 2.0, 3.0]));
        assert_eq!(root.string(3)?, Some("knee"));
        let elements: Vec<Table<'_>> = root.tables(4)?.collect::<Result<_>>()?;
        assert_eq!(elements.len(), 2);
        assert_eq!(elements[0].u16(0)?, Some(513));
        assert!(!elements[0].bool(1)?);
        assert!(elements[1].bool(1)?);
        let (kind, value) = root.union(5)?.ok_or(DecodeError::OutOfBounds)?;
        assert_eq!(kind, 3);
        assert_eq!(value.f32(0)?, Some(0.5));
        assert_eq!(root.u32(7)?, Some(70_000));
        assert_eq!(root.u8s(8)?, [0, 2]);
        assert_eq!(root.u8(40)?, None);
        assert_eq!(root.u32(40)?, None);
        assert_eq!(root.tables(40)?.count(), 0);
        assert_eq!(root.u8s(40)?, []);
        Ok(())
    }

    #[test]
    fn writes_aligned_tables_and_strings() -> Result<()> {
        let buf = sample();
        let root = Table::root(&buf)?;
        assert_eq!(root.pos % 4, 0);
        let string = root.field(3)?.ok_or(DecodeError::OutOfBounds)?;
        assert_eq!(follow(&buf, string)? % 4, 0);
        assert_eq!(
            buf[follow(&buf, string)? + 4 + 4],
            0,
            "strings end in a zero byte"
        );
        Ok(())
    }

    /// Every truncation of a valid message has to decode to an error or a
    /// value, never a panic.
    #[test]
    fn truncated_messages_do_not_panic() {
        let buf = sample();
        for len in 0..buf.len() {
            let buf = &buf[..len];
            let Ok(root) = Table::root(buf) else { continue };
            let _ = root.u8(0);
            let _ = root.f32_struct::<3>(2);
            let _ = root.string(3);
            if let Ok(tables) = root.tables(4) {
                for table in tables.flatten() {
                    let _ = table.u16(0);
                }
            }
            let _ = root.union(5);
            let _ = root.u32(7);
            let _ = root.u8s(8);
        }
    }

    #[test]
    fn rejects_vector_longer_than_message() {
        let mut buf = sample();
        let root = Table::root(&buf).expect("valid sample");
        let vector =
            follow(&buf, root.field(4).expect("in bounds").expect("present")).expect("in bounds");
        buf[vector..vector + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        let root = Table::root(&buf).expect("valid root");
        assert_eq!(root.tables(4).err(), Some(DecodeError::OutOfBounds));
    }
}
