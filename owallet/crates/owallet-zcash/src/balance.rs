//! Wallet balance, read from the wallet's database. No network access: call
//! [`crate::sync`] first to bring the wallet up to the chain tip.

use rosed::wallet::read::{self, AccountScope};
use zcash_client_backend::data_api::wallet::ConfirmationsPolicy;

use crate::{error::ZcashError, network::Network, wallet};

/// Zatoshi balances for the wallet's account.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ZecBalance {
    /// Everything the wallet has detected, confirmed or not.
    pub total_zat: u64,
    /// Confirmed Orchard notes that can be spent right now.
    pub spendable_zat: u64,
    /// Incoming/change value not yet spendable (awaiting confirmations).
    pub pending_zat: u64,
}

/// Compute the wallet's balance from local state. All zero if the wallet has
/// never been created or synced. Never creates a file.
pub fn zec_balance(dir: &std::path::Path, _network: Network) -> Result<ZecBalance, ZcashError> {
    let Some(config) = wallet::existing_config(dir)? else {
        return Ok(ZecBalance::default());
    };
    let Some(entry) = config.wallets.get(wallet::WALLET) else {
        return Ok(ZecBalance::default());
    };
    let engine_dir = entry.engine_dir();
    if !engine_dir.join("data.sqlite").exists() {
        return Ok(ZecBalance::default());
    }
    let info = read::balance(
        config.network,
        &engine_dir,
        AccountScope::Any,
        ConfirmationsPolicy::default(),
    )
    .map_err(|e| ZcashError::backend(format!("{e:#}")))?;
    let pending = info.pending + info.immature;
    Ok(ZecBalance {
        total_zat: info.total_spendable + pending,
        spendable_zat: info.orchard_spendable,
        pending_zat: pending,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn balance_is_zero_before_the_wallet_exists() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(
            zec_balance(tmp.path(), Network::Main).unwrap(),
            ZecBalance::default()
        );
        // Nothing was written.
        assert!(std::fs::read_dir(tmp.path()).unwrap().next().is_none());

        // Configured but never created: still zero.
        wallet::config(tmp.path(), Network::Main, "zecrocks").unwrap();
        assert_eq!(
            zec_balance(tmp.path(), Network::Main).unwrap(),
            ZecBalance::default()
        );
    }
}
