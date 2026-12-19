//! Wallet sync: open the wallet, let it scan to the chain tip and fetch the
//! full transactions it found, then close it.

use std::path::Path;

use crate::{error::ZcashError, network::Network, wallet};

/// Sync the wallet to the chain tip. Returns the synced height. The wallet
/// must exist ([`crate::init_account`]).
pub async fn sync(dir: &Path, network: Network, lightwalletd: &str) -> Result<u32, ZcashError> {
    let dir = dir.to_path_buf();
    let lightwalletd = lightwalletd.to_string();
    wallet::run(move || async move {
        let config = wallet::config(&dir, network, &lightwalletd)?;
        if !wallet::initialized(&config) {
            return Err(ZcashError::NoAccount);
        }
        // Fail fast on a server we can't reach, rather than waiting on the
        // wallet's reconnect loop.
        rosed::chain_probe::probe(&config, None)
            .await
            .map_err(|e| ZcashError::transport(format!("{e:#}")))?;
        let node = wallet::start(config).await?;
        let height = wallet::wait_for_sync(&node).await;
        node.shutdown().await;
        height
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    const ABANDON_12: &str = "abandon abandon abandon abandon abandon abandon \
         abandon abandon abandon abandon abandon about";

    /// A fresh wallet syncs to the tip and reads a balance from its own
    /// database. Needs a testnet lightwalletd (`OWALLET_TEST_LIGHTWALLETD`).
    #[test]
    #[ignore = "needs a testnet lightwalletd"]
    fn fresh_wallet_syncs_to_the_tip() {
        let lwd = std::env::var("OWALLET_TEST_LIGHTWALLETD")
            .unwrap_or_else(|_| "testnet.zec.rocks:443".into());
        let tmp = tempfile::tempdir().unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            crate::init_account(tmp.path(), Network::Test, &lwd, ABANDON_12, None)
                .await
                .unwrap();
            let height = sync(tmp.path(), Network::Test, &lwd).await.unwrap();
            assert!(height > 3_000_000, "synced to {height}");
            // A second sync starts where the first stopped.
            let again = sync(tmp.path(), Network::Test, &lwd).await.unwrap();
            assert!(again >= height);
        });
        crate::zec_balance(tmp.path(), Network::Test).unwrap();
    }
}
