//! Hands quanta from an audio callback to a worker thread. The callback's
//! side neither waits nor allocates: it copies into buffers allocated up
//! front, which the worker returns.

use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::time::Duration;

use crate::CHANNELS;

/// Samples reserved in each buffer, so that quanta up to 8192 frames need
/// no allocation.
const BUFFER_SAMPLES: usize = 8192 * CHANNELS;

/// Interleaved samples and a time on `CLOCK_MONOTONIC` in nanoseconds that
/// the callback attached, such as the graph cycle that delivered them.
#[derive(Debug)]
pub struct Quantum {
    pub samples: Vec<f32>,
    pub time_ns: u64,
}

/// The callback's end.
#[derive(Debug)]
pub struct QuantumSender {
    quanta: SyncSender<Quantum>,
    spare: Receiver<Vec<f32>>,
}

/// The worker's end.
#[derive(Debug)]
pub struct QuantumReceiver {
    quanta: Receiver<Quantum>,
    recycle: SyncSender<Vec<f32>>,
}

/// A queue of `depth` quanta.
#[must_use]
pub fn quantum_queue(depth: usize) -> (QuantumSender, QuantumReceiver) {
    let (quanta, received) = mpsc::sync_channel(depth);
    let (recycle, spare) = mpsc::sync_channel(depth);
    for _ in 0..depth {
        let _ = recycle.try_send(Vec::with_capacity(BUFFER_SAMPLES));
    }
    (
        QuantumSender { quanta, spare },
        QuantumReceiver {
            quanta: received,
            recycle,
        },
    )
}

impl QuantumSender {
    /// Queues a copy of `samples`, or drops them if every buffer is taken.
    /// The worker sees the gap in the times.
    pub fn send(&self, samples: &[f32], time_ns: u64) {
        let Ok(mut buffer) = self.spare.try_recv() else {
            return;
        };
        buffer.clear();
        buffer.extend_from_slice(samples);
        let _ = self.quanta.try_send(Quantum {
            samples: buffer,
            time_ns,
        });
    }
}

impl QuantumReceiver {
    /// The next quantum, or `None` once the sender is gone.
    #[must_use]
    pub fn recv(&self) -> Option<Quantum> {
        self.quanta.recv().ok()
    }

    /// # Errors
    ///
    /// Fails after `timeout` without a quantum, or once the sender is gone.
    pub fn recv_timeout(&self, timeout: Duration) -> Result<Quantum, RecvTimeoutError> {
        self.quanta.recv_timeout(timeout)
    }

    /// Returns a quantum's buffer to the sender.
    pub fn recycle(&self, quantum: Quantum) {
        let _ = self.recycle.try_send(quantum.samples);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffers_go_round_and_a_full_queue_drops() {
        let (sender, receiver) = quantum_queue(2);
        sender.send(&[0.5; 512], 1);
        sender.send(&[0.25; 512], 2);
        sender.send(&[0.0; 512], 3);
        let first = receiver.recv().unwrap();
        assert_eq!((first.samples[0], first.time_ns), (0.5, 1));
        receiver.recycle(first);
        sender.send(&[0.125; 256], 4);
        assert_eq!(receiver.recv().unwrap().time_ns, 2);
        let last = receiver.recv().unwrap();
        assert_eq!((last.samples.len(), last.time_ns), (256, 4));
        drop(sender);
        assert!(receiver.recv().is_none());
    }
}
