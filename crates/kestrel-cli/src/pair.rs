//! `kestrel pair`: turns pairing on and enters the codes the user types.

use std::collections::{HashSet, VecDeque};
use std::io::Write;
use std::net::SocketAddr;

use futures_util::StreamExt;
use kestrel_dbus::{Error, PairingRequest, ServerProxy};
use tokio::io::{AsyncBufReadExt, BufReader};

use crate::Failure;
use crate::output::device_name;

/// Pairs one headset. Pairing stays on until a headset pairs, `seconds`
/// pass, or this process exits, which the daemon sees on the bus.
pub async fn run(server: &ServerProxy<'_>, seconds: u32) -> Result<(), Failure> {
    let mut requested = server.receive_pairing_requested().await?;
    let mut pairing_changes = server.receive_pairing_changed().await;
    server.start_pairing(seconds).await?;
    let port = server
        .address()
        .await?
        .parse::<SocketAddr>()
        .map(|address| address.port());
    match port {
        Ok(port) => println!(
            "Pairing is on for {}. On the headset, connect to this PC on port {port} and choose to pair.",
            duration(seconds)
        ),
        Err(_) => println!(
            "Pairing is on for {}, but kestrel-server is not listening; see kestrel status.",
            duration(seconds)
        ),
    }

    let mut waiting: VecDeque<PairingRequest> = server.pairing_requests().await?.into();
    let mut seen: HashSet<u64> = waiting.iter().map(|request| request.id).collect();
    let mut input = BufReader::new(tokio::io::stdin()).lines();
    loop {
        let request = if let Some(request) = waiting.pop_front() {
            request
        } else {
            tokio::select! {
                Some(signal) = requested.next() => {
                    let args = signal.args()?;
                    if !seen.insert(args.id) {
                        continue;
                    }
                    PairingRequest {
                        id: args.id,
                        name: args.name.clone(),
                        address: args.address.clone(),
                    }
                }
                Some(change) = pairing_changes.next() => {
                    if !change.get().await? {
                        return Err(Failure::Failed(
                            "Pairing turned off before a headset paired. Run kestrel pair to try again."
                                .into(),
                        ));
                    }
                    continue;
                }
            }
        };
        let name = device_name(&request.name);
        let ip = request.address.parse::<SocketAddr>().map_or_else(
            |_| request.address.clone(),
            |address| address.ip().to_string(),
        );
        loop {
            print!("Pairing request from {name} ({ip}). Enter the code shown on the headset: ");
            let _ = std::io::stdout().flush();
            let Some(line) = input
                .next_line()
                .await
                .map_err(|error| Failure::Failed(format!("Cannot read the code: {error}")))?
            else {
                println!();
                let _ = server.stop_pairing().await;
                return Err(Failure::Failed(
                    "Standard input ended before a code was entered.".into(),
                ));
            };
            match server.enter_pairing_code(request.id, &line).await {
                Ok(()) => {
                    println!("Paired with {name}.");
                    return Ok(());
                }
                Err(Error::InvalidCode(message)) => println!("{message}"),
                Err(
                    error @ (Error::WrongCode(_)
                    | Error::TimedOut(_)
                    | Error::Disconnected(_)
                    | Error::NoSuchRequest(_)
                    | Error::PairingFailed(_)),
                ) => {
                    println!("{}", error.message());
                    break;
                }
                Err(error) => return Err(error.into()),
            }
        }
    }
}

fn duration(seconds: u32) -> String {
    match seconds {
        60 => "1 minute".into(),
        seconds if seconds % 60 == 0 => format!("{} minutes", seconds / 60),
        1 => "1 second".into(),
        seconds => format!("{seconds} seconds"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_read_naturally() {
        assert_eq!(duration(300), "5 minutes");
        assert_eq!(duration(60), "1 minute");
        assert_eq!(duration(90), "90 seconds");
        assert_eq!(duration(1), "1 second");
    }
}
