//! lightwalletd server selection.
//!
//! Accepts either a built-in operator alias (`zecrocks`/`ywallet`/`ecc`) or a
//! comma-separated `host:port` list (the first is used), and turns it into the
//! wallet library's `[backend] server` token: `https://host:port`, or
//! `http://host:port` for localhost and `.onion` hosts.

use std::borrow::Cow;

use crate::{error::ZcashError, network::Network};

const ECC_TESTNET: &[Server<'_>] = &[Server::fixed("lightwalletd.testnet.electriccoin.co", 9067)];
const YWALLET_MAINNET: &[Server<'_>] = &[Server::fixed("lwd1.zcash-infra.com", 9067)];
const ZEC_ROCKS_MAINNET: &[Server<'_>] = &[Server::fixed("zec.rocks", 443)];
const ZEC_ROCKS_TESTNET: &[Server<'_>] = &[Server::fixed("testnet.zec.rocks", 443)];

#[derive(Clone, Debug)]
struct Server<'a> {
    host: Cow<'a, str>,
    port: u16,
}

impl Server<'static> {
    const fn fixed(host: &'static str, port: u16) -> Self {
        Self {
            host: Cow::Borrowed(host),
            port,
        }
    }
}

impl Server<'_> {
    fn use_tls(&self) -> bool {
        !matches!(self.host.as_ref(), "localhost" | "127.0.0.1" | "::1")
            && !self.host.ends_with(".onion")
    }

    fn endpoint(&self) -> String {
        format!(
            "{}://{}:{}",
            if self.use_tls() { "https" } else { "http" },
            self.host,
            self.port
        )
    }
}

/// Resolve a server spec + network to a single lightwalletd server.
fn pick<'a>(spec: &'a str, network: Network) -> Result<Server<'a>, ZcashError> {
    let hosted = |list: &[Server<'static>]| -> Result<Server<'static>, ZcashError> {
        list.first().cloned().ok_or_else(|| {
            ZcashError::transport(format!("operator does not serve {}", network.name()))
        })
    };
    match spec.trim() {
        "zecrocks" | "" => match network {
            Network::Main => hosted(ZEC_ROCKS_MAINNET),
            Network::Test => hosted(ZEC_ROCKS_TESTNET),
        },
        "ywallet" => match network {
            Network::Main => hosted(YWALLET_MAINNET),
            Network::Test => Err(ZcashError::transport("ywallet has no testnet server")),
        },
        "ecc" => match network {
            Network::Test => hosted(ECC_TESTNET),
            Network::Main => Err(ZcashError::transport("ecc has no mainnet server")),
        },
        other => other
            .split(',')
            .next()
            .and_then(|sub| {
                sub.rsplit_once(':').and_then(|(host, port)| {
                    port.parse().ok().map(|port| Server {
                        host: Cow::Owned(host.to_string()),
                        port,
                    })
                })
            })
            .ok_or_else(|| {
                ZcashError::transport(format!(
                    "'{other}' must be 'zecrocks'/'ywallet'/'ecc' or a host:port"
                ))
            }),
    }
}

/// The wallet library's `[backend] server` token for a server spec.
pub(crate) fn server_token(spec: &str, network: Network) -> Result<String, ZcashError> {
    pick(spec, network).map(|s| s.endpoint())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_operator_and_hostport() {
        // Default mainnet server is zec.rocks:443.
        let main = pick("zecrocks", Network::Main).unwrap();
        assert_eq!(main.host, "zec.rocks");
        assert_eq!(main.port, 443);
        assert!(main.use_tls());
        // Empty spec also defaults to zecrocks.
        assert_eq!(pick("", Network::Main).unwrap().host, "zec.rocks");
        assert_eq!(pick("", Network::Test).unwrap().host, "testnet.zec.rocks");
        let custom = pick("localhost:9067", Network::Main).unwrap();
        assert_eq!(custom.host, "localhost");
        assert_eq!(custom.port, 9067);
        assert!(!custom.use_tls());
        assert!(pick("not-a-host", Network::Main).is_err());

        assert_eq!(
            server_token("zecrocks", Network::Main).unwrap(),
            "https://zec.rocks:443"
        );
        assert_eq!(
            server_token("localhost:9067", Network::Test).unwrap(),
            "http://localhost:9067"
        );
    }
}
