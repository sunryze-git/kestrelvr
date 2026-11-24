//! Whether the firewall lets a headset in. Most firewalls need root to read
//! their rules; without it the check names the ports to open and warns.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::process::Command;

use kestrel_proto::DEFAULT_PORT;

use crate::Check;

const ID: &str = "firewall";
const TITLE: &str = "Firewall";
const MDNS_PORT: u16 = 5353;

/// The ports a headset reaches the PC on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ports {
    pub tcp: u16,
    /// The session's UDP port, `None` when each session picks a free one.
    pub udp: Option<u16>,
}

impl Ports {
    /// From the daemon's settings, or the defaults without them.
    pub fn from_settings(settings: Option<&HashMap<String, String>>) -> Self {
        let setting = |key: &str| settings.and_then(|settings| settings.get(key));
        let tcp = setting("listen")
            .and_then(|listen| listen.rsplit_once(':'))
            .and_then(|(_, port)| port.parse().ok())
            .unwrap_or(DEFAULT_PORT);
        // The session binds `udp-port`; `advertised-udp-port` only names
        // another port to headsets that reach it through forwarding.
        let udp = setting("udp-port")
            .and_then(|port| port.parse().ok())
            .filter(|port| *port != 0);
        Self { tcp, udp }
    }

    /// Such as `TCP 9770, UDP 9771 and UDP 5353`.
    fn list(self) -> String {
        let udp = self
            .udp
            .map_or_else(|| "any UDP port".to_owned(), |port| format!("UDP {port}"));
        format!("TCP {}, {udp} and UDP {MDNS_PORT}", self.tcp)
    }

    fn rules(self) -> Vec<String> {
        let mut rules = vec![format!("{}/tcp", self.tcp)];
        rules.extend(self.udp.map(|port| format!("{port}/udp")));
        rules.push(format!("{MDNS_PORT}/udp"));
        rules
    }
}

/// A firewall this check can recognize.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Firewall {
    /// firewalld runs; its answers for each rule of [`Ports::rules`].
    Firewalld(Vec<(String, bool)>),
    /// ufw is enabled; its rules need root.
    Ufw,
    Unknown,
}

pub fn check(ports: Ports) -> Check {
    assess(ports, &detect(ports))
}

fn detect(ports: Ports) -> Firewall {
    let firewalld_runs = Command::new("firewall-cmd")
        .arg("--state")
        .output()
        .is_ok_and(|output| output.status.success());
    if firewalld_runs {
        let answers = ports
            .rules()
            .into_iter()
            .map(|rule| {
                let open = Command::new("firewall-cmd")
                    .arg(format!("--query-port={rule}"))
                    .output()
                    .is_ok_and(|output| output.status.success());
                (rule, open)
            })
            .collect();
        return Firewall::Firewalld(answers);
    }
    let ufw_enabled = fs::read_to_string("/etc/ufw/ufw.conf").is_ok_and(|config| {
        config
            .lines()
            .any(|line| line.trim().eq_ignore_ascii_case("ENABLED=yes"))
    });
    if ufw_enabled {
        Firewall::Ufw
    } else {
        Firewall::Unknown
    }
}

fn assess(ports: Ports, firewall: &Firewall) -> Check {
    let random_udp = " Set a fixed UDP port first: kestrel config set udp-port 9771.";
    match firewall {
        Firewall::Firewalld(answers) => {
            let closed: Vec<&str> = answers
                .iter()
                .filter(|(_, open)| !open)
                .map(|(rule, _)| rule.as_str())
                .collect();
            if closed.is_empty() && ports.udp.is_some() {
                return Check::pass(ID, TITLE, format!("firewalld lets in {}", ports.list()));
            }
            if closed.is_empty() {
                return Check::warn(
                    ID,
                    TITLE,
                    "firewalld lets in TCP and mDNS, but each session picks a new UDP port",
                    "Run: kestrel config set udp-port 9771; sudo firewall-cmd --permanent \
                     --add-port=9771/udp; sudo firewall-cmd --reload.",
                );
            }
            let mut fix = String::from("Run:");
            for rule in &closed {
                let _ = write!(fix, " sudo firewall-cmd --permanent --add-port={rule};");
            }
            fix.push_str(" sudo firewall-cmd --reload.");
            if ports.udp.is_none() {
                fix.push_str(random_udp);
            }
            Check::fail(
                ID,
                TITLE,
                format!("firewalld blocks {}", closed.join(", ")),
                fix,
            )
        }
        Firewall::Ufw => {
            let mut fix = String::from("If they are not open yet, run:");
            for rule in ports.rules() {
                let _ = write!(fix, " sudo ufw allow {rule};");
            }
            fix.pop();
            fix.push('.');
            if ports.udp.is_none() {
                fix.push_str(random_udp);
            }
            Check::warn(ID, TITLE, "ufw is on and its rules need root to read", fix)
        }
        Firewall::Unknown => {
            let mut fix = format!(
                "If a firewall runs, let in {} from the headset's network.",
                ports.list()
            );
            if ports.udp.is_none() {
                fix.push_str(random_udp);
            }
            Check::warn(
                ID,
                TITLE,
                "no firewalld or ufw found; other firewalls need root to read",
                fix,
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Status;

    #[test]
    fn ports_come_from_the_settings() {
        assert_eq!(
            Ports::from_settings(None),
            Ports {
                tcp: 9770,
                udp: None
            }
        );
        let settings = HashMap::from([
            ("listen".to_owned(), "[::]:9780".to_owned()),
            ("udp-port".to_owned(), "9781".to_owned()),
        ]);
        let ports = Ports::from_settings(Some(&settings));
        assert_eq!(
            ports,
            Ports {
                tcp: 9780,
                udp: Some(9781)
            }
        );
        assert_eq!(ports.list(), "TCP 9780, UDP 9781 and UDP 5353");
    }

    #[test]
    fn firewalld_answers_decide_the_status() {
        let ports = Ports {
            tcp: 9770,
            udp: Some(9771),
        };
        let open = |tcp, udp, mdns| {
            Firewall::Firewalld(vec![
                ("9770/tcp".into(), tcp),
                ("9771/udp".into(), udp),
                ("5353/udp".into(), mdns),
            ])
        };
        assert_eq!(assess(ports, &open(true, true, true)).status, Status::Pass);
        let blocked = assess(ports, &open(true, false, false));
        assert_eq!(blocked.status, Status::Fail);
        assert_eq!(blocked.reason, "firewalld blocks 9771/udp, 5353/udp");
        assert_eq!(
            blocked.fix,
            "Run: sudo firewall-cmd --permanent --add-port=9771/udp; sudo firewall-cmd \
             --permanent --add-port=5353/udp; sudo firewall-cmd --reload."
        );
    }

    #[test]
    fn unreadable_firewalls_warn_with_the_ports_to_open() {
        let ports = Ports {
            tcp: 9770,
            udp: None,
        };
        let unknown = assess(ports, &Firewall::Unknown);
        assert_eq!(unknown.status, Status::Warn);
        assert_eq!(
            unknown.fix,
            "If a firewall runs, let in TCP 9770, any UDP port and UDP 5353 from the headset's \
             network. Set a fixed UDP port first: kestrel config set udp-port 9771."
        );
        let ufw = assess(ports, &Firewall::Ufw);
        assert_eq!(
            ufw.fix,
            "If they are not open yet, run: sudo ufw allow 9770/tcp; sudo ufw allow 5353/udp. \
             Set a fixed UDP port first: kestrel config set udp-port 9771."
        );
    }
}
