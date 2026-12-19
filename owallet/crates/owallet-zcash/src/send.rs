//! Send a shielded payment: the wallet builds, proves, signs and broadcasts it.

use std::str::FromStr;

use rosed::node::SendOptions;
use rosed::zip321::{Payment, TransactionRequest};
use zcash_address::ZcashAddress;
use zcash_protocol::value::Zatoshis;

use crate::{
    amount::{format_zec, parse_zec_to_zat},
    error::ZcashError,
    network::Network,
    wallet,
};

/// Result of a successful broadcast.
#[derive(Debug, Clone)]
pub struct SendZcashOutcome {
    pub txid: String,
    pub to: String,
    pub amount_zat: String,
    pub amount_human: String,
    /// Additional txids when the proposal legitimately split into several
    /// transactions (the primary is `txid`).
    pub other_txids: Vec<String>,
}

/// Send `amount_zec` to a Unified Address. The wallet must already be synced so
/// it has spendable notes; callers run [`crate::sync::sync`] first.
pub async fn send_zcash(
    dir: &std::path::Path,
    network: Network,
    lightwalletd: &str,
    seed: &[u8; 64],
    to_ua: &str,
    amount_zec: f64,
) -> Result<SendZcashOutcome, ZcashError> {
    let zat = parse_zec_to_zat(amount_zec)?;
    if !crate::keys::is_zcash_address(to_ua) {
        return Err(ZcashError::InvalidAddress(to_ua.to_string()));
    }
    send_inner(dir, network, lightwalletd, seed, to_ua, zat).await
}

async fn send_inner(
    dir: &std::path::Path,
    network: Network,
    lightwalletd: &str,
    seed: &[u8; 64],
    to_ua: &str,
    zat: u64,
) -> Result<SendZcashOutcome, ZcashError> {
    let recipient =
        ZcashAddress::from_str(to_ua).map_err(|_| ZcashError::InvalidAddress(to_ua.to_string()))?;
    let amount = Zatoshis::from_u64(zat).map_err(|_| ZcashError::AmountOverflow)?;
    let payment = Payment::new(recipient, Some(amount), None, None, None, vec![])
        .map_err(|e| ZcashError::backend(format!("payment: {e}")))?;
    let request = TransactionRequest::new(vec![payment])
        .map_err(|e| ZcashError::backend(format!("payment request: {e}")))?;

    let passphrase = wallet::passphrase_for(seed);
    let dir = dir.to_path_buf();
    let lightwalletd = lightwalletd.to_string();
    let txid = wallet::run(move || async move {
        let config = wallet::config(&dir, network, &lightwalletd)?;
        if !wallet::initialized(&config) {
            return Err(ZcashError::NoAccount);
        }
        rosed::chain_probe::probe(&config, None)
            .await
            .map_err(|e| ZcashError::transport(format!("{e:#}")))?;
        let node = wallet::start(config).await?;
        let result = async {
            wallet::wait_for_sync(&node).await?;
            node.call(
                Some(wallet::WALLET),
                "walletpassphrase",
                vec![
                    serde_json::Value::String(passphrase.to_string()),
                    serde_json::Value::from(wallet::UNLOCK_SECS),
                ],
            )
            .await
            .map_err(wallet::rpc_error)?;
            let sent = node
                .send(Some(wallet::WALLET), request, SendOptions::default())
                .await
                .map_err(wallet::rpc_error);
            let _ = node.call(Some(wallet::WALLET), "walletlock", vec![]).await;
            sent
        }
        .await;
        node.shutdown().await;
        result
    })
    .await?;

    Ok(SendZcashOutcome {
        txid: txid.to_string(),
        to: to_ua.to_string(),
        amount_zat: zat.to_string(),
        amount_human: format_zec(zat),
        other_txids: vec![],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // The amount + recipient guards short-circuit before the wallet is
    // opened, so they're testable without a network. (A valid spend itself
    // needs a funded, synced wallet + live lightwalletd and is exercised
    // manually / outside the sandbox.)
    #[test]
    fn send_rejects_bad_inputs_without_network() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let seed = [4u8; 64];
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        // Non-positive amount is rejected before the address is even checked.
        let err = rt.block_on(send_zcash(
            dir,
            Network::Main,
            "zecrocks",
            &seed,
            "u1anything",
            0.0,
        ));
        assert!(matches!(err, Err(ZcashError::NonPositiveAmount)), "{err:?}");

        // A non-Zcash recipient (e.g. an EVM address) is rejected.
        let err = rt.block_on(send_zcash(
            dir,
            Network::Main,
            "zecrocks",
            &seed,
            "0xabc0000000000000000000000000000000000000",
            1.0,
        ));
        assert!(matches!(err, Err(ZcashError::InvalidAddress(_))), "{err:?}");
    }
}
