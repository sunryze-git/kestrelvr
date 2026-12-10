//! ChaCha20-Poly1305 on control frames and datagrams (protocol.md sections
//! 9.5 and 9.6).

use std::sync::Mutex;

use chacha20poly1305::aead::AeadInOut;
use chacha20poly1305::{ChaCha20Poly1305, KeyInit, Nonce, Tag};
use kestrel_proto::DecodeError;
use kestrel_proto::datagram::{Header, TAG_LEN};
use zeroize::Zeroizing;

use crate::lock;

pub(crate) type Key = Zeroizing<[u8; 32]>;

/// Datagram keys change every 2^20 datagrams.
const EPOCH_BITS: u32 = 20;

/// Counters within this distance below the highest one are checked against
/// the replay window.
const WINDOW: u64 = 4096;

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

/// Encrypts `buf[from..]` in place under `key` and appends the tag.
fn encrypt(key: &Key, nonce: &Nonce, buf: &mut Vec<u8>, from: usize) {
    let (associated, plaintext) = buf.split_at_mut(from);
    let tag = cipher(key)
        .encrypt_inout_detached(nonce, associated, plaintext.into())
        .expect("messages are far below the ChaCha20 length limit");
    buf.extend_from_slice(&tag);
}

/// Decrypts `buf[from..]`, which ends in the tag, in place and returns the
/// plaintext length, or `None` if the tag does not verify.
fn decrypt(key: &Key, nonce: &Nonce, buf: &mut [u8], from: usize) -> Option<usize> {
    let body_len = buf.len().checked_sub(from + TAG_LEN)?;
    let (associated, rest) = buf.split_at_mut(from);
    let (body, tag) = rest.split_at_mut(body_len);
    let tag = Tag::try_from(&*tag).ok()?;
    cipher(key)
        .decrypt_inout_detached(nonce, associated, body.into(), &tag)
        .ok()?;
    Some(body_len)
}

/// Noise REKEY (Noise section 4.2): the first 32 bytes of the encryption of
/// 32 zero bytes with nonce 2^64 - 1.
pub(crate) fn rekey(key: &Key) -> Key {
    let mut next = Zeroizing::new(Vec::with_capacity(32 + TAG_LEN));
    next.resize(32, 0);
    encrypt(key, &nonce(0, u64::MAX), &mut next, 0);
    Zeroizing::new(next[..32].try_into().expect("32 bytes"))
}

/// Seals the inner messages of one direction's `Sealed` frames.
#[derive(Debug)]
pub(crate) struct ControlSealer {
    key: Key,
    next: u64,
}

impl ControlSealer {
    pub(crate) fn new(key: Key) -> Self {
        Self { key, next: 0 }
    }

    /// Encrypts the inner message in `buf` and appends the tag.
    pub(crate) fn seal(&mut self, buf: &mut Vec<u8>) {
        encrypt(&self.key, &nonce(0, self.next), buf, 0);
        self.next += 1;
    }
}

/// Opens the other direction's `Sealed` frames, in order.
#[derive(Debug)]
pub(crate) struct ControlOpener {
    key: Key,
    next: u64,
}

impl ControlOpener {
    pub(crate) fn new(key: Key) -> Self {
        Self { key, next: 0 }
    }

    /// Decrypts a frame's ciphertext in place and returns the inner message,
    /// or `None` if it does not verify.
    pub(crate) fn open<'a>(&mut self, ciphertext: &'a mut [u8]) -> Option<&'a [u8]> {
        let len = decrypt(&self.key, &nonce(0, self.next), ciphertext, 0)?;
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
    epoch: u64,
    key: Key,
}

/// A counter and the key of its epoch, for one datagram.
pub(crate) struct Reserved {
    pub(crate) counter: u64,
    direction: Direction,
    key: Key,
}

/// Every counter of the connection has been used.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CountersExhausted;

impl DatagramSealer {
    pub(crate) fn new(direction: Direction, key: Key) -> Self {
        Self::with_start_counter(direction, key, 0)
    }

    pub(crate) fn with_start_counter(direction: Direction, key: Key, next: u64) -> Self {
        Self {
            direction,
            state: Mutex::new(SealerState {
                next,
                epoch: 0,
                key,
            }),
        }
    }

    /// Takes the next packet counter. Moving into a new epoch replaces the
    /// key, so the previous one is erased once the first datagram of the
    /// new epoch has its key.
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
        if epoch != state.epoch {
            state.key = rekey(&state.key);
            state.epoch = epoch;
        }
        Ok(Reserved {
            counter,
            direction: self.direction,
            key: state.key.clone(),
        })
    }
}

impl Reserved {
    /// Encrypts the body of `datagram`, which starts after the
    /// `header_len`-byte header, and appends the tag.
    pub(crate) fn seal(self, datagram: &mut Vec<u8>, header_len: usize) {
        let nonce = nonce(self.direction as u32, self.counter);
        encrypt(&self.key, &nonce, datagram, header_len);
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
#[derive(Debug)]
pub(crate) struct DatagramOpener {
    direction: Direction,
    /// Highest authenticated counter.
    highest: Option<u64>,
    /// Bit `c % WINDOW` is set if counter `c` within the window arrived.
    window: Box<[u64; (WINDOW / 64) as usize]>,
    /// Key of the epoch of `highest`.
    current: Key,
    /// Key of the epoch before, once there is one.
    previous: Option<Key>,
    failures: u64,
}

impl DatagramOpener {
    pub(crate) fn new(direction: Direction, key: Key) -> Self {
        Self {
            direction,
            highest: None,
            window: Box::new([0; (WINDOW / 64) as usize]),
            current: key,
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
        let next_key;
        let key = if epoch == current_epoch {
            &self.current
        } else if epoch == current_epoch + 1 {
            next_key = rekey(&self.current);
            &next_key
        } else if Some(epoch) == current_epoch.checked_sub(1) {
            self.previous.as_ref().ok_or(Dropped::OutOfEpoch)?
        } else {
            return Err(Dropped::OutOfEpoch);
        };
        let nonce = nonce(self.direction as u32, counter);
        let Some(body_len) = decrypt(key, &nonce, datagram, header_len) else {
            self.failures += 1;
            if self.failures >= MAX_FAILURES {
                return Err(Dropped::TooManyFailures);
            }
            return Err(Dropped::Forged);
        };
        if epoch == current_epoch + 1 {
            let next = rekey(&self.current);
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
        let slot = counter % WINDOW;
        (
            usize::try_from(slot / 64).expect("below the window size"),
            1 << (slot % 64),
        )
    }

    fn is_marked(&self, counter: u64) -> bool {
        let (word, bit) = Self::bit(counter);
        self.window[word] & bit != 0
    }

    fn mark(&mut self, counter: u64) {
        match self.highest {
            Some(highest) if counter <= highest => {}
            Some(highest) if counter - highest < WINDOW => {
                for skipped in highest + 1..counter {
                    let (word, bit) = Self::bit(skipped);
                    self.window[word] &= !bit;
                }
                self.highest = Some(counter);
            }
            _ => {
                self.window.fill(0);
                self.highest = Some(counter);
            }
        }
        let (word, bit) = Self::bit(counter);
        self.window[word] |= bit;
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
        let sealer = DatagramSealer::new(Direction::ServerToClient, key(1));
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

        let mut sealer = ControlSealer::new(rekey(&key(5)));
        sealer.next = 7;
        let mut ciphertext = b"plaintext".to_vec();
        sealer.seal(&mut ciphertext);
        assert_eq!(ciphertext, expected);
    }

    #[test]
    fn datagram_round_trip_authenticates_the_header() {
        let sealer = DatagramSealer::new(Direction::ServerToClient, key(1));
        let mut opener = DatagramOpener::new(Direction::ServerToClient, key(1));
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
        let sealer = DatagramSealer::new(Direction::ClientToServer, key(1));
        let mut opener = DatagramOpener::new(Direction::ClientToServer, key(1));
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
        let sealer = DatagramSealer::new(Direction::ServerToClient, key(1));
        let sent = datagram(sealer.reserve().unwrap(), b"x");
        let mut reflected = DatagramOpener::new(Direction::ClientToServer, key(1));
        assert_eq!(reflected.open(&mut sent.clone()), Err(Dropped::Forged));
        let mut other_connection = DatagramOpener::new(Direction::ServerToClient, key(2));
        assert_eq!(
            other_connection.open(&mut sent.clone()),
            Err(Dropped::Forged)
        );
    }

    #[test]
    fn replay_window_accepts_reordering_and_drops_repeats() {
        let sealer = DatagramSealer::new(Direction::ServerToClient, key(1));
        let mut opener = DatagramOpener::new(Direction::ServerToClient, key(1));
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
        let mut opener = DatagramOpener::new(Direction::ServerToClient, key(1));
        let last_of_0 = datagram(sealer.reserve().unwrap(), b"a");
        let very_last_of_0 = datagram(sealer.reserve().unwrap(), b"b");
        let first_of_1 = datagram(sealer.reserve().unwrap(), b"c");
        assert_eq!(lock(&sealer.state).epoch, 1);
        assert_ne!(lock(&sealer.state).key[..], key(1)[..]);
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
        let mut opener = DatagramOpener::new(Direction::ServerToClient, key(1));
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
        let mut opener = DatagramOpener::new(Direction::ServerToClient, key(1));
        let mut forged = datagram(
            DatagramSealer::new(Direction::ServerToClient, key(9))
                .reserve()
                .map(|mut reserved| {
                    reserved.counter = epoch;
                    reserved
                })
                .unwrap(),
            b"x",
        );
        assert_eq!(opener.open(&mut forged), Err(Dropped::Forged));
        let sealer = DatagramSealer::new(Direction::ServerToClient, key(1));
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
        let mut sealer = ControlSealer::new(key(3));
        let mut opener = ControlOpener::new(key(3));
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
}
