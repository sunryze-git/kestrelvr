//! The Add Manually form: an IPv4 address and a port, typed on the panel's
//! number pad and checked as they are typed.

use std::net::{Ipv4Addr, SocketAddrV4};

/// `kestrel-server`'s default control port.
pub const DEFAULT_PORT: u16 = 9770;

/// A key of the number pad.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Digit(u8),
    Dot,
    Backspace,
    Clear,
    NextField,
}

/// The field that takes the keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Field {
    #[default]
    Ip,
    Port,
}

/// Why the typed address cannot be used. The form shows the message under
/// the fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddressError {
    PartTooLarge,
    TooManyParts,
    PortOutOfRange,
}

impl AddressError {
    #[must_use]
    pub fn message(self) -> &'static str {
        match self {
            Self::PartTooLarge => "Each part of an IP address is a number from 0 to 255.",
            Self::TooManyParts => "An IP address has four parts.",
            Self::PortOutOfRange => "A port is a number from 1 to 65535.",
        }
    }

    /// The field the error is about.
    #[must_use]
    pub fn field(self) -> Field {
        match self {
            Self::PartTooLarge | Self::TooManyParts => Field::Ip,
            Self::PortOutOfRange => Field::Port,
        }
    }
}

/// Longest IPv4 address in dotted decimal: four parts of three digits.
const MAX_IP_LEN: usize = 15;
/// Digits of the largest port.
const MAX_PORT_LEN: usize = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddressForm {
    pub ip: String,
    pub port: String,
    pub focus: Field,
}

impl Default for AddressForm {
    fn default() -> Self {
        Self {
            ip: String::new(),
            port: DEFAULT_PORT.to_string(),
            focus: Field::Ip,
        }
    }
}

impl AddressForm {
    /// A form that starts with `address`, such as the last one entered.
    #[must_use]
    pub fn with(address: SocketAddrV4) -> Self {
        Self {
            ip: address.ip().to_string(),
            port: address.port().to_string(),
            focus: Field::Ip,
        }
    }

    /// Applies a key to the focused field. Keys that cannot make a valid
    /// address, such as a second dot in a row, are ignored.
    pub fn press(&mut self, key: Key) {
        match key {
            Key::NextField => {
                self.focus = match self.focus {
                    Field::Ip => Field::Port,
                    Field::Port => Field::Ip,
                };
            }
            Key::Clear => self.text_mut().clear(),
            Key::Backspace => {
                self.text_mut().pop();
            }
            Key::Dot => {
                let ip = &mut self.ip;
                let dots = ip.matches('.').count();
                if self.focus == Field::Ip && !ip.is_empty() && !ip.ends_with('.') && dots < 3 {
                    ip.push('.');
                }
            }
            Key::Digit(digit) if digit <= 9 => {
                let limit = match self.focus {
                    Field::Ip => MAX_IP_LEN,
                    Field::Port => MAX_PORT_LEN,
                };
                let text = self.text_mut();
                let part_len = text.rsplit('.').next().map_or(0, str::len);
                let full = text.len() >= limit || (self.focus == Field::Ip && part_len >= 3);
                if !full {
                    self.text_mut().push(char::from(b'0' + digit));
                }
            }
            Key::Digit(_) => {}
        }
    }

    fn text_mut(&mut self) -> &mut String {
        match self.focus {
            Field::Ip => &mut self.ip,
            Field::Port => &mut self.port,
        }
    }

    /// What is wrong with the text typed so far. An address that is only
    /// unfinished, such as `192.168.1`, has no error.
    #[must_use]
    pub fn error(&self) -> Option<AddressError> {
        let parts: Vec<&str> = self.ip.split('.').collect();
        if parts.len() > 4 {
            return Some(AddressError::TooManyParts);
        }
        if parts
            .iter()
            .any(|part| part.parse::<u16>().is_ok_and(|value| value > 255))
        {
            return Some(AddressError::PartTooLarge);
        }
        if matches!(self.port.parse::<u32>(), Ok(port) if port == 0 || port > 65_535) {
            return Some(AddressError::PortOutOfRange);
        }
        None
    }

    /// The address to connect to, once both fields are complete and valid.
    /// An empty port is the default port.
    #[must_use]
    pub fn address(&self) -> Option<SocketAddrV4> {
        if self.error().is_some() {
            return None;
        }
        let parts: Vec<u8> = self
            .ip
            .split('.')
            .map(str::parse)
            .collect::<Result<_, _>>()
            .ok()?;
        let [a, b, c, d] = parts.as_slice() else {
            return None;
        };
        let port = if self.port.is_empty() {
            DEFAULT_PORT
        } else {
            self.port.parse().ok()?
        };
        Some(SocketAddrV4::new(Ipv4Addr::new(*a, *b, *c, *d), port))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(keys: &str) -> AddressForm {
        let mut form = AddressForm {
            ip: String::new(),
            port: String::new(),
            focus: Field::Ip,
        };
        for key in keys.chars() {
            form.press(match key {
                '.' => Key::Dot,
                '<' => Key::Backspace,
                'c' => Key::Clear,
                '>' => Key::NextField,
                digit => Key::Digit(u8::try_from(digit.to_digit(10).unwrap()).unwrap()),
            });
        }
        form
    }

    #[test]
    fn a_typed_address_and_port_connect() {
        let form = typed("192.168.1.42>9770");
        assert_eq!(form.error(), None);
        assert_eq!(form.address(), Some("192.168.1.42:9770".parse().unwrap()));
        assert_eq!(
            typed("10.0.0.1").address(),
            Some(SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 1), DEFAULT_PORT))
        );
    }

    #[test]
    fn unfinished_addresses_wait_without_an_error() {
        for keys in ["", "192", "192.168.1", "192.168.1."] {
            let form = typed(keys);
            assert_eq!(form.error(), None, "{keys}");
            assert_eq!(form.address(), None, "{keys}");
        }
    }

    #[test]
    fn parts_over_255_and_bad_ports_are_named() {
        let form = typed("192.168.1.300");
        assert_eq!(form.error(), Some(AddressError::PartTooLarge));
        assert_eq!(form.address(), None);
        assert_eq!(
            typed("192.168.1.42>0").error(),
            Some(AddressError::PortOutOfRange)
        );
        assert_eq!(
            typed("192.168.1.42>70000").error(),
            Some(AddressError::PortOutOfRange)
        );
        assert_eq!(
            AddressError::PartTooLarge.message(),
            "Each part of an IP address is a number from 0 to 255."
        );
    }

    #[test]
    fn keys_that_cannot_help_are_ignored() {
        // A leading dot, a second dot in a row, a fourth dot, a fourth digit
        // in a part and a sixth digit in the port.
        assert_eq!(typed(".1..2.3.4.5").ip, "1.2.3.45");
        assert_eq!(typed("1234").ip, "123");
        assert_eq!(typed(">123456").port, "12345");
        assert_eq!(typed(">1.").port, "1");
    }

    #[test]
    fn backspace_clear_and_next_field_edit_the_focused_field() {
        let form = typed("10.0.0.12<>99c8");
        assert_eq!(form.ip, "10.0.0.1");
        assert_eq!(form.port, "8");
        assert_eq!(form.focus, Field::Port);
        assert_eq!(typed(">>").focus, Field::Ip);
    }
}
