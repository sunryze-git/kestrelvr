//! Match V4L2 timestamps to input and track the stream's reference chain.

use std::collections::VecDeque;
use std::time::Instant;

use super::device::DoneBuffer;
use crate::{AccessUnit, DecodeError};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Purpose {
    Prime,
    Restart,
    Picture,
}

pub(super) struct Pending {
    sequence: u64,
    purpose: Purpose,
    pub(super) frame_id: u64,
    pub(super) timestamp_us: u64,
    pub(super) started: Instant,
}

enum State {
    AwaitingKeyframe,
    Decoding,
    Lost { frame_id: u64, reason: &'static str },
}

pub(super) struct Pictures {
    state: State,
    pending: VecDeque<Pending>,
    next_sequence: u64,
    /// Newer inputs still queued when the last picture came out. Waiting
    /// for these would stall a driver that needs more input to release them.
    delay: usize,
}

impl Pictures {
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            state: State::AwaitingKeyframe,
            pending: VecDeque::with_capacity(capacity),
            next_sequence: 1,
            delay: 0,
        }
    }

    pub(super) fn reset(&mut self) {
        self.pending.clear();
        self.state = State::AwaitingKeyframe;
    }

    pub(super) fn awaiting_keyframe(&self) -> bool {
        matches!(self.state, State::AwaitingKeyframe)
    }

    pub(super) fn pending(&self) -> usize {
        self.pending.len()
    }

    pub(super) fn should_wait(&self) -> bool {
        matches!(self.state, State::Decoding) && self.pending.len() > self.delay
    }

    pub(super) fn next_sequence(&self) -> u64 {
        self.next_sequence
    }

    pub(super) fn queued(&mut self, unit: &AccessUnit<'_>, purpose: Purpose, started: Instant) {
        self.pending.push_back(Pending {
            sequence: self.next_sequence,
            purpose,
            frame_id: unit.frame_id,
            timestamp_us: unit.timestamp_us,
            started,
        });
        self.next_sequence += 1;
        self.state = State::Decoding;
    }

    pub(super) fn complete(&mut self, done: DoneBuffer) -> Option<Pending> {
        // An empty LAST marks the end of a queue. Iris can give it the
        // timestamp of the first AV1 picture at the new resolution.
        if done.last && done.bytes_used == 0 {
            return None;
        }
        let pending = self.match_input(done)?;
        if pending.purpose == Purpose::Prime {
            return None;
        }
        if done.error {
            self.lose(
                pending.frame_id,
                "the decoder flagged the picture as corrupt",
            );
        } else if done.bytes_used == 0 {
            self.lose(pending.frame_id, "the decoder returned an empty picture");
        } else {
            self.delay = self.pending.len();
            return Some(pending);
        }
        None
    }

    fn match_input(&mut self, done: DoneBuffer) -> Option<Pending> {
        let first = self.pending.front()?;
        if first.sequence == done.sequence {
            return self.pending.pop_front();
        }
        // Iris may report an error with timestamp zero beside a valid
        // restart keyframe. Only charge unmatched errors to ordinary input.
        let position = self
            .pending
            .iter()
            .position(|p| p.sequence == done.sequence);
        let Some(skipped) = position else {
            return if done.error && first.purpose == Purpose::Picture {
                self.pending.pop_front()
            } else {
                None
            };
        };
        for _ in 0..skipped {
            let missing = self.pending.pop_front()?;
            if missing.purpose != Purpose::Prime {
                self.lose(missing.frame_id, "the decoder returned no picture for it");
            }
        }
        self.pending.pop_front()
    }

    fn lose(&mut self, frame_id: u64, reason: &'static str) {
        if !matches!(self.state, State::Lost { .. }) {
            self.state = State::Lost { frame_id, reason };
        }
    }

    /// Finish dequeuing the current batch before reporting its first failure.
    pub(super) fn check(&self) -> Result<(), DecodeError> {
        if let State::Lost { frame_id, reason } = self.state {
            return Err(DecodeError::NeedKeyframe {
                frame_id,
                reason: reason.to_owned(),
            });
        }
        Ok(())
    }
}
