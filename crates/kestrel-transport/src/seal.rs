//! ChaCha20-Poly1305 on control frames and datagrams (protocol.md sections
//! 9.5 and 9.6).

use std::fmt;
use std::sync::{Arc, Mutex};

use chacha20poly1305::aead::AeadInOut;
use chacha20poly1305::{ChaCha20Poly1305, KeyInit, Nonce, Tag};
use kestrel_proto::DecodeError;
use kestrel_proto::datagram::{Header, TAG_LEN};
use zeroize::Zeroizing;

use crate::lock;
use crate::loss::clear_window_range;

pub(crate) type Key = Zeroizing<[u8; 32]>;

/// Datagram keys change every 2^20 datagrams.
const EPOCH_BITS: u32 = 20;

/// Counters within this distance below the highest one are checked against
/// the replay window.
const WINDOW: u64 = 4096;
const WORD_MASK: usize = 63;

/// After this many failed decryptions on one connection the receiver gives
/// up on it.
const MAX_FAILURES: u64 = 1 << 36;

fn cipher(key: &Key) -> ChaCha20Poly1305 {
    ChaCha20Poly1305::new(&(**key).into())
}

/// Four bytes of `prefix`, then `counter`, both little-endian.
fn nonce(prefix: u32, counter: u64) -> Nonce {
    let mut nonce = Nonce::default();
    nonce[..4].copy_from_slice(&prefix.to_le_bytes());
    nonce[4..].copy_from_slice(&counter.to_le_bytes());
    nonce
}

/// Encrypts `buf[from..]` in place under `cipher` and appends the tag.
fn encrypt(cipher: &ChaCha20Poly1305, nonce: &Nonce, buf: &mut Vec<u8>, from: usize) {
    encrypt_at(cipher, nonce, buf, 0, from);
}

/// Encrypts `buf[offset + header_len..]` in place with associated data
/// `buf[offset..offset + header_len]` and appends the tag.
fn encrypt_at(
    cipher: &ChaCha20Poly1305,
    nonce: &Nonce,
    buf: &mut Vec<u8>,
    offset: usize,
    header_len: usize,
) {
    let slice = &mut buf[offset..];
    let (associated, plaintext) = slice.split_at_mut(header_len);
    let tag = cipher
        .encrypt_inout_detached(nonce, associated, plaintext.into())
        .expect("messages are far below the ChaCha20 length limit");
    buf.extend_from_slice(&tag);
}

/// Decrypts `buf[from..]`, which ends in the tag, in place and returns the
/// plaintext length, or `None` if the tag does not verify.
fn decrypt(cipher: &ChaCha20Poly1305, nonce: &Nonce, buf: &mut [u8], from: usize) -> Option<usize> {
    let body_len = buf.len().checked_sub(from + TAG_LEN)?;
    let (associated, rest) = buf.split_at_mut(from);
    let (body, tag) = rest.split_at_mut(body_len);
    let tag = Tag::try_from(&*tag).ok()?;
    cipher
        .decrypt_inout_detached(nonce, associated, body.into(), &tag)
        .ok()?;
    Some(body_len)
}

/// Noise REKEY (Noise section 4.2): the first 32 bytes of the encryption of
/// 32 zero bytes with nonce 2^64 - 1.
fn rekey_cipher(cipher: &ChaCha20Poly1305) -> Key {
    let mut next = Zeroizing::new([0u8; 32]);
    let _tag = cipher
        .encrypt_inout_detached(&nonce(0, u64::MAX), &[], next.as_mut_slice().into())
        .expect("32 bytes is far below the ChaCha20 length limit");
    next
}

#[cfg(test)]
pub(crate) fn rekey(key: &Key) -> Key {
    rekey_cipher(&cipher(key))
}

/// Seals the inner messages of one direction's `Sealed` frames.
pub(crate) struct ControlSealer {
    cipher: ChaCha20Poly1305,
    next: u64,
}

impl fmt::Debug for ControlSealer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ControlSealer")
            .field("next", &self.next)
            .finish_non_exhaustive()
    }
}

impl ControlSealer {
    pub(crate) fn new(key: &Key) -> Self {
        Self {
            cipher: cipher(key),
            next: 0,
        }
    }

    /// Encrypts the inner message in `buf` and appends the tag.
    pub(crate) fn seal(&mut self, buf: &mut Vec<u8>) {
        encrypt(&self.cipher, &nonce(0, self.next), buf, 0);
        self.next += 1;
    }
}

/// Opens the other direction's `Sealed` frames, in order.
pub(crate) struct ControlOpener {
    cipher: ChaCha20Poly1305,
    next: u64,
}

impl fmt::Debug for ControlOpener {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ControlOpener")
            .field("next", &self.next)
            .finish_non_exhaustive()
    }
}

impl ControlOpener {
    pub(crate) fn new(key: &Key) -> Self {
        Self {
            cipher: cipher(key),
            next: 0,
        }
    }

    /// Decrypts a frame's ciphertext in place and returns the inner message,
    /// or `None` if it does not verify.
    pub(crate) fn open<'a>(&mut self, ciphertext: &'a mut [u8]) -> Option<&'a [u8]> {
        let len = decrypt(&self.cipher, &nonce(0, self.next), ciphertext, 0)?;
        self.next += 1;
        Some(&ciphertext[..len])
    }
}

/// The direction field of the datagram nonce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Direction {
    ClientToServer = 0,
    ServerToClient = 1,
}

/// Cached AEAD cipher for one datagram epoch. Dropped (and zeroized by
/// `chacha20poly1305`'s `zeroize` feature) once the epoch rolls over and all
/// reserved sends in that epoch finish.
struct EpochCipher {
    epoch: u64,
    cipher: ChaCha20Poly1305,
}

impl fmt::Debug for EpochCipher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EpochCipher")
            .field("epoch", &self.epoch)
            .finish_non_exhaustive()
    }
}

/// The packet counter and datagram keys of one sender on one connection.
/// Several threads may send at once.
#[derive(Debug)]
pub(crate) struct DatagramSealer {
    direction: Direction,
    state: Mutex<SealerState>,
}

#[derive(Debug)]
struct SealerState {
    next: u64,
    current: Arc<EpochCipher>,
}

/// A counter and the cipher of its epoch, for one datagram.
pub(crate) struct Reserved {
    pub(crate) counter: u64,
    direction: Direction,
    epoch: Arc<EpochCipher>,
}

/// A contiguous range of reserved counters and their epoch cipher(s),
/// acquired under a single mutex lock.
pub(crate) struct ReservedBatch {
    next: u64,
    remaining: usize,
    first_remaining: usize,
    direction: Direction,
    first: Option<Arc<EpochCipher>>,
    second: Option<Arc<EpochCipher>>,
}

/// One counter slot borrowed from a [`ReservedBatch`].
pub(crate) struct ReservedSlot<'a> {
    pub(crate) counter: u64,
    direction: Direction,
    cipher: &'a ChaCha20Poly1305,
}

/// Every counter of the connection has been used.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CountersExhausted;

impl DatagramSealer {
    pub(crate) fn new(direction: Direction, key: &Key) -> Self {
        Self::with_start_counter(direction, key, 0)
    }

    pub(crate) fn with_start_counter(direction: Direction, key: &Key, next: u64) -> Self {
        Self {
            direction,
            state: Mutex::new(SealerState {
                next,
                current: Arc::new(EpochCipher {
                    epoch: 0,
                    cipher: cipher(key),
                }),
            }),
        }
    }

    /// Takes the next packet counter. Moving into a new epoch replaces the
    /// key, so the previous one is erased once the last in-flight datagram
    /// of the old epoch finishes sealing.
    pub(crate) fn reserve(&self) -> Result<Reserved, CountersExhausted> {
        let mut state = lock(&self.state);
        let counter = state.next;
        // Counter 2^64 - 1 is never sent (protocol.md section 5.1).
        state.next = counter.checked_add(1).ok_or(CountersExhausted)?;
        if state.next == u64::MAX {
            state.next = counter;
            return Err(CountersExhausted);
        }
        let epoch = counter >> EPOCH_BITS;
        if epoch != state.current.epoch {
            let next_key = rekey_cipher(&state.current.cipher);
            state.current = Arc::new(EpochCipher {
                epoch,
                cipher: cipher(&next_key),
            });
        }
        Ok(Reserved {
            counter,
            direction: self.direction,
            epoch: Arc::clone(&state.current),
        })
    }

    /// Reserves `count` contiguous packet counters under a single lock,
    /// handling an epoch rollover within the batch. `count` must fit in a
    /// single epoch (`<= 2^20`).
    pub(crate) fn reserve_batch(&self, count: usize) -> Result<ReservedBatch, CountersExhausted> {
        if count == 0 {
            return Ok(ReservedBatch {
                next: 0,
                remaining: 0,
                first_remaining: 0,
                direction: self.direction,
                first: None,
                second: None,
            });
        }
        let count_u64 = u64::try_from(count).map_err(|_| CountersExhausted)?;
        debug_assert!(count_u64 <= (1u64 << EPOCH_BITS));
        let mut state = lock(&self.state);
        let start = state.next;
        // Counter 2^64 - 1 is never sent (protocol.md section 5.1), so the
        // next counter after the batch must be at most u64::MAX - 1.
        let end = start.checked_add(count_u64).ok_or(CountersExhausted)?;
        if end == u64::MAX {
            return Err(CountersExhausted);
        }
        state.next = end;
        let start_epoch = start >> EPOCH_BITS;
        let last_epoch = (end - 1) >> EPOCH_BITS;
        if start_epoch != state.current.epoch {
            let next_key = rekey_cipher(&state.current.cipher);
            state.current = Arc::new(EpochCipher {
                epoch: start_epoch,
                cipher: cipher(&next_key),
            });
        }
        let first = Arc::clone(&state.current);
        let (first_remaining, second) = if last_epoch == start_epoch {
            (count, None)
        } else {
            let boundary = last_epoch << EPOCH_BITS;
            let in_first = usize::try_from(boundary - start).expect("within count");
            let next_key = rekey_cipher(&state.current.cipher);
            state.current = Arc::new(EpochCipher {
                epoch: last_epoch,
                cipher: cipher(&next_key),
            });
            (in_first, Some(Arc::clone(&state.current)))
        };
        Ok(ReservedBatch {
            next: start,
            remaining: count,
            first_remaining,
            direction: self.direction,
            first: Some(first),
            second,
        })
    }
}

impl Reserved {
    /// Encrypts the body of `datagram`, which starts after the
    /// `header_len`-byte header, and appends the tag.
    pub(crate) fn seal(self, datagram: &mut Vec<u8>, header_len: usize) {
        let nonce = nonce(self.direction as u32, self.counter);
        encrypt(&self.epoch.cipher, &nonce, datagram, header_len);
    }
}

impl ReservedBatch {
    /// Returns the next counter and borrowed epoch cipher in the batch.
    pub(crate) fn next_slot(&mut self) -> Option<ReservedSlot<'_>> {
        if self.remaining == 0 {
            return None;
        }
        let counter = self.next;
        self.next += 1;
        self.remaining -= 1;
        let cipher = if self.first_remaining > 0 {
            self.first_remaining -= 1;
            &self.first.as_ref().expect("present while remaining").cipher
        } else {
            &self
                .second
                .as_ref()
                .expect("present after epoch boundary")
                .cipher
        };
        Some(ReservedSlot {
            counter,
            direction: self.direction,
            cipher,
        })
    }
}

impl ReservedSlot<'_> {
    /// Encrypts the body of `datagram`, which starts after the
    /// `header_len`-byte header, and appends the tag.
    pub(crate) fn seal(self, datagram: &mut Vec<u8>, header_len: usize) {
        let nonce = nonce(self.direction as u32, self.counter);
        encrypt(self.cipher, &nonce, datagram, header_len);
    }

    /// Encrypts a datagram appended at `offset` in `buf`, authenticating
    /// `buf[offset..offset + header_len]` and appending the tag.
    pub(crate) fn seal_at(self, buf: &mut Vec<u8>, offset: usize, header_len: usize) {
        let nonce = nonce(self.direction as u32, self.counter);
        encrypt_at(self.cipher, &nonce, buf, offset, header_len);
    }
}

/// Why a datagram was dropped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Dropped {
    Malformed(DecodeError),
    /// Already received, or too far behind the newest datagram.
    Replayed,
    /// Its epoch is not within one of the newest datagram's.
    OutOfEpoch,
    /// The tag does not verify.
    Forged,
    /// Too many datagrams failed to decrypt; the connection must close.
    TooManyFailures,
}

/// The receiver of one direction's datagrams on one connection: replay
/// window and epoch keys (protocol.md section 9.6).
pub(crate) struct DatagramOpener {
    direction: Direction,
    /// Highest authenticated counter.
    highest: Option<u64>,
    /// Bit `c % WINDOW` is set if counter `c` within the window arrived.
    window: Box<[u64; (WINDOW / 64) as usize]>,
    /// Cipher of the epoch of `highest`.
    current: ChaCha20Poly1305,
    /// Cipher of the epoch before, once there is one.
    previous: Option<ChaCha20Poly1305>,
    failures: u64,
}

impl fmt::Debug for DatagramOpener {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DatagramOpener")
            .field("direction", &self.direction)
            .field("highest", &self.highest)
            .field("failures", &self.failures)
            .finish_non_exhaustive()
    }
}

impl DatagramOpener {
    pub(crate) fn new(direction: Direction, key: &Key) -> Self {
        Self {
            direction,
            highest: None,
            window: Box::new([0; (WINDOW / 64) as usize]),
            current: cipher(key),
            previous: None,
            failures: 0,
        }
    }

    /// Checks and decrypts `datagram` in place. Returns its header and
    /// body.
    pub(crate) fn open<'a>(
        &mut self,
        datagram: &'a mut [u8],
    ) -> Result<(Header, &'a [u8]), Dropped> {
        let (header, header_len) = Header::decode(datagram).map_err(Dropped::Malformed)?;
        let counter = header.counter();
        if self.is_replay(counter) {
            return Err(Dropped::Replayed);
        }
        let current_epoch = self.highest.map_or(0, |highest| highest >> EPOCH_BITS);
        let epoch = counter >> EPOCH_BITS;
        let mut next_cipher = None;
        let active = if epoch == current_epoch {
            &self.current
        } else if epoch == current_epoch + 1 {
            let next_key = rekey_cipher(&self.current);
            next_cipher.insert(cipher(&next_key))
        } else if Some(epoch) == current_epoch.checked_sub(1) {
            self.previous.as_ref().ok_or(Dropped::OutOfEpoch)?
        } else {
            return Err(Dropped::OutOfEpoch);
        };
        let nonce = nonce(self.direction as u32, counter);
        let Some(body_len) = decrypt(active, &nonce, datagram, header_len) else {
            self.failures += 1;
            if self.failures >= MAX_FAILURES {
                return Err(Dropped::TooManyFailures);
            }
            return Err(Dropped::Forged);
        };
        if let Some(next) = next_cipher {
            self.previous = Some(std::mem::replace(&mut self.current, next));
        }
        self.mark(counter);
        Ok((header, &datagram[header_len..header_len + body_len]))
    }

    fn is_replay(&self, counter: u64) -> bool {
        let Some(highest) = self.highest else {
            return false;
        };
        if counter > highest {
            return false;
        }
        highest - counter >= WINDOW || self.is_marked(counter)
    }

    fn bit(counter: u64) -> (usize, u64) {
        #[allow(clippy::cast_possible_truncation)]
        let word = ((counter >> 6) as usize) & WORD_MASK;
        (word, 1u64 << (counter & 63))
    }

    fn is_marked(&self, counter: u64) -> bool {
        let (word, bit) = Self::bit(counter);
        self.window[word] & bit != 0
    }

    fn mark(&mut self, counter: u64) {
        match self.highest {
            Some(highest) if counter > highest => {
                let gap = counter - highest;
                if gap > 1 {
                    self.clear_gap(highest, counter, gap);
                }
                self.highest = Some(counter);
            }
            Some(_) => {}
            None => {
                self.highest = Some(counter);
            }
        }
        let (word, bit) = Self::bit(counter);
        self.window[word] |= bit;
    }

    #[cold]
    fn clear_gap(&mut self, highest: u64, counter: u64, gap: u64) {
        if gap >= WINDOW {
            self.window.fill(0);
        } else {
            clear_window_range(&mut self.window, highest + 1, counter);
        }
    }
}

#[cfg(test)]
mod tests {
    use kestrel_proto::datagram::{PacketHeader, StreamId};

    use super::*;

    fn key(byte: u8) -> Key {
        Zeroizing::new([byte; 32])
    }

    fn datagram(reserved: Reserved, body: &[u8]) -> Vec<u8> {
        let mut datagram = Vec::new();
        PacketHeader {
            stream: StreamId::INPUT,
            counter: reserved.counter,
        }
        .encode(&mut datagram);
        datagram.extend_from_slice(body);
        reserved.seal(&mut datagram, usize::from(PacketHeader::LEN));
        datagram
    }

    fn sealer_at(counter: u64) -> DatagramSealer {
        let sealer = DatagramSealer::new(Direction::ServerToClient, &key(1));
        lock(&sealer.state).next = counter;
        sealer
    }

    #[test]
    fn rekey_and_control_nonces_match_snow() {
        use snow::params::CipherChoice;
        use snow::resolvers::{CryptoResolver, DefaultResolver};

        let mut noise = DefaultResolver
            .resolve_cipher(&CipherChoice::ChaChaPoly)
            .unwrap();
        noise.set(&key(5));
        noise.rekey();
        let mut expected = [0; 9 + TAG_LEN];
        noise.encrypt(7, b"", b"plaintext", &mut expected);

        let mut sealer = ControlSealer::new(&rekey(&key(5)));
        sealer.next = 7;
        let mut ciphertext = b"plaintext".to_vec();
        sealer.seal(&mut ciphertext);
        assert_eq!(ciphertext, expected);
    }

    #[test]
    fn datagram_round_trip_authenticates_the_header() {
        let sealer = DatagramSealer::new(Direction::ServerToClient, &key(1));
        let mut opener = DatagramOpener::new(Direction::ServerToClient, &key(1));
        let mut sent = datagram(sealer.reserve().unwrap(), b"pose");
        assert_eq!(sent.len(), 11 + 4 + TAG_LEN);
        let (header, body) = opener
            .open(&mut sent.clone())
            .map(|(h, b)| (h, b.to_vec()))
            .unwrap();
        assert_eq!(header.counter(), 0);
        assert_eq!(body, b"pose");
        let mut next = datagram(sealer.reserve().unwrap(), b"pose");
        next[2] = StreamId::FEEDBACK.0;
        assert_eq!(opener.open(&mut next), Err(Dropped::Forged));
        sent[11] ^= 1;
        assert_eq!(opener.open(&mut sent), Err(Dropped::Replayed));
    }

    #[test]
    fn tampered_body_or_tag_is_dropped() {
        let sealer = DatagramSealer::new(Direction::ClientToServer, &key(1));
        let mut opener = DatagramOpener::new(Direction::ClientToServer, &key(1));
        for flip in [11, 14, 11 + 4 + TAG_LEN - 1] {
            let mut sent = datagram(sealer.reserve().unwrap(), b"body");
            sent[flip] ^= 0x80;
            assert_eq!(opener.open(&mut sent), Err(Dropped::Forged));
        }
        let mut good = datagram(sealer.reserve().unwrap(), b"body");
        assert!(opener.open(&mut good).is_ok());
    }

    #[test]
    fn wrong_direction_or_key_is_dropped() {
        let sealer = DatagramSealer::new(Direction::ServerToClient, &key(1));
        let sent = datagram(sealer.reserve().unwrap(), b"x");
        let mut reflected = DatagramOpener::new(Direction::ClientToServer, &key(1));
        assert_eq!(reflected.open(&mut sent.clone()), Err(Dropped::Forged));
        let mut other_connection = DatagramOpener::new(Direction::ServerToClient, &key(2));
        assert_eq!(
            other_connection.open(&mut sent.clone()),
            Err(Dropped::Forged)
        );
    }

    #[test]
    fn replay_window_accepts_reordering_and_drops_repeats() {
        let sealer = DatagramSealer::new(Direction::ServerToClient, &key(1));
        let mut opener = DatagramOpener::new(Direction::ServerToClient, &key(1));
        let sent: Vec<_> = (0..5000)
            .map(|_| datagram(sealer.reserve().unwrap(), b"x"))
            .collect();
        let mut open = |index: usize| opener.open(&mut sent[index].clone()).map(|_| ());
        assert_eq!(open(10), Ok(()));
        assert_eq!(open(3), Ok(()), "older but within the window");
        assert_eq!(open(3), Err(Dropped::Replayed));
        assert_eq!(open(10), Err(Dropped::Replayed));
        assert_eq!(open(4200), Ok(()));
        assert_eq!(open(104), Err(Dropped::Replayed), "4096 behind the newest");
        assert_eq!(open(105), Ok(()), "4095 behind the newest");
        assert_eq!(open(4199), Ok(()));
        assert_eq!(open(4199), Err(Dropped::Replayed));
        assert_eq!(open(4999), Ok(()));
        assert_eq!(
            open(4200),
            Err(Dropped::Replayed),
            "marks survive a window move"
        );
    }

    #[test]
    fn keys_move_with_the_epoch() {
        let epoch = 1u64 << EPOCH_BITS;
        let sealer = sealer_at(epoch - 2);
        let mut opener = DatagramOpener::new(Direction::ServerToClient, &key(1));
        let last_of_0 = datagram(sealer.reserve().unwrap(), b"a");
        let very_last_of_0 = datagram(sealer.reserve().unwrap(), b"b");
        let first_of_1 = datagram(sealer.reserve().unwrap(), b"c");
        assert_eq!(lock(&sealer.state).current.epoch, 1);
        // Epoch 0 is the opener's epoch until a datagram of epoch 1 arrives.
        assert!(opener.open(&mut last_of_0.clone()).is_ok());
        assert!(opener.open(&mut first_of_1.clone()).is_ok());
        assert!(
            opener.open(&mut very_last_of_0.clone()).is_ok(),
            "the previous epoch's key is kept"
        );
        // Epoch 3 is two ahead of epoch 1.
        let far = sealer_at(3 * epoch);
        let mut ahead = datagram(far.reserve().unwrap(), b"d");
        assert_eq!(opener.open(&mut ahead), Err(Dropped::OutOfEpoch));
    }

    #[test]
    fn a_whole_lost_epoch_is_skipped_once() {
        let epoch = 1u64 << EPOCH_BITS;
        let mut opener = DatagramOpener::new(Direction::ServerToClient, &key(1));
        let sealer = sealer_at(epoch + 5);
        let mut sent = datagram(sealer.reserve().unwrap(), b"x");
        assert!(
            opener.open(&mut sent).is_ok(),
            "epoch 1 before any of epoch 0"
        );
    }

    #[test]
    fn forged_next_epoch_does_not_move_keys() {
        let epoch = 1u64 << EPOCH_BITS;
        let mut opener = DatagramOpener::new(Direction::ServerToClient, &key(1));
        let mut forged = datagram(
            DatagramSealer::new(Direction::ServerToClient, &key(9))
                .reserve()
                .map(|mut reserved| {
                    reserved.counter = epoch;
                    reserved
                })
                .unwrap(),
            b"x",
        );
        assert_eq!(opener.open(&mut forged), Err(Dropped::Forged));
        let sealer = DatagramSealer::new(Direction::ServerToClient, &key(1));
        assert!(
            opener
                .open(&mut datagram(sealer.reserve().unwrap(), b"y"))
                .is_ok()
        );
    }

    #[test]
    fn the_last_counter_is_never_used() {
        let sealer = sealer_at(u64::MAX - 1);
        assert!(sealer.reserve().is_err());
        let sealer = sealer_at(u64::MAX - 2);
        assert_eq!(sealer.reserve().unwrap().counter, u64::MAX - 2);
        assert!(sealer.reserve().is_err());
    }

    #[test]
    fn control_frames_need_the_right_order() {
        let mut sealer = ControlSealer::new(&key(3));
        let mut opener = ControlOpener::new(&key(3));
        let mut frames: Vec<Vec<u8>> = (0..3)
            .map(|n| {
                let mut buf = vec![n; 10];
                sealer.seal(&mut buf);
                buf
            })
            .collect();
        assert_eq!(opener.open(&mut frames[0]), Some(&[0; 10][..]));
        assert_eq!(
            opener.open(&mut frames[2].clone()),
            None,
            "frame 1 was skipped"
        );
        assert_eq!(opener.open(&mut frames[1]), Some(&[1; 10][..]));
        assert_eq!(opener.open(&mut frames[0].clone()), None, "replayed");
    }

    #[test]
    fn reserve_batch_straddles_epoch_boundary_and_respects_counter_limit() {
        let epoch = 1u64 << EPOCH_BITS;
        let sealer = sealer_at(epoch - 5);
        let mut opener = DatagramOpener::new(Direction::ServerToClient, &key(1));
        let mut batch = sealer.reserve_batch(12).unwrap();
        let mut sent = Vec::new();
        for i in 0..12u8 {
            let slot = batch.next_slot().unwrap();
            let mut buf = Vec::new();
            PacketHeader {
                stream: StreamId::INPUT,
                counter: slot.counter,
            }
            .encode(&mut buf);
            buf.push(i);
            slot.seal(&mut buf, usize::from(PacketHeader::LEN));
            sent.push(buf);
        }
        assert!(batch.next_slot().is_none());
        assert_eq!(lock(&sealer.state).current.epoch, 1);
        for (i, mut pkt) in sent.into_iter().enumerate() {
            let (header, body) = opener.open(&mut pkt).unwrap();
            assert_eq!(header.counter(), epoch - 5 + i as u64);
            assert_eq!(body, &[u8::try_from(i).unwrap()]);
        }

        let empty = sealer.reserve_batch(0).unwrap();
        assert_eq!(empty.remaining, 0);

        let near_end = sealer_at(u64::MAX - 3);
        assert!(near_end.reserve_batch(3).is_err());
        let mut ok_end = near_end.reserve_batch(2).unwrap();
        assert_eq!(ok_end.next_slot().unwrap().counter, u64::MAX - 3);
        assert_eq!(ok_end.next_slot().unwrap().counter, u64::MAX - 2);
        assert!(ok_end.next_slot().is_none());
        assert!(near_end.reserve_batch(1).is_err());
    }
}
