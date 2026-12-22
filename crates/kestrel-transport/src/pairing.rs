//! Pairing: CPace on a six-digit code, then an exchange of static keys
//! sealed under keys derived from it (protocol.md sections 4.6 and 9.3).

use std::fmt;
use std::io::{self, BufRead, Write};
use std::net::SocketAddr;
use std::str::FromStr;
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError};
use std::thread;

use chacha20poly1305::aead::AeadInOut;
use chacha20poly1305::{ChaCha20Poly1305, KeyInit, Nonce, Tag};
use hkdf::Hkdf;
use kestrel_proto::control::{PairComplete, PairFinish, PairResponse, PairStart};
use sha2::Sha256;
use thiserror::Error;
use zeroize::Zeroizing;

use crate::cpace::{self, Abort, Isk, Party};
use crate::keys::{KeyStoreError, PublicKey};
use crate::noise::Transcript;

/// `CPACE-RISTR255-SHA512` with the inputs of protocol.md section 9.3.
pub(crate) const SUITE: u8 = 1;

const SEALED_KEY_LEN: usize = 32 + 16;

/// The six-digit code the headset shows and the user types on the PC.
#[derive(Clone, PartialEq, Eq)]
pub struct PairingCode(Zeroizing<[u8; 6]>);

impl PairingCode {
    /// A new uniformly random code.
    pub(crate) fn random() -> Result<Self, getrandom::Error> {
        // The largest multiple of 10^6 that fits a u32; values at or above
        // it would favour small codes.
        const LIMIT: u32 = u32::MAX - u32::MAX % 1_000_000;
        loop {
            let value = getrandom::u32()?;
            if value < LIMIT {
                let digits = (value % 1_000_000).to_string();
                return Ok(format!("{digits:0>6}").parse().expect("six digits"));
            }
        }
    }

    fn digits(&self) -> &[u8] {
        &self.0[..]
    }
}

/// Shown in two groups of three, such as `483 920`.
impl fmt::Display for PairingCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = std::str::from_utf8(self.digits()).map_err(|_| fmt::Error)?;
        write!(f, "{} {}", &text[..3], &text[3..])
    }
}

impl fmt::Debug for PairingCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PairingCode")
    }
}

/// The text is not six digits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("a pairing code is six digits, such as 483 920")]
pub struct InvalidCode;

/// Parses six digits, ignoring whitespace.
impl FromStr for PairingCode {
    type Err = InvalidCode;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let mut code = Zeroizing::new([0; 6]);
        let mut digits = text.bytes().filter(|byte| !byte.is_ascii_whitespace());
        for slot in code.iter_mut() {
            *slot = digits
                .next()
                .filter(u8::is_ascii_digit)
                .ok_or(InvalidCode)?;
        }
        match digits.next() {
            Some(_) => Err(InvalidCode),
            None => Ok(Self(code)),
        }
    }
}

/// Why a pairing run failed. The text goes into `Close` as the detail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub(crate) enum RunFailure {
    #[error("unknown PAKE suite {0}")]
    UnknownSuite(u8),
    #[error("a pairing value has the wrong length")]
    WrongLength,
    #[error("the peer's PAKE share is invalid")]
    InvalidShare,
    #[error("the code did not match")]
    WrongCode,
    #[error("the sealed key does not open")]
    SealedKey,
}

impl From<Abort> for RunFailure {
    fn from(_: Abort) -> Self {
        Self::InvalidShare
    }
}

fn share(bytes: &[u8]) -> Result<[u8; cpace::SHARE_LEN], RunFailure> {
    bytes.try_into().map_err(|_| RunFailure::WrongLength)
}

/// `seal_c` or `seal_s`.
fn sealing_key(isk: &Isk, label: &str) -> Zeroizing<[u8; 32]> {
    let mut key = Zeroizing::new([0; 32]);
    Hkdf::<Sha256>::new(Some(&[]), &isk[..])
        .expand(label.as_bytes(), &mut *key)
        .expect("32 bytes is a valid HKDF-SHA256 length");
    key
}

fn seal_key(sealing: &[u8; 32], key: &PublicKey) -> Vec<u8> {
    let mut sealed = key.0.to_vec();
    let tag = ChaCha20Poly1305::new(&(*sealing).into())
        .encrypt_inout_detached(&Nonce::default(), &[], sealed.as_mut_slice().into())
        .expect("32 bytes are within the ChaCha20 limit");
    sealed.extend_from_slice(&tag);
    sealed
}

fn open_key(sealing: &[u8; 32], sealed: &[u8]) -> Result<PublicKey, RunFailure> {
    if sealed.len() != SEALED_KEY_LEN {
        return Err(RunFailure::WrongLength);
    }
    let (ciphertext, tag) = sealed.split_at(32);
    let mut key = [0; 32];
    key.copy_from_slice(ciphertext);
    let tag = Tag::try_from(tag).map_err(|_| RunFailure::WrongLength)?;
    ChaCha20Poly1305::new(&(*sealing).into())
        .decrypt_inout_detached(&Nonce::default(), &[], key.as_mut_slice().into(), &tag)
        .map_err(|_| RunFailure::SealedKey)?;
    Ok(PublicKey(key))
}

/// The client's run, from `PairStart` until it has the server's key.
pub(crate) struct ClientRun {
    party: Party,
    isk: Option<Isk>,
}

impl ClientRun {
    pub(crate) fn start(
        code: &PairingCode,
        transcript: &Transcript,
    ) -> Result<(Self, PairStart), getrandom::Error> {
        let party = Party::new(code.digits(), transcript, b"")?;
        let start = PairStart {
            suite: SUITE,
            share: party.share().to_vec(),
        };
        Ok((Self { party, isk: None }, start))
    }

    /// Checks the server's confirmation and returns `PairFinish` with the
    /// client's sealed key.
    pub(crate) fn finish(
        &mut self,
        response: &PairResponse,
        own_key: &PublicKey,
    ) -> Result<PairFinish, RunFailure> {
        let yb = share(&response.share)?;
        if response.confirm.len() != cpace::TAG_LEN {
            return Err(RunFailure::WrongLength);
        }
        let ya = self.party.share();
        let isk = self.party.isk(&yb, b"", (ya, b""), (&yb, b""))?;
        if !cpace::verify_confirmation(&isk, b"", &yb, b"", &response.confirm) {
            return Err(RunFailure::WrongCode);
        }
        let finish = PairFinish {
            confirm: cpace::confirmation(&isk, b"", ya, b"").to_vec(),
            sealed_key: seal_key(&sealing_key(&isk, "KestrelVR 1 pair client"), own_key),
        };
        self.isk = Some(isk);
        Ok(finish)
    }

    /// Opens the server's key from `PairComplete`.
    pub(crate) fn complete(self, complete: &PairComplete) -> Result<PublicKey, RunFailure> {
        let isk = self.isk.ok_or(RunFailure::WrongCode)?;
        open_key(
            &sealing_key(&isk, "KestrelVR 1 pair server"),
            &complete.sealed_key,
        )
    }
}

/// The server's run after `PairResponse`.
pub(crate) struct ServerRun {
    isk: Isk,
    ya: [u8; cpace::SHARE_LEN],
}

impl ServerRun {
    /// Answers `PairStart` with the code the user entered.
    pub(crate) fn respond(
        start: &PairStart,
        code: &PairingCode,
        transcript: &Transcript,
    ) -> Result<(Self, PairResponse), RunFailure> {
        if start.suite != SUITE {
            return Err(RunFailure::UnknownSuite(start.suite));
        }
        let ya = share(&start.share)?;
        let party =
            Party::new(code.digits(), transcript, b"").map_err(|_| RunFailure::InvalidShare)?;
        let yb = party.share();
        let isk = party.isk(&ya, b"", (&ya, b""), (yb, b""))?;
        let response = PairResponse {
            share: yb.to_vec(),
            confirm: cpace::confirmation(&isk, b"", yb, b"").to_vec(),
        };
        Ok((Self { isk, ya }, response))
    }

    /// Checks the client's confirmation, opens its key and returns it with
    /// `PairComplete`.
    pub(crate) fn finish(
        self,
        finish: &PairFinish,
        own_key: &PublicKey,
    ) -> Result<(PublicKey, PairComplete), RunFailure> {
        if finish.confirm.len() != cpace::TAG_LEN {
            return Err(RunFailure::WrongLength);
        }
        if !cpace::verify_confirmation(&self.isk, b"", &self.ya, b"", &finish.confirm) {
            return Err(RunFailure::WrongCode);
        }
        let client = open_key(
            &sealing_key(&self.isk, "KestrelVR 1 pair client"),
            &finish.sealed_key,
        )?;
        let complete = PairComplete {
            sealed_key: seal_key(&sealing_key(&self.isk, "KestrelVR 1 pair server"), own_key),
        };
        Ok((client, complete))
    }
}

/// Why pairing did not complete on the PC.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum PairingError {
    #[error("the code did not match")]
    WrongCode,
    #[error("no code was entered within 2 minutes")]
    TimedOut,
    #[error("the headset disconnected before pairing finished")]
    Disconnected,
    #[error("pairing failed: {0}")]
    Failed(String),
    #[error("cannot store the headset's key: {0}")]
    Store(#[from] KeyStoreError),
}

/// A headset that asked to pair while pairing was on. Dropping it without
/// a code cancels the request, and the headset is told so.
#[derive(Debug)]
pub struct PairingRequest {
    pub(crate) device_name: Option<String>,
    pub(crate) peer: SocketAddr,
    pub(crate) code: SyncSender<PairingCode>,
    pub(crate) outcome: Receiver<Result<(), PairingError>>,
}

impl PairingRequest {
    /// The device name from the headset's `Hello`, chosen by the headset.
    #[must_use]
    pub fn device_name(&self) -> Option<&str> {
        self.device_name.as_deref()
    }

    #[must_use]
    pub fn peer_addr(&self) -> SocketAddr {
        self.peer
    }

    /// Why the request ended without a code, or `None` while it waits for one.
    #[must_use]
    pub fn ended(&self) -> Option<PairingError> {
        match self.outcome.try_recv() {
            Ok(outcome) => outcome.err(),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(PairingError::Disconnected),
        }
    }

    /// Runs pairing with the code the user entered and waits until the
    /// headset's key is stored. The code serves this one run, whatever the
    /// outcome.
    ///
    /// # Errors
    ///
    /// Fails if the code did not match, the request timed out, the headset
    /// left or failed a check, or its key cannot be stored.
    pub fn enter_code(self, code: PairingCode) -> Result<(), PairingError> {
        // A run that already ended has sent its outcome.
        let _ = self.code.send(code);
        self.outcome
            .recv()
            .unwrap_or(Err(PairingError::Disconnected))
    }
}

/// Runs [`pair_in_terminal`] on a thread that reads standard input and
/// writes to standard output. A failure is logged.
///
/// # Errors
///
/// Fails if the thread cannot start.
pub fn spawn_terminal_pairing(requests: Receiver<PairingRequest>) -> io::Result<()> {
    thread::Builder::new()
        .name("kestrel-pairing".into())
        .spawn(move || {
            if let Err(error) = pair_in_terminal(&requests, io::stdin().lock(), io::stdout()) {
                tracing::warn!("pairing stopped: {error}");
            }
        })
        .map(drop)
}

/// Answers pairing requests in a terminal: for each request, writes a
/// prompt to `output` and reads the code from a line of `input`. Returns
/// once a headset has paired, or when `input` or `requests` ends. Dropping
/// `requests` on return turns pairing off.
///
/// # Errors
///
/// Fails if `input` or `output` fails.
pub fn pair_in_terminal(
    requests: &Receiver<PairingRequest>,
    mut input: impl BufRead,
    mut output: impl Write,
) -> io::Result<()> {
    for request in requests {
        let name = request.device_name().unwrap_or("a headset").to_owned();
        let code = loop {
            write!(
                output,
                "Pairing request from {name} ({}). Enter the code shown on the headset: ",
                request.peer_addr().ip()
            )?;
            output.flush()?;
            let mut line = String::new();
            if input.read_line(&mut line)? == 0 {
                return Ok(());
            }
            match line.parse::<PairingCode>() {
                Ok(code) => break code,
                Err(error) => writeln!(output, "{}.", capitalized(&error.to_string()))?,
            }
        };
        match request.enter_code(code) {
            Ok(()) => {
                writeln!(output, "Paired with {name}.")?;
                return Ok(());
            }
            Err(PairingError::WrongCode) => writeln!(
                output,
                "The code did not match. Start pairing again on the headset to get a new code."
            )?,
            Err(error) => writeln!(output, "{}.", capitalized(&error.to_string()))?,
        }
    }
    Ok(())
}

fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys() -> (PublicKey, PublicKey) {
        (PublicKey([1; 32]), PublicKey([2; 32]))
    }

    fn run(client_code: &str, server_code: &str) -> Result<(PublicKey, PublicKey), RunFailure> {
        let (client_key, server_key) = keys();
        let th = [9; 32];
        let (mut client, start) = ClientRun::start(&client_code.parse().unwrap(), &th).unwrap();
        let (server, response) = ServerRun::respond(&start, &server_code.parse().unwrap(), &th)?;
        let finish = client.finish(&response, &client_key)?;
        let (seen_client, complete) = server.finish(&finish, &server_key)?;
        Ok((seen_client, client.complete(&complete)?))
    }

    #[test]
    fn matching_codes_exchange_keys() {
        let (client_key, server_key) = keys();
        assert_eq!(run("483920", "483 920"), Ok((client_key, server_key)));
    }

    #[test]
    fn a_wrong_code_fails_at_the_client() {
        assert_eq!(run("483920", "483921"), Err(RunFailure::WrongCode));
    }

    #[test]
    fn a_tampered_confirmation_or_sealed_key_fails_at_the_server() {
        let (client_key, _) = keys();
        let th = [9; 32];
        let code: PairingCode = "111222".parse().unwrap();
        let (mut client, start) = ClientRun::start(&code, &th).unwrap();
        let (server, response) = ServerRun::respond(&start, &code, &th).unwrap();
        let mut finish = client.finish(&response, &client_key).unwrap();
        finish.sealed_key[3] ^= 1;
        assert!(matches!(
            server.finish(&finish, &client_key),
            Err(RunFailure::SealedKey)
        ));
        let (server, _) = ServerRun::respond(&start, &code, &th).unwrap();
        let mut finish = client.finish(&response, &client_key).unwrap();
        finish.confirm[0] ^= 1;
        assert!(matches!(
            server.finish(&finish, &client_key),
            Err(RunFailure::WrongCode)
        ));
    }

    #[test]
    fn invalid_shares_and_suites_are_refused() {
        let code: PairingCode = "000000".parse().unwrap();
        let start = |suite, share: Vec<u8>| PairStart { suite, share };
        assert_eq!(
            ServerRun::respond(&start(2, vec![0; 32]), &code, &[0; 32]).err(),
            Some(RunFailure::UnknownSuite(2))
        );
        assert_eq!(
            ServerRun::respond(&start(1, vec![1; 31]), &code, &[0; 32]).err(),
            Some(RunFailure::WrongLength)
        );
        for bad in [[0; 32], [0xff; 32]] {
            assert_eq!(
                ServerRun::respond(&start(1, bad.to_vec()), &code, &[0; 32]).err(),
                Some(RunFailure::InvalidShare)
            );
        }
    }

    #[test]
    fn a_different_transcript_fails_like_a_wrong_code() {
        let (client_key, _) = keys();
        let code: PairingCode = "123456".parse().unwrap();
        let (mut client, start) = ClientRun::start(&code, &[1; 32]).unwrap();
        let (_, response) = ServerRun::respond(&start, &code, &[2; 32]).unwrap();
        assert_eq!(
            client.finish(&response, &client_key).err(),
            Some(RunFailure::WrongCode)
        );
    }

    /// A request whose run answers with `outcome` once it gets a code, and
    /// reports the code it got.
    fn request(
        outcome: Result<(), PairingError>,
    ) -> (PairingRequest, std::thread::JoinHandle<Option<String>>) {
        let (code, entered) = std::sync::mpsc::sync_channel(1);
        let (outcomes, outcome_receiver) = std::sync::mpsc::sync_channel(1);
        let run = std::thread::spawn(move || {
            let code: Option<PairingCode> = entered.recv().ok();
            outcomes.send(outcome).unwrap();
            code.map(|code| code.to_string())
        });
        let request = PairingRequest {
            device_name: Some("Steam Frame".into()),
            peer: "10.26.0.80:5000".parse().unwrap(),
            code,
            outcome: outcome_receiver,
        };
        (request, run)
    }

    #[test]
    fn terminal_pairing_reprompts_and_stops_after_success() {
        let (requests, receiver) = std::sync::mpsc::channel();
        let (wrong, wrong_run) = request(Err(PairingError::WrongCode));
        let (right, right_run) = request(Ok(()));
        requests.send(wrong).unwrap();
        requests.send(right).unwrap();
        let mut output = Vec::new();
        pair_in_terminal(&receiver, &b"12345\n111 222\n483 920\n"[..], &mut output).unwrap();
        assert_eq!(wrong_run.join().unwrap().as_deref(), Some("111 222"));
        assert_eq!(right_run.join().unwrap().as_deref(), Some("483 920"));
        let prompt =
            "Pairing request from Steam Frame (10.26.0.80). Enter the code shown on the headset: ";
        assert_eq!(
            String::from_utf8(output).unwrap(),
            format!(
                "{prompt}A pairing code is six digits, such as 483 920.\n\
                 {prompt}The code did not match. Start pairing again on the headset to get a new code.\n\
                 {prompt}Paired with Steam Frame.\n"
            )
        );
    }

    #[test]
    fn codes_parse_and_print_in_groups() {
        let code: PairingCode = " 48 3920\n".parse().unwrap();
        assert_eq!(code.to_string(), "483 920");
        for bad in ["48392", "4839201", "48392a", ""] {
            assert_eq!(bad.parse::<PairingCode>(), Err(InvalidCode), "{bad:?}");
        }
        let random = PairingCode::random().unwrap().to_string();
        assert_eq!(random.len(), 7);
        assert!(random.replace(' ', "").bytes().all(|b| b.is_ascii_digit()));
    }
}
