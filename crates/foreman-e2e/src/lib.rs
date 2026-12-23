//! Parts that the unpublished test hosts share.

use std::collections::BTreeMap;
use std::fmt::{self, Display};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::str::FromStr;

/// The `--name value` flags of one invocation.
#[derive(Debug, Default)]
pub struct Flags {
    values: BTreeMap<String, Vec<String>>,
    trailing: Vec<String>,
}

impl Flags {
    /// Accepts only `allowed` flags. Everything after `--` is kept unparsed.
    pub fn parse(args: impl IntoIterator<Item = String>, allowed: &[&str]) -> Result<Self, String> {
        let mut args = args.into_iter();
        let mut flags = Self::default();
        while let Some(name) = args.next() {
            if name == "--" {
                flags.trailing = args.collect();
                break;
            }
            if !allowed.contains(&name.as_str()) {
                return Err(format!("unexpected argument {name:?}"));
            }
            let value = args
                .next()
                .ok_or_else(|| format!("{name} requires a value"))?;
            flags.values.entry(name).or_default().push(value);
        }
        Ok(flags)
    }

    pub fn all(&mut self, name: &str) -> Vec<String> {
        self.values.remove(name).unwrap_or_default()
    }

    pub fn optional(&mut self, name: &str) -> Result<Option<String>, String> {
        let mut values = self.all(name);
        let value = values.pop();
        if values.is_empty() {
            Ok(value)
        } else {
            Err(format!("{name} is repeated"))
        }
    }

    pub fn required(&mut self, name: &str) -> Result<String, String> {
        self.optional(name)?
            .ok_or_else(|| format!("{name} is required"))
    }

    pub fn into_trailing(self) -> Vec<String> {
        self.trailing
    }
}

/// A literal loopback address and port, so no resolver can choose the destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoopbackApi(SocketAddr);

impl FromStr for LoopbackApi {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        const LOOPBACK: [IpAddr; 2] = [
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(Ipv6Addr::LOCALHOST),
        ];
        raw.strip_prefix("http://")
            .and_then(|authority| {
                let parsed = authority.parse::<SocketAddr>().ok()?;
                let address = SocketAddr::new(parsed.ip(), parsed.port());
                (address.to_string() == authority).then_some(address)
            })
            .filter(|address| address.port() != 0 && LOOPBACK.contains(&address.ip()))
            .map(Self)
            .ok_or_else(|| "expected http://127.0.0.1:<port> or http://[::1]:<port>".to_owned())
    }
}

impl Display for LoopbackApi {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "http://{}", self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Flags, String> {
        Flags::parse(args.iter().map(ToString::to_string), &["--home", "--key"])
    }

    #[test]
    fn flags_keep_repeated_values_and_refuse_what_the_host_does_not_name() {
        let mut flags =
            parse(&["--key", "a", "--home", "/h", "--key", "b", "--", "--home"]).unwrap();
        assert_eq!(flags.all("--key"), ["a", "b"]);
        assert_eq!(flags.required("--home").unwrap(), "/h");
        assert_eq!(flags.optional("--home").unwrap(), None);
        assert!(flags.required("--home").is_err());
        assert_eq!(flags.into_trailing(), ["--home"]);
        assert!(
            parse(&["--key", "a", "--key", "b"])
                .unwrap()
                .optional("--key")
                .is_err()
        );
        for refused in [
            &["--other", "x"][..],
            &["positional"],
            &["--home"],
            &["--home=/h"],
        ] {
            assert!(parse(refused).is_err(), "{refused:?}");
        }
    }

    #[test]
    fn only_a_literal_loopback_address_and_port_is_an_api_base() {
        for raw in ["http://127.0.0.1:8080", "http://[::1]:65535"] {
            assert_eq!(raw.parse::<LoopbackApi>().unwrap().to_string(), raw);
        }
        for raw in [
            "",
            "127.0.0.1:8080",
            "https://127.0.0.1:8080",
            "https://api.github.com",
            "http://api.github.com:80",
            "http://192.0.2.1:8080",
            "http://0.0.0.0:8080",
            "http://[2001:db8::1]:8080",
            "http://[::1%1]:8765",
            "http://[::1%0]:8765",
            "http://[0:0:0:0:0:0:0:1]:8765",
            "http://[::ffff:127.0.0.1]:8080",
            "http://localhost:8080",
            "http://127.0.0.1.example.test:8080",
            "http://user:pass@127.0.0.1:8080",
            "http://127.0.0.1",
            "http://127.0.0.1:0",
            "http://127.0.0.1:8080/",
            "http://127.0.0.1:8080/api",
            "http://127.0.0.1:8080?x=1",
            "http://127.0.0.1:8080#x",
            " http://127.0.0.1:8080",
        ] {
            assert!(raw.parse::<LoopbackApi>().is_err(), "{raw:?}");
        }
    }
}
