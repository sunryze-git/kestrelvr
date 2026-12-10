//! NTP-style clock sync on
//! [`StreamId::CLOCK_SYNC`](crate::datagram::StreamId::CLOCK_SYNC). The
//! server queries, the client answers, and the server maps headset `XrTime`
//! to its monotonic clock.

use crate::error::DecodeError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ClockSync {
    /// Server to client.
    Query {
        /// Server monotonic clock in nanoseconds when sent.
        server_send_ns: u64,
    },
    /// Client to server, sent as soon as the query arrives.
    Response {
        /// Echo of the query's `server_send_ns`.
        server_send_ns: u64,
        /// Headset `XrTime` when the query arrived.
        client_receive: i64,
        /// Headset `XrTime` when this response was sent.
        client_send: i64,
    },
}

impl ClockSync {
    const QUERY: u8 = 0;
    const RESPONSE: u8 = 1;

    /// Appends the datagram body.
    pub fn encode(&self, out: &mut Vec<u8>) {
        match *self {
            Self::Query { server_send_ns } => {
                let mut buf = [0u8; 9];
                buf[0] = Self::QUERY;
                buf[1..9].copy_from_slice(&server_send_ns.to_le_bytes());
                out.extend_from_slice(&buf);
            }
            Self::Response {
                server_send_ns,
                client_receive,
                client_send,
            } => {
                let mut buf = [0u8; 25];
                buf[0] = Self::RESPONSE;
                buf[1..9].copy_from_slice(&server_send_ns.to_le_bytes());
                buf[9..17].copy_from_slice(&client_receive.to_le_bytes());
                buf[17..25].copy_from_slice(&client_send.to_le_bytes());
                out.extend_from_slice(&buf);
            }
        }
    }

    /// Decodes a datagram body. Bytes after the known fields are ignored.
    ///
    /// # Errors
    ///
    /// Fails on an unknown message kind or a body shorter than its kind
    /// requires.
    pub fn decode(body: &[u8]) -> Result<Self, DecodeError> {
        let Some(&kind) = body.first() else {
            return Err(DecodeError::Truncated);
        };
        match kind {
            Self::QUERY => {
                let b = body.first_chunk::<9>().ok_or(DecodeError::Truncated)?;
                Ok(Self::Query {
                    server_send_ns: u64::from_le_bytes([
                        b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8],
                    ]),
                })
            }
            Self::RESPONSE => {
                let b = body.first_chunk::<25>().ok_or(DecodeError::Truncated)?;
                Ok(Self::Response {
                    server_send_ns: u64::from_le_bytes([
                        b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8],
                    ]),
                    client_receive: i64::from_le_bytes([
                        b[9], b[10], b[11], b[12], b[13], b[14], b[15], b[16],
                    ]),
                    client_send: i64::from_le_bytes([
                        b[17], b[18], b[19], b[20], b[21], b[22], b[23], b[24],
                    ]),
                })
            }
            other => Err(DecodeError::InvalidValue {
                what: "clock sync kind",
                value: other.into(),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn message() -> impl Strategy<Value = ClockSync> {
        prop_oneof![
            any::<u64>().prop_map(|server_send_ns| ClockSync::Query { server_send_ns }),
            (any::<u64>(), any::<i64>(), any::<i64>()).prop_map(
                |(server_send_ns, client_receive, client_send)| ClockSync::Response {
                    server_send_ns,
                    client_receive,
                    client_send,
                }
            ),
        ]
    }

    #[test]
    fn layout() {
        let mut out = Vec::new();
        ClockSync::Query { server_send_ns: 2 }.encode(&mut out);
        assert_eq!(out, [0, 2, 0, 0, 0, 0, 0, 0, 0]);
    }

    proptest! {
        #[test]
        fn round_trip_with_appended_bytes(
            message in message(),
            extra in proptest::collection::vec(any::<u8>(), 0..16),
        ) {
            let mut out = Vec::new();
            message.encode(&mut out);
            out.extend_from_slice(&extra);
            prop_assert_eq!(ClockSync::decode(&out), Ok(message));
        }

        #[test]
        fn truncated_is_rejected(message in message(), cut in 0usize..25) {
            let mut out = Vec::new();
            message.encode(&mut out);
            prop_assert_eq!(
                ClockSync::decode(&out[..cut.min(out.len() - 1)]),
                Err(DecodeError::Truncated)
            );
        }

        #[test]
        fn garbage_never_panics(bytes in proptest::collection::vec(any::<u8>(), 0..32)) {
            let _ = ClockSync::decode(&bytes);
        }
    }
}
