//! `owallet authorize` — link the current wallet to Overpay.
//!
//! Signs in the way you would on a TV (OAuth 2.0 Device Authorization
//! Grant with PKCE, issue #442): Overpay gives this process a link and a
//! short code, the person approves on overpay.com from any device, and we
//! poll until the approval arrives. Nothing listens on localhost, so it
//! works over SSH, in a container or VM, and when an agent runs owallet.
//! The approval page also shows a code the person can paste here instead;
//! whichever arrives first wins.

use overpay_sdk::flows::{DeviceFlow, DeviceFlowError};
use owallet_crypto::{derive_from_mnemonic, Mnemonic, PrivateKey, EVM_HD_PATH};
use owallet_db::default_db_path;
use tokio::sync::mpsc;

use super::overpay::{block_on, client as overpay_client, host_key};
use super::{open_unlock, CmdError, Result};

/// The name the approval page shows ("Allow owallet?").
const CLIENT_NAME: &str = "owallet";

pub fn run() -> Result<()> {
    let db = open_unlock(&default_db_path())?;
    let npub = db
        .read_default_npub()?
        .ok_or_else(|| CmdError::BadInput("no default wallet — run `owallet select`".into()))?;
    let seed = db
        .read_seed(&npub)?
        .ok_or_else(|| CmdError::NotFound(npub.clone()))?;
    let sk = derive_private_key(&seed)?;
    drop(seed);

    let overpay = overpay_client()?;
    let host = host_key();

    block_on(async move {
        let sdk = overpay.sdk();
        let mut flow = DeviceFlow::start(sdk, CLIENT_NAME, "wallet").await?;
        let link = overpay.to_public_url(flow.verification_uri_complete());
        let page = overpay.to_public_url(flow.verification_uri());
        let minutes = flow.authorization.expires_in.div_ceil(60);

        println!("To link this wallet to your Overpay account, open this link on any device:");
        println!();
        println!("  {link}");
        println!();
        println!(
            "and check that it shows the code {}. (Or go to {page} and type the code.)",
            flow.user_code()
        );
        println!(
            "The code works for {minutes} minutes. This finishes by itself once you choose Allow."
        );
        println!("If it doesn't, paste the code the page shows here and press Enter.");
        // A browser on this machine helps when there is one; over SSH or in
        // a container it simply doesn't open. Detached, so a blocking opener
        // never holds the runtime.
        let _ = open::that_detached(&link);

        let mut pasted = spawn_paste_reader();
        let token = loop {
            tokio::select! {
                polled = flow.wait(sdk) => break polled.map_err(sign_in_error)?,
                Some(code) = pasted.recv() => {
                    match flow.finish_with_pasted_code(sdk, &code).await {
                        Ok(token) => break token,
                        Err(DeviceFlowError::Api(e)) if e.status() == Some(400) => {
                            eprintln!(
                                "That code didn't work (it may be mistyped, used, or older than 5 \
                                 minutes). Still waiting for the approval; paste it again if you like."
                            );
                        }
                        Err(e) => return Err(sign_in_error(e)),
                    }
                }
            }
        };
        db.write_token(&npub, &host, &token.access_token, "overpay-oauth")?;

        // Confirm by fetching the account; cache the username for offline view.
        let info = overpay
            .account(owallet_overpay::Auth::Bearer(&token.access_token))
            .await?;
        if let Some(u) = info.username.as_ref() {
            db.cache_wallet_username(&npub, u)?;
        }

        println!("Authorized {npub}");
        if let Some(u) = info.username.as_deref() {
            println!("  linked to Overpay user: {u}");
        }
        if let Some(n) = info.account_number.as_deref() {
            println!("  account number:        {n}");
        }
        drop(sk); // explicit final drop — key zeroized
        Ok(())
    })
}

fn sign_in_error(e: DeviceFlowError) -> CmdError {
    match e {
        DeviceFlowError::Api(e) => CmdError::Overpay(e),
        DeviceFlowError::Denied => CmdError::SignIn(
            "you chose Don't allow on Overpay; run `owallet authorize` again to link".into(),
        ),
        DeviceFlowError::Expired => CmdError::SignIn(
            "the code expired before it was approved; run `owallet authorize` again".into(),
        ),
        other => CmdError::SignIn(other.to_string()),
    }
}

fn derive_private_key(seed: &str) -> Result<PrivateKey> {
    if seed.split_whitespace().count() >= 12 {
        let m = Mnemonic::parse(seed)?;
        Ok(derive_from_mnemonic(&m, EVM_HD_PATH)?)
    } else {
        Ok(PrivateKey::from_hex(seed)?)
    }
}

// ---- Pasted code (when the approval can't be heard by polling) ----

/// Read pasted codes from stdin, one per line. A plain std thread (not
/// spawn_blocking) so a read still pending on stdin never holds the process
/// open; EOF (no terminal attached, as under an agent) just ends the
/// reader and leaves polling to finish.
fn spawn_paste_reader() -> mpsc::UnboundedReceiver<String> {
    let (tx, rx) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut line = String::new();
        loop {
            line.clear();
            match stdin.read_line(&mut line) {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
            match parse_pasted(&line) {
                Some(code) => {
                    if tx.send(code).is_err() {
                        return;
                    }
                }
                None if line.trim().is_empty() => {}
                None => eprintln!(
                    "That doesn't look like the code from the Overpay page. Copy the whole code \
                     shown under \"Still waiting there?\" and paste it here."
                ),
            }
        }
    });
    rx
}

/// What the person pasted, if it can be a code from the approval page: one
/// word, no spaces, quotes trimmed. The short sign-in code (BCDF-GHJK) is
/// what the person types on the page, not here, so it is refused.
fn parse_pasted(input: &str) -> Option<String> {
    let text = input.trim().trim_matches(|c| c == '"' || c == '\'');
    let looks_like_code = text.len() >= 16 && !text.chars().any(char::is_whitespace);
    looks_like_code.then(|| text.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_a_pasted_code() {
        assert_eq!(
            parse_pasted("  DLObtVIH_BvlHcLzngjMxyz\n").as_deref(),
            Some("DLObtVIH_BvlHcLzngjMxyz")
        );
        assert_eq!(
            parse_pasted("'DLObtVIH_BvlHcLzngjMxyz'").as_deref(),
            Some("DLObtVIH_BvlHcLzngjMxyz")
        );
    }

    #[test]
    fn refuses_the_short_sign_in_code_and_junk() {
        assert_eq!(parse_pasted("BCDF-GHJK"), None);
        assert_eq!(parse_pasted("hello there friend, hi"), None);
        assert_eq!(parse_pasted(""), None);
    }
}
