//! Orchard-only Zcash wallet backend for owallet, on the zecd wallet library
//! embedded in-process (see `wallet`).
//!
//! Mirrors the shape of `owallet-evm`: a small set of free functions the
//! CLI / MCP / HTTP layers call to receive, sync, show a balance, and send.
//! State lives in a per-wallet directory alongside the owallet DB (see
//! `data_dir_for`). The wallet's copy of the seed is encrypted with a
//! passphrase only owallet's seed can produce. Proving parameters are bundled
//! into the binary, so nothing is downloaded at runtime.
//!
//! Typical flow:
//! 1. At wallet creation, derive the receive address with
//!    [`orchard_ua_from_seed`] and store it.
//! 2. On first use, [`init_account`] provisions the wallet DB + birthday.
//! 3. [`sync`] scans the chain; [`zec_balance`] reports the balance.
//! 4. [`send_zcash`] builds, proves, signs, and broadcasts a payment.

mod account;
mod amount;
mod balance;
mod error;
mod keys;
mod network;
mod paths;
mod remote;
mod send;
mod sync;
mod wallet;

pub use account::init_account;
pub use amount::{format_zec, parse_zec_to_zat, COIN};
pub use balance::{zec_balance, ZecBalance};
pub use error::ZcashError;
pub use keys::{is_zcash_address, orchard_ua_from_seed};
pub use network::Network;
pub use paths::data_dir_for;
pub use send::{send_zcash, SendZcashOutcome};
pub use sync::sync;
