//! Packets waiting for their turn, in slots allocated up front so that
//! storing and taking one never allocates.

/// Largest Opus packet.
pub(crate) const MAX_PACKET: usize = 1275;

/// Slots: more than twice the distance in which packets belong to one
/// stream, so those never share a slot.
const SLOTS: usize = 512;

#[derive(Debug)]
pub(crate) struct Stored {
    pub(crate) timestamp: u32,
    pub(crate) opus: Vec<u8>,
}

#[derive(Debug)]
struct Slot {
    sequence: Option<u64>,
    stored: Stored,
}

/// Packets by sequence number, extended past 32 bits.
#[derive(Debug)]
pub(crate) struct PacketStore {
    slots: Box<[Slot]>,
}

/// What [`PacketStore::insert`] did.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Inserted {
    Stored,
    /// Stored over a packet more than [`SLOTS`] older.
    Replaced,
    /// The packet is already there, or too old for its slot, or too big.
    Rejected,
}

impl PacketStore {
    pub(crate) fn new() -> Self {
        Self {
            slots: (0..SLOTS)
                .map(|_| Slot {
                    sequence: None,
                    stored: Stored {
                        timestamp: 0,
                        opus: Vec::with_capacity(MAX_PACKET),
                    },
                })
                .collect(),
        }
    }

    fn index(sequence: u64) -> usize {
        usize::try_from(sequence % SLOTS as u64).unwrap_or(0)
    }

    pub(crate) fn contains(&self, sequence: u64) -> bool {
        self.slots[Self::index(sequence)].sequence == Some(sequence)
    }

    pub(crate) fn insert(&mut self, sequence: u64, timestamp: u32, opus: &[u8]) -> Inserted {
        if opus.len() > MAX_PACKET {
            return Inserted::Rejected;
        }
        let slot = &mut self.slots[Self::index(sequence)];
        let outcome = match slot.sequence {
            Some(held) if held >= sequence => return Inserted::Rejected,
            Some(_) => Inserted::Replaced,
            None => Inserted::Stored,
        };
        slot.sequence = Some(sequence);
        slot.stored.timestamp = timestamp;
        slot.stored.opus.clear();
        slot.stored.opus.extend_from_slice(opus);
        outcome
    }

    /// Removes packet `sequence`. The packet stays readable until the next
    /// insert.
    pub(crate) fn take(&mut self, sequence: u64) -> Option<&Stored> {
        let slot = &mut self.slots[Self::index(sequence)];
        if slot.sequence != Some(sequence) {
            return None;
        }
        slot.sequence = None;
        Some(&slot.stored)
    }

    /// The lowest sequence number held.
    pub(crate) fn first(&self) -> Option<u64> {
        self.slots.iter().filter_map(|slot| slot.sequence).min()
    }

    /// Removes every packet before `start` and returns how many.
    pub(crate) fn drop_before(&mut self, start: u64) -> usize {
        let mut dropped = 0;
        for slot in &mut self.slots {
            if slot.sequence.is_some_and(|sequence| sequence < start) {
                slot.sequence = None;
                dropped += 1;
            }
        }
        dropped
    }

    pub(crate) fn clear(&mut self) {
        for slot in &mut self.slots {
            slot.sequence = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packets_come_out_by_sequence() {
        let mut store = PacketStore::new();
        assert_eq!(store.insert(7, 70, &[1, 2]), Inserted::Stored);
        assert_eq!(store.insert(5, 50, &[3]), Inserted::Stored);
        assert_eq!(store.insert(5, 50, &[3]), Inserted::Rejected);
        assert_eq!(store.first(), Some(5));
        assert_eq!(store.drop_before(6), 1);
        let stored = store.take(7).unwrap();
        assert_eq!(
            (stored.timestamp, stored.opus.as_slice()),
            (70, &[1, 2][..])
        );
        assert!(store.take(7).is_none());
    }

    #[test]
    fn a_newer_packet_takes_a_slot_from_a_much_older_one() {
        let mut store = PacketStore::new();
        store.insert(3, 0, &[1]);
        assert_eq!(store.insert(3 + SLOTS as u64, 0, &[2]), Inserted::Replaced);
        assert_eq!(store.insert(3, 0, &[1]), Inserted::Rejected);
        assert!(store.contains(3 + SLOTS as u64));
    }
}
