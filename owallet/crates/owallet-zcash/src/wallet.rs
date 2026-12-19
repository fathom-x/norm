//! The embedded zecd wallet: one per owallet wallet, in its own data
//! directory under the per-wallet Zcash state dir, run in-process for the
//! length of one operation (sync, send) and shut down again.
//!
//! - **Config** is written by us ([`write_config`]) on every open, so it always
//!   says what owallet wants: the network, the lightwalletd server, Orchard
//!   only. The wallet library reads no environment of its own (its datadir
//!   variable is renamed away in [`DEFAULTS`]).
//! - **The seed** stays in owallet's encrypted DB. The wallet library keeps its
//!   own copy in `keys.toml`, encrypted with a passphrase derived from the
//!   seed itself ([`passphrase_for`]), so its files on disk hold nothing
//!   spend-capable without owallet's seed. It starts locked and is unlocked
//!   only for the length of a send.
//! - **Runtime:** the wallet library needs a multi-thread tokio runtime (it
//!   scans and proves under `block_in_place`), while owallet's CLI and tools
//!   drive futures on current-thread runtimes. [`run`] runs each operation on
//!   a runtime of its own on a fresh thread, and one at a time per process: a
//!   wallet data directory is locked while it is open.

use std::path::{Path, PathBuf};

use hmac::{Hmac, Mac};
use rosed::config::{AppConfig, BinaryDefaults, ConfigOverrides};
use rosed::node::{Node, NodeBuilder};
use sha2::Sha256;
use zeroize::Zeroizing;

use crate::{error::ZcashError, network::Network, remote};

/// The one wallet in each data directory.
pub(crate) const WALLET: &str = "owallet";

/// Subdirectory of the per-wallet Zcash dir that holds the wallet library's
/// data directory.
const DATADIR: &str = "wallet";

const CONF_FILE: &str = "owallet-zcash.toml";

/// The wallet library's defaults, with its datadir environment variable
/// renamed to one nobody sets, so only the directory we pass is used.
const DEFAULTS: BinaryDefaults = BinaryDefaults {
    conf_file: CONF_FILE,
    datadir: "./wallet",
    datadir_env: "OWALLET_ZCASH_WALLET_DATADIR",
    rpc_port_main: 8232,
    rpc_port_test: 18232,
    health_port: 9233,
};

/// How long a send keeps the seed unlocked, at most. The send relocks as soon
/// as it finishes; this only bounds a send that never returns.
pub(crate) const UNLOCK_SECS: i64 = 600;

/// The wallet library's data directory for an owallet Zcash dir.
pub(crate) fn datadir(dir: &Path) -> PathBuf {
    dir.join(DATADIR)
}

/// Write the config and resolve it.
pub(crate) fn config(
    dir: &Path,
    network: Network,
    lightwalletd: &str,
) -> Result<AppConfig, ZcashError> {
    let datadir = datadir(dir);
    std::fs::create_dir_all(&datadir)?;
    crate::paths::set_dir_private(&datadir);
    let conf = datadir.join(CONF_FILE);
    std::fs::write(
        &conf,
        render_config(
            &datadir,
            network,
            &remote::server_token(lightwalletd, network)?,
        ),
    )?;
    AppConfig::resolve_overrides_with(
        &ConfigOverrides {
            conf: Some(conf),
            datadir: Some(datadir),
            ..Default::default()
        },
        &DEFAULTS,
    )
    .map_err(|e| ZcashError::backend(format!("wallet config: {e:#}")))
}

/// Resolve the config without touching the disk or the network, for reads of
/// a wallet that may never have been opened. `None` if it never was.
pub(crate) fn existing_config(dir: &Path) -> Result<Option<AppConfig>, ZcashError> {
    let datadir = datadir(dir);
    let conf = datadir.join(CONF_FILE);
    if !conf.exists() {
        return Ok(None);
    }
    AppConfig::resolve_overrides_with(
        &ConfigOverrides {
            conf: Some(conf),
            datadir: Some(datadir),
            ..Default::default()
        },
        &DEFAULTS,
    )
    .map(Some)
    .map_err(|e| ZcashError::backend(format!("wallet config: {e:#}")))
}

fn render_config(datadir: &Path, network: Network, server: &str) -> String {
    let net = match network {
        Network::Main => "main",
        Network::Test => "test",
    };
    let toml_str =
        |p: &Path| serde_json::to_string(&p.to_string_lossy()).expect("a string serializes");
    let wallet_dir = datadir.join(WALLET);
    format!(
        "# Written by owallet on every use; edits are overwritten.\n\
         network = \"{net}\"\n\
         datadir = {datadir}\n\
         default_wallet = \"{WALLET}\"\n\
         \n\
         [wallets.{WALLET}]\n\
         dir = {wallet_dir}\n\
         \n\
         [backend]\n\
         server = {server}\n\
         \n\
         [keys]\n\
         auto_unlock = false\n\
         \n\
         [pools]\n\
         enabled = [\"orchard\"]\n\
         default_receivers = [\"orchard\"]\n",
        datadir = toml_str(datadir),
        wallet_dir = toml_str(&wallet_dir),
        server = serde_json::to_string(server).expect("a string serializes"),
    )
}

/// Whether the wallet has been created (its encrypted `keys.toml` exists).
pub(crate) fn initialized(config: &AppConfig) -> bool {
    config
        .wallets
        .get(WALLET)
        .is_some_and(|w| w.keys_path().exists())
}

/// The passphrase the wallet library's copy of the seed is encrypted with:
/// HMAC-SHA256 of the BIP-39 seed under a fixed label, hex. Only someone
/// holding owallet's seed can produce it, and the seed it unlocks is that same
/// seed, so it adds no way in.
pub(crate) fn passphrase_for(seed: &[u8; 64]) -> Zeroizing<String> {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(seed).expect("HMAC takes any key length");
    mac.update(b"owallet zcash wallet passphrase v1");
    Zeroizing::new(hex::encode(mac.finalize().into_bytes()))
}

/// Start the wallet in `config`'s data directory.
pub(crate) async fn start(config: AppConfig) -> Result<Node, ZcashError> {
    NodeBuilder::new(config)
        .start()
        .await
        .map_err(|e| ZcashError::backend(format!("open wallet: {e:#}")))
}

/// Run `op` on a multi-thread runtime of its own, one operation at a time in
/// this process, and hand back its result to whatever runtime awaits this.
pub(crate) async fn run<T, F, Fut>(op: F) -> Result<T, ZcashError>
where
    T: Send + 'static,
    F: FnOnce() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<T, ZcashError>>,
{
    static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _turn = ONE_AT_A_TIME.lock().await;

    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("owallet-zcash".into())
        .spawn(move || {
            let result = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(ZcashError::from)
                .and_then(|rt| rt.block_on(op()));
            let _ = tx.send(result);
        })?;
    rx.await
        .map_err(|_| ZcashError::backend("the wallet thread stopped without an answer"))?
}

/// Ask the running wallet to sync and wait until it has (history and memos
/// complete), returning the scanned height.
pub(crate) async fn wait_for_sync(node: &Node) -> Result<u32, ZcashError> {
    let answer = node
        .call(Some(WALLET), "waitforsync", vec![])
        .await
        .map_err(rpc_error)?;
    if let Some(reason) = answer.get("import_error").and_then(|v| v.as_str()) {
        return Err(ZcashError::backend(format!("wallet import: {reason}")));
    }
    Ok(answer
        .get("height")
        .and_then(serde_json::Value::as_u64)
        .and_then(|h| u32::try_from(h).ok())
        .unwrap_or(0))
}

pub(crate) fn rpc_error(e: rosed::error::RpcError) -> ZcashError {
    if let Some(d) = e.insufficient_funds_details() {
        if let (Some(available), Some(required)) = (d.available, d.required) {
            return ZcashError::InsufficientFunds {
                available,
                required,
            };
        }
    }
    ZcashError::Backend(format!("{} (code {})", e.message, e.code))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_resolves_offline_for_each_network() {
        let tmp = tempfile::tempdir().unwrap();
        for (network, lwd) in [
            (Network::Main, "zecrocks"),
            (Network::Test, "zecrocks"),
            (Network::Main, "localhost:9067"),
        ] {
            let cfg = config(tmp.path(), network, lwd).unwrap();
            assert!(cfg.wallets.contains_key(WALLET));
            assert!(!initialized(&cfg));
            assert!(existing_config(tmp.path()).unwrap().is_some());
        }
    }

    #[test]
    fn passphrase_is_stable_and_seed_bound() {
        let a = passphrase_for(&[1u8; 64]);
        assert_eq!(*a, *passphrase_for(&[1u8; 64]));
        assert_ne!(*a, *passphrase_for(&[2u8; 64]));
        assert_eq!(a.len(), 64);
    }
}
