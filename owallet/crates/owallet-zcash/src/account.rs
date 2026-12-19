//! First-run creation of the wallet for an owallet account.

use bip0039::{English, Mnemonic};
use rosed::init::{Birthday, EncryptionInput, InitKey, InitOptions, MnemonicInput};
use rosed::wallet::store::Passphrase;

use crate::{error::ZcashError, keys::orchard_ua_from_seed, network::Network, wallet};

/// Create the wallet from the account's BIP-39 mnemonic if it doesn't exist
/// yet, returning the Orchard Unified Address. Idempotent: an existing wallet
/// is left alone and nothing touches the chain.
///
/// The birthday (where scanning starts) is `birthday_height` if given; else,
/// for a wallet synced by an older owallet, the birthday its old wallet
/// database recorded; else the chain tip less 10 (a fresh wallet).
pub async fn init_account(
    dir: &std::path::Path,
    network: Network,
    lightwalletd: &str,
    mnemonic: &str,
    birthday_height: Option<u32>,
) -> Result<String, ZcashError> {
    let seed = zeroize::Zeroizing::new(
        owallet_crypto::bip39_seed_from_stored(mnemonic).map_err(|_| ZcashError::NoAccount)?,
    );
    let phrase: Mnemonic<English> =
        Mnemonic::from_phrase(mnemonic.split_whitespace().collect::<Vec<_>>().join(" "))
            .map_err(|e| ZcashError::backend(format!("mnemonic: {e}")))?;
    let passphrase = wallet::passphrase_for(&seed);

    let dir = dir.to_path_buf();
    let lightwalletd = lightwalletd.to_string();
    let birthday_from_old = crate::paths::legacy_birthday(&dir);
    wallet::run(move || async move {
        let config = wallet::config(&dir, network, &lightwalletd)?;
        if wallet::initialized(&config) {
            return Ok(());
        }
        let birthday = match birthday_height.or(birthday_from_old) {
            Some(height) => height,
            None => {
                let tip = rosed::chain_probe::probe(&config, None)
                    .await
                    .map_err(|e| ZcashError::transport(format!("{e:#}")))?
                    .tip_height;
                tip.saturating_sub(10)
            }
        };
        rosed::init::init_wallet(
            &config,
            InitOptions {
                wallet: wallet::WALLET.to_string(),
                key: InitKey::Restore(MnemonicInput::Phrase(phrase)),
                encryption: EncryptionInput::Passphrase(Passphrase::from(passphrase.to_string())),
                birthday: Some(Birthday::Height(birthday)),
            },
        )
        .await
        .map_err(|e| ZcashError::backend(format!("create wallet: {e:#}")))?;
        Ok(())
    })
    .await?;

    orchard_ua_from_seed(network, &seed)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ABANDON_12: &str = "abandon abandon abandon abandon abandon abandon \
         abandon abandon abandon abandon abandon about";

    /// The wallet restores from the phrase with BIP-39's empty passphrase and
    /// ZIP-32 account 0, which is exactly the seed and account owallet derives
    /// its address from.
    #[test]
    fn wallet_restores_the_seed_owallet_derives_from() {
        let theirs = Mnemonic::<English>::from_phrase(ABANDON_12)
            .unwrap()
            .to_seed("");
        let ours = owallet_crypto::bip39_seed_from_stored(ABANDON_12).unwrap();
        assert_eq!(theirs, ours);
        assert_eq!(crate::keys::ACCOUNT, zip32::AccountId::ZERO);
    }

    /// Creating the wallet reads the chain's tree state at the birthday, so this
    /// needs a testnet lightwalletd (`OWALLET_TEST_LIGHTWALLETD`, e.g.
    /// `testnet.zec.rocks:443`). The wallet library's viewing key must be the
    /// one owallet derives, so the address owallet shows is the wallet's own.
    #[test]
    #[ignore = "needs a testnet lightwalletd"]
    fn creates_wallet_with_owallets_keys() {
        let lwd = std::env::var("OWALLET_TEST_LIGHTWALLETD")
            .unwrap_or_else(|_| "testnet.zec.rocks:443".into());
        let tmp = tempfile::tempdir().unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let ua = rt
            .block_on(init_account(
                tmp.path(),
                Network::Test,
                &lwd,
                ABANDON_12,
                Some(4_200_000),
            ))
            .unwrap();
        let seed = owallet_crypto::bip39_seed_from_stored(ABANDON_12).unwrap();
        assert_eq!(ua, orchard_ua_from_seed(Network::Test, &seed).unwrap());

        let config = wallet::existing_config(tmp.path()).unwrap().unwrap();
        assert!(wallet::initialized(&config));
        let theirs = rosed::init::export_ufvk_string(&config, wallet::WALLET).unwrap();
        assert_eq!(
            theirs,
            crate::keys::ufvk_from_seed(Network::Test, &seed).unwrap()
        );

        // Idempotent: a second call changes nothing.
        let again = rt
            .block_on(init_account(
                tmp.path(),
                Network::Test,
                &lwd,
                ABANDON_12,
                None,
            ))
            .unwrap();
        assert_eq!(again, ua);
    }
}
