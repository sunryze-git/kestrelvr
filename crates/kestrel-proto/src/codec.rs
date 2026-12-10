//! Little-endian primitives and the TLV record format shared by control
//! messages, frame metadata, input and feedback.

use crate::error::{DecodeError, EncodeError};

/// Reads little-endian values from the front of a slice.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Reader<'a> {
    buf: &'a [u8],
}

impl<'a> Reader<'a> {
    pub(crate) fn new(buf: &'a [u8]) -> Self {
        Self { buf }
    }

    pub(crate) fn rest(&self) -> &'a [u8] {
        self.buf
    }

    pub(crate) fn bytes(&mut self, len: usize) -> Result<&'a [u8], DecodeError> {
        let (head, tail) = self
            .buf
            .split_at_checked(len)
            .ok_or(DecodeError::Truncated)?;
        self.buf = tail;
        Ok(head)
    }

    pub(crate) fn array<const N: usize>(&mut self) -> Result<[u8; N], DecodeError> {
        let (head, tail) = self.buf.split_first_chunk().ok_or(DecodeError::Truncated)?;
        self.buf = tail;
        Ok(*head)
    }

    pub(crate) fn u8(&mut self) -> Result<u8, DecodeError> {
        self.array().map(u8::from_le_bytes)
    }

    pub(crate) fn u16(&mut self) -> Result<u16, DecodeError> {
        self.array().map(u16::from_le_bytes)
    }

    pub(crate) fn u32(&mut self) -> Result<u32, DecodeError> {
        self.array().map(u32::from_le_bytes)
    }

    pub(crate) fn u64(&mut self) -> Result<u64, DecodeError> {
        self.array().map(u64::from_le_bytes)
    }

    pub(crate) fn i64(&mut self) -> Result<i64, DecodeError> {
        self.array().map(i64::from_le_bytes)
    }

    pub(crate) fn f32(&mut self) -> Result<f32, DecodeError> {
        self.array().map(f32::from_le_bytes)
    }

    pub(crate) fn f32s<const N: usize>(&mut self) -> Result<[f32; N], DecodeError> {
        let bytes = self.bytes(N * 4)?;
        let (chunks, _) = bytes.as_chunks::<4>();
        Ok(std::array::from_fn(|i| f32::from_le_bytes(chunks[i])))
    }
}

/// Appends little-endian values.
pub(crate) trait Put {
    fn put_u8(&mut self, value: u8);
    fn put_u16(&mut self, value: u16);
    fn put_u32(&mut self, value: u32);
    fn put_u64(&mut self, value: u64);
    fn put_i64(&mut self, value: i64);
    fn put_f32s(&mut self, values: &[f32]);
}

impl Put for Vec<u8> {
    fn put_u8(&mut self, value: u8) {
        self.push(value);
    }

    fn put_u16(&mut self, value: u16) {
        self.extend_from_slice(&value.to_le_bytes());
    }

    fn put_u32(&mut self, value: u32) {
        self.extend_from_slice(&value.to_le_bytes());
    }

    fn put_u64(&mut self, value: u64) {
        self.extend_from_slice(&value.to_le_bytes());
    }

    fn put_i64(&mut self, value: i64) {
        self.extend_from_slice(&value.to_le_bytes());
    }

    fn put_f32s(&mut self, values: &[f32]) {
        self.reserve(values.len() * 4);
        for value in values {
            self.extend_from_slice(&value.to_le_bytes());
        }
    }
}

/// Iterates over `tag u16, length u16, value` records. After the first
/// truncated record it yields that error once and then stops.
#[derive(Debug, Clone)]
pub(crate) struct Records<'a> {
    reader: Reader<'a>,
}

impl<'a> Records<'a> {
    pub(crate) fn new(buf: &'a [u8]) -> Self {
        Self {
            reader: Reader::new(buf),
        }
    }
}

impl<'a> Iterator for Records<'a> {
    type Item = Result<(u16, &'a [u8]), DecodeError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.reader.buf.is_empty() {
            return None;
        }
        let Some(([t0, t1, l0, l1], rest)) = self.reader.buf.split_first_chunk::<4>() else {
            self.reader.buf = &[];
            return Some(Err(DecodeError::Truncated));
        };
        let tag = u16::from_le_bytes([*t0, *t1]);
        let len = usize::from(u16::from_le_bytes([*l0, *l1]));
        let Some((value, tail)) = rest.split_at_checked(len) else {
            self.reader.buf = &[];
            return Some(Err(DecodeError::Truncated));
        };
        self.reader.buf = tail;
        Some(Ok((tag, value)))
    }
}

/// Validates that `body` is a complete sequence of TLV records without indexing
/// any fields.
pub(crate) fn validate_records(body: &[u8]) -> Result<(), DecodeError> {
    for record in Records::new(body) {
        record?;
    }
    Ok(())
}

/// Appends one record whose value is written by `write_value`.
pub(crate) fn put_record(
    out: &mut Vec<u8>,
    tag: u16,
    write_value: impl FnOnce(&mut Vec<u8>),
) -> Result<(), EncodeError> {
    let start = out.len();
    out.put_u16(tag);
    out.put_u16(0);
    write_value(out);
    let len = out.len() - start - 4;
    let Ok(len16) = u16::try_from(len) else {
        out.truncate(start);
        return Err(EncodeError::RecordTooLong { len });
    };
    out[start + 2..start + 4].copy_from_slice(&len16.to_le_bytes());
    Ok(())
}

/// Maps known records with `decode`, skips unknown tags and stops after the
/// first error.
pub(crate) fn decode_known<'a, T: 'a>(
    body: &'a [u8],
    decode: impl Fn(u16, &'a [u8]) -> Option<Result<T, DecodeError>> + 'a,
) -> impl Iterator<Item = Result<T, DecodeError>> + 'a {
    let mut failed = false;
    Records::new(body)
        .filter_map(move |record| match record {
            Ok((tag, value)) => decode(tag, value),
            Err(error) => Some(Err(error)),
        })
        .take_while(move |result| {
            let take = !failed;
            failed |= result.is_err();
            take
        })
}

/// A value stored in one record of a field set.
pub(crate) trait FieldValue: Sized {
    fn decode(value: &[u8]) -> Result<Self, DecodeError>;
    fn encode(&self, out: &mut Vec<u8>);
}

/// Splits a field value of exactly `N` bytes.
pub(crate) fn exact<const N: usize>(value: &[u8]) -> Result<[u8; N], DecodeError> {
    value.try_into().map_err(|_| DecodeError::Length {
        expected: N,
        actual: value.len(),
    })
}

macro_rules! int_field {
    ($($ty:ty),*) => {$(
        impl FieldValue for $ty {
            fn decode(value: &[u8]) -> Result<Self, DecodeError> {
                exact(value).map(<$ty>::from_le_bytes)
            }

            fn encode(&self, out: &mut Vec<u8>) {
                out.extend_from_slice(&self.to_le_bytes());
            }
        }
    )*};
}

int_field!(u8, u16, u32, u64, i64);

impl FieldValue for bool {
    fn decode(value: &[u8]) -> Result<Self, DecodeError> {
        match u8::decode(value)? {
            0 => Ok(false),
            1 => Ok(true),
            other => Err(DecodeError::InvalidValue {
                what: "boolean",
                value: other.into(),
            }),
        }
    }

    fn encode(&self, out: &mut Vec<u8>) {
        out.put_u8((*self).into());
    }
}

impl FieldValue for String {
    fn decode(value: &[u8]) -> Result<Self, DecodeError> {
        str::from_utf8(value)
            .map(str::to_owned)
            .map_err(|_| DecodeError::InvalidUtf8)
    }

    fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(self.as_bytes());
    }
}

impl FieldValue for Vec<u8> {
    fn decode(value: &[u8]) -> Result<Self, DecodeError> {
        Ok(value.to_vec())
    }

    fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(self);
    }
}

/// Packed array of `u32`.
impl FieldValue for Vec<u32> {
    fn decode(value: &[u8]) -> Result<Self, DecodeError> {
        let (chunks, rest) = value.as_chunks::<4>();
        if !rest.is_empty() {
            return Err(DecodeError::Length {
                expected: value.len() - rest.len(),
                actual: value.len(),
            });
        }
        Ok(chunks.iter().copied().map(u32::from_le_bytes).collect())
    }

    fn encode(&self, out: &mut Vec<u8>) {
        for value in self {
            out.put_u32(*value);
        }
    }
}

/// Writes a set of fields, each tag at most once.
#[derive(Debug)]
pub(crate) struct FieldWriter<'a> {
    out: &'a mut Vec<u8>,
}

impl<'a> FieldWriter<'a> {
    pub(crate) fn new(out: &'a mut Vec<u8>) -> Self {
        Self { out }
    }

    pub(crate) fn put<T: FieldValue>(&mut self, tag: u16, value: &T) -> Result<(), EncodeError> {
        put_record(self.out, tag, |out| value.encode(out))
    }

    pub(crate) fn put_opt<T: FieldValue>(
        &mut self,
        tag: u16,
        value: Option<&T>,
    ) -> Result<(), EncodeError> {
        value.map_or(Ok(()), |value| self.put(tag, value))
    }
}

/// Reads a set of fields in a single pass. Unknown tags are ignored; a known
/// tag that appears twice is an error.
///
/// Tags below `N` (at most 32) are indexed directly on the stack for O(1)
/// lookup without heap allocation. Higher tags fall back to scanning `body`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FieldReader<'a, const N: usize = 16> {
    values: [&'a [u8]; N],
    seen: u32,
    duplicate: u32,
    body: &'a [u8],
    has_overflow: bool,
}

impl<'a, const N: usize> FieldReader<'a, N> {
    pub(crate) fn new(body: &'a [u8]) -> Result<Self, DecodeError> {
        const { assert!(N <= 32, "FieldReader bitmask holds at most 32 tags") };
        let mut values = [&[][..]; N];
        let mut seen = 0u32;
        let mut duplicate = 0u32;
        let mut has_overflow = false;
        for record in Records::new(body) {
            let (tag, value) = record?;
            let idx = usize::from(tag);
            if idx < N {
                let bit = 1u32 << idx;
                if seen & bit != 0 {
                    duplicate |= bit;
                } else {
                    seen |= bit;
                    values[idx] = value;
                }
            } else {
                has_overflow = true;
            }
        }
        Ok(Self {
            values,
            seen,
            duplicate,
            body,
            has_overflow,
        })
    }

    fn find(&self, tag: u16) -> Result<Option<&'a [u8]>, DecodeError> {
        let idx = usize::from(tag);
        if idx < N {
            let bit = 1u32 << idx;
            if self.duplicate & bit != 0 {
                return Err(DecodeError::DuplicateField(tag));
            }
            if self.seen & bit != 0 {
                return Ok(Some(self.values[idx]));
            }
            return Ok(None);
        }
        if !self.has_overflow {
            return Ok(None);
        }
        let mut first = None;
        for record in Records::new(self.body) {
            let (found, value) = record?;
            if found == tag {
                if first.is_some() {
                    return Err(DecodeError::DuplicateField(tag));
                }
                first = Some(value);
            }
        }
        Ok(first)
    }

    pub(crate) fn optional<T: FieldValue>(&self, tag: u16) -> Result<Option<T>, DecodeError> {
        self.find(tag)?.map(T::decode).transpose()
    }

    pub(crate) fn required<T: FieldValue>(&self, tag: u16) -> Result<T, DecodeError> {
        self.optional(tag)?.ok_or(DecodeError::MissingField(tag))
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn record_layout() {
        let mut out = Vec::new();
        put_record(&mut out, 0x0102, |out| out.extend_from_slice(&[9, 8, 7])).unwrap();
        assert_eq!(out, [0x02, 0x01, 3, 0, 9, 8, 7]);
    }

    #[test]
    fn oversized_record_is_rejected_and_rolled_back() {
        let mut out = vec![1, 2];
        let result = put_record(&mut out, 1, |out| out.resize(out.len() + 70_000, 0));
        assert_eq!(result, Err(EncodeError::RecordTooLong { len: 70_000 }));
        assert_eq!(out, [1, 2]);
    }

    #[test]
    fn duplicate_known_field_is_rejected() {
        let mut body = Vec::new();
        let mut writer = FieldWriter::new(&mut body);
        writer.put(1, &5u8).unwrap();
        writer.put(1, &6u8).unwrap();
        let reader = FieldReader::<16>::new(&body).unwrap();
        assert_eq!(
            reader.required::<u8>(1),
            Err(DecodeError::DuplicateField(1))
        );
    }

    #[test]
    fn duplicate_unknown_fields_are_ignored_and_high_tags_work() {
        let mut body = Vec::new();
        let mut writer = FieldWriter::new(&mut body);
        writer.put(9, &1u8).unwrap();
        writer.put(9, &2u8).unwrap();
        writer.put(200, &3u8).unwrap();
        writer.put(200, &4u8).unwrap();
        writer.put(1, &42u8).unwrap();
        writer.put(100, &77u8).unwrap();
        let reader = FieldReader::<16>::new(&body).unwrap();
        assert_eq!(reader.required::<u8>(1), Ok(42));
        assert_eq!(reader.required::<u8>(100), Ok(77));
        assert_eq!(
            reader.optional::<u8>(200),
            Err(DecodeError::DuplicateField(200))
        );
        assert_eq!(reader.optional::<u8>(150), Ok(None));
    }

    #[test]
    fn wrong_scalar_length_is_rejected() {
        let mut body = Vec::new();
        FieldWriter::new(&mut body).put(1, &5u8).unwrap();
        let reader = FieldReader::<16>::new(&body).unwrap();
        assert_eq!(
            reader.required::<u16>(1),
            Err(DecodeError::Length {
                expected: 2,
                actual: 1
            })
        );
    }

    proptest! {
        #[test]
        fn records_never_panic(bytes in proptest::collection::vec(any::<u8>(), 0..64)) {
            for record in Records::new(&bytes) {
                let _ = record;
            }
        }

        #[test]
        fn records_round_trip(
            records in proptest::collection::vec(
                (any::<u16>(), proptest::collection::vec(any::<u8>(), 0..32)),
                0..8,
            )
        ) {
            let mut out = Vec::new();
            for (tag, value) in &records {
                put_record(&mut out, *tag, |out| out.extend_from_slice(value)).unwrap();
            }
            let decoded: Vec<_> = Records::new(&out)
                .map(|record| record.map(|(tag, value)| (tag, value.to_vec())))
                .collect::<Result<_, _>>()
                .unwrap();
            prop_assert_eq!(decoded, records);
        }

        #[test]
        fn truncated_records_end_in_one_error(
            value in proptest::collection::vec(any::<u8>(), 1..32),
            cut in 1usize..36,
        ) {
            let mut out = Vec::new();
            put_record(&mut out, 7, |out| out.extend_from_slice(&value)).unwrap();
            let cut = cut.min(out.len() - 1);
            let results: Vec<_> = Records::new(&out[..cut]).collect();
            prop_assert_eq!(results, vec![Err(DecodeError::Truncated)]);
        }
    }
}
