//! Answers the client's recovery requests for one eye (protocol.md section
//! 4.11): from a frame the encoder still holds where the client names one,
//! otherwise with a keyframe.

use std::collections::VecDeque;

/// Frames whose encoder number is remembered. More than the encoder holds.
const REMEMBERED: usize = 32;

/// One `RecoveryRequest`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Request {
    /// The first frame the client could not decode.
    pub frame_index: Option<u32>,
    /// The last frame the client passed to its decoder.
    pub reference: Option<u32>,
}

/// What an eye's next frame must be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// A keyframe.
    Keyframe,
    /// A P frame referencing the frame the encoder numbered this.
    Recover(u64),
}

/// In-flight state for an encoded frame handed to the sender thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InFlight {
    expected_index: u32,
    keyframe: bool,
    is_answer: bool,
}

/// The frames sent to one session on one eye, and the last answers.
#[derive(Debug, Default)]
pub struct Recovery {
    /// Frame index and encoder number of recent frames, newest last.
    sent: VecDeque<(u32, u64)>,
    last_keyframe: Option<u32>,
    /// The last frame sent in answer to a request, keyframe or not.
    last_answer: Option<u32>,
    /// Expected transport frame index of the next frame handed to the sender.
    next_frame_index: u32,
    /// Frames currently queued or sending on this eye's sender thread, oldest first.
    in_flight: VecDeque<InFlight>,
    /// A request was answered and its frame has not been handed to the sender yet.
    answering: bool,
}

impl Recovery {
    /// Decides how to answer `requests`, oldest first. `holds` says whether
    /// the encoder can still reference a frame by its number. Returns
    /// `None` if every request was answered already.
    pub fn answer(&mut self, requests: &[Request], holds: impl Fn(u64) -> bool) -> Option<Answer> {
        let mut answer = None;
        for request in requests.iter().filter(|request| !self.answered(request)) {
            let from = request
                .reference
                .and_then(|reference| self.number(reference))
                .filter(|number| holds(*number));
            answer = match (answer, from) {
                (Some(Answer::Keyframe), _) | (_, None) => Some(Answer::Keyframe),
                (_, Some(number)) => Some(Answer::Recover(number)),
            };
        }
        self.answering |= answer.is_some();
        answer
    }

    /// Marks an encoded frame as queued for sending. The sender thread must
    /// pair this with [`Self::finish_send`] or [`Self::cancel_send`].
    pub fn begin_send(&mut self, keyframe: bool) -> InFlight {
        let is_answer = keyframe || std::mem::take(&mut self.answering);
        let ticket = InFlight {
            expected_index: self.next_frame_index,
            keyframe,
            is_answer,
        };
        self.next_frame_index = self.next_frame_index.wrapping_add(1);
        self.in_flight.push_back(ticket);
        ticket
    }

    /// Clears a pending answer when encoding the answering frame fails.
    pub fn cancel_pending_answer(&mut self) {
        self.answering = false;
    }

    /// Completes an in-flight send that succeeded with `frame_index` for
    /// encoder frame `number`.
    pub fn finish_send(&mut self, ticket: InFlight, frame_index: u32, number: u64) {
        self.release_in_flight(ticket);
        if self.in_flight.is_empty() {
            self.next_frame_index = frame_index.wrapping_add(1);
        }
        self.record_sent(frame_index, number, ticket.keyframe, ticket.is_answer);
    }

    /// Releases an in-flight ticket when sending failed or was dropped before
    /// reaching the transport.
    pub fn cancel_send(&mut self, ticket: InFlight) {
        self.release_in_flight(ticket);
    }

    /// Records a frame sent with `frame_index`, which the encoder numbered
    /// `number`.
    #[cfg(test)]
    pub fn sent(&mut self, frame_index: u32, number: u64, keyframe: bool) {
        let is_answer = keyframe || std::mem::take(&mut self.answering);
        self.next_frame_index = frame_index.wrapping_add(1);
        self.record_sent(frame_index, number, keyframe, is_answer);
    }

    fn release_in_flight(&mut self, ticket: InFlight) {
        if let Some(pos) = self.in_flight.iter().position(|entry| *entry == ticket) {
            self.in_flight.remove(pos);
        }
    }

    fn record_sent(&mut self, frame_index: u32, number: u64, keyframe: bool, is_answer: bool) {
        if keyframe {
            self.last_keyframe = Some(frame_index);
        }
        if is_answer {
            self.last_answer = Some(frame_index);
        }
        if self.sent.len() == REMEMBERED {
            self.sent.pop_front();
        }
        self.sent.push_back((frame_index, number));
    }

    /// The frame index of the frame the encoder numbered `number`.
    pub fn frame_index(&self, number: u64) -> Option<u32> {
        self.sent
            .iter()
            .rev()
            .find(|(_, sent)| *sent == number)
            .map(|(index, _)| *index)
    }

    fn number(&self, frame_index: u32) -> Option<u64> {
        self.sent
            .iter()
            .rev()
            .find(|(index, _)| *index == frame_index)
            .map(|(_, number)| *number)
    }

    /// Whether a frame sent or already queued for sending strictly after the
    /// request's first undecodable frame answers it: a keyframe, or for a
    /// request that names a reference any answer. Such a request was sent
    /// before the answer arrived.
    fn answered(&self, request: &Request) -> bool {
        let Some(first) = request.frame_index else {
            return false;
        };
        let after_first = |answer: u32| answer.wrapping_sub(first).cast_signed() > 0;
        let (last_sent, in_flight_match) = if request.reference.is_some() {
            (
                self.last_answer,
                self.in_flight
                    .iter()
                    .any(|ticket| ticket.is_answer && after_first(ticket.expected_index)),
            )
        } else {
            (
                self.last_keyframe,
                self.in_flight
                    .iter()
                    .any(|ticket| ticket.keyframe && after_first(ticket.expected_index)),
            )
        };
        in_flight_match || last_sent.is_some_and(after_first)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(frame_index: u32, reference: Option<u32>) -> Request {
        Request {
            frame_index: Some(frame_index),
            reference,
        }
    }

    /// Frames 10 to 19, numbered 0 to 9, frame 10 a keyframe.
    fn streamed() -> Recovery {
        let mut recovery = Recovery::default();
        for number in 0..10 {
            recovery.sent(10 + number, u64::from(number), number == 0);
        }
        recovery
    }

    #[test]
    fn recovers_from_a_held_reference() {
        let mut recovery = streamed();
        assert_eq!(
            recovery.answer(&[request(17, Some(16))], |_| true),
            Some(Answer::Recover(6))
        );
        recovery.sent(20, 10, false);
        assert_eq!(recovery.frame_index(6), Some(16));
    }

    #[test]
    fn falls_back_to_a_keyframe() {
        let mut recovery = streamed();
        assert_eq!(
            recovery.answer(&[request(17, Some(16))], |number| number != 6),
            Some(Answer::Keyframe)
        );
        let mut recovery = streamed();
        assert_eq!(
            recovery.answer(&[request(17, Some(3))], |_| true),
            Some(Answer::Keyframe),
            "frame 3 was never sent"
        );
        let mut recovery = streamed();
        assert_eq!(
            recovery.answer(&[request(17, Some(16)), request(18, None)], |_| true),
            Some(Answer::Keyframe)
        );
    }

    #[test]
    fn requests_sent_before_the_answer_are_ignored() {
        let mut recovery = streamed();
        recovery.answer(&[request(17, Some(16))], |_| true);
        recovery.sent(20, 10, false);
        // Frames 18 and 19 referenced the lost frame 17.
        assert_eq!(recovery.answer(&[request(18, Some(16))], |_| true), None);
        // The answer itself was lost.
        assert_eq!(
            recovery.answer(&[request(20, Some(16))], |_| true),
            Some(Answer::Recover(6))
        );
        // A request without a reference waits only for a keyframe.
        assert_eq!(
            recovery.answer(&[request(18, None)], |_| true),
            Some(Answer::Keyframe)
        );
        recovery.sent(21, 11, true);
        assert_eq!(recovery.answer(&[request(20, None)], |_| true), None);
        assert_eq!(
            recovery.answer(
                &[Request {
                    frame_index: None,
                    reference: None
                }],
                |_| true
            ),
            Some(Answer::Keyframe)
        );
    }

    #[test]
    fn in_flight_answers_suppress_duplicates_until_finished_or_cancelled() {
        let mut recovery = streamed();
        assert_eq!(
            recovery.answer(&[request(17, Some(16))], |_| true),
            Some(Answer::Recover(6))
        );
        let ticket = recovery.begin_send(false);
        // A follow-up request with a reference is already answered while the
        // recovery frame is in flight, but a keyframe-only request is not.
        assert_eq!(recovery.answer(&[request(18, Some(16))], |_| true), None);
        assert_eq!(
            recovery.answer(&[request(18, None)], |_| true),
            Some(Answer::Keyframe)
        );
        let keyframe_ticket = recovery.begin_send(true);
        assert_eq!(recovery.answer(&[request(19, None)], |_| true), None);

        // Cancelling a failed send allows the next request to be answered.
        recovery.cancel_send(keyframe_ticket);
        assert_eq!(
            recovery.answer(&[request(19, None)], |_| true),
            Some(Answer::Keyframe)
        );
        recovery.cancel_pending_answer();

        // Finishing the first recovery transitions cleanly to `last_answer`.
        recovery.finish_send(ticket, 20, 10);
        assert_eq!(recovery.frame_index(10), Some(20));
        assert_eq!(recovery.answer(&[request(18, Some(16))], |_| true), None);
        assert_eq!(
            recovery.answer(&[request(20, Some(16))], |_| true),
            Some(Answer::Recover(6))
        );
    }

    #[test]
    fn in_flight_keyframe_does_not_suppress_request_for_itself() {
        let mut recovery = streamed();
        // Next frame sent will have expected index 20.
        let keyframe_ticket = recovery.begin_send(true);
        // Request for earlier frame 19 is already answered by in-flight frame 20.
        assert_eq!(recovery.answer(&[request(19, None)], |_| true), None);
        // Request naming frame 20 itself (e.g. client decoded data shards while
        // trailing parity shards were still pacing) must NOT be suppressed.
        assert_eq!(
            recovery.answer(&[request(20, None)], |_| true),
            Some(Answer::Keyframe)
        );
        recovery.finish_send(keyframe_ticket, 20, 10);
    }
}
