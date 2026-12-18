//! Signing in from another device (OAuth 2.0 Device Authorization Grant,
//! RFC 8628, with PKCE): for a client that can't receive a browser redirect
//! (over SSH, in a container, run by an agent).

use std::time::{Duration, Instant};

use crate::error::Error;
use crate::models::{OAuthDeviceAuthorization, OAuthToken};
use crate::pkce::Pkce;
use crate::resources::OOB_REDIRECT_URI;
use crate::Client;

use super::OAuthFlowError;

/// One device sign-in. [`DeviceFlow::start`] asks the marketplace for a
/// code; show the person [`DeviceFlow::verification_uri`] and
/// [`DeviceFlow::user_code`] (any device will do), then
/// [`DeviceFlow::wait`] polls until they approve. After approving, the page
/// also shows a code to paste back: [`DeviceFlow::finish_with_pasted_code`]
/// trades it at once. Either way gives one token.
#[non_exhaustive]
#[derive(Debug, Clone)]
pub struct DeviceFlow {
    pub client_id: String,
    pub pkce: Pkce,
    pub authorization: OAuthDeviceAuthorization,
    started: Instant,
}

/// What one poll found.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq)]
pub enum DevicePoll {
    /// The person hasn't decided yet: ask again after the interval.
    Pending,
    /// Polling too fast: the interval is now longer (5 seconds, RFC 8628).
    SlowDown,
    /// Approved: the API token.
    Token(OAuthToken),
}

/// Why a device sign-in ended without a token.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum DeviceFlowError {
    #[error("the sign-in was not allowed")]
    Denied,
    #[error("the sign-in code expired before it was approved")]
    Expired,
    #[error(transparent)]
    Api(#[from] Error),
}

impl From<OAuthFlowError> for DeviceFlowError {
    fn from(e: OAuthFlowError) -> Self {
        match e {
            OAuthFlowError::Api(e) => Self::Api(e),
            // Pasted codes carry no state; nothing else produces this.
            OAuthFlowError::StateMismatch => Self::Denied,
        }
    }
}

impl DeviceFlow {
    /// Start a sign-in for `client_name` (shown to the person on the
    /// approval page).
    pub async fn start(client: &Client, client_name: &str, scope: &str) -> Result<Self, Error> {
        let pkce = Pkce::generate();
        let authorization = client
            .oauth()
            .start_device_authorization(client_name, client_name, scope, &pkce.challenge)
            .await?
            .parse()?;
        Ok(Self {
            client_id: client_name.to_string(),
            pkce,
            authorization,
            started: Instant::now(),
        })
    }

    /// The page where the person approves.
    #[must_use]
    pub fn verification_uri(&self) -> &str {
        &self.authorization.verification_uri
    }

    /// The page with the code already filled in (for a link or a QR code).
    #[must_use]
    pub fn verification_uri_complete(&self) -> &str {
        &self.authorization.verification_uri_complete
    }

    /// The code the person checks or types, such as `BCDF-GHJK`.
    #[must_use]
    pub fn user_code(&self) -> &str {
        &self.authorization.user_code
    }

    /// How long to wait between polls (it grows after a `slow_down`).
    #[must_use]
    pub fn interval(&self) -> Duration {
        Duration::from_secs(self.authorization.interval.max(1))
    }

    /// When the codes stop working.
    #[must_use]
    pub fn expires_at(&self) -> Instant {
        self.started + Duration::from_secs(self.authorization.expires_in)
    }

    /// Ask once whether the person has decided.
    pub async fn poll(&mut self, client: &Client) -> Result<DevicePoll, DeviceFlowError> {
        let answer = client
            .oauth()
            .exchange_device_code(
                &self.client_id,
                &self.authorization.device_code,
                &self.pkce.verifier,
            )
            .await;
        match answer {
            Ok(token) => Ok(DevicePoll::Token(token.parse()?)),
            Err(e) => match oauth_error(&e) {
                Some("authorization_pending") => Ok(DevicePoll::Pending),
                Some("slow_down") => {
                    self.authorization.interval += 5;
                    Ok(DevicePoll::SlowDown)
                }
                Some("access_denied") => Err(DeviceFlowError::Denied),
                Some("expired_token") => Err(DeviceFlowError::Expired),
                _ => Err(e.into()),
            },
        }
    }

    /// Poll every [`Self::interval`] until the person approves, denies, or
    /// the codes expire.
    pub async fn wait(&mut self, client: &Client) -> Result<OAuthToken, DeviceFlowError> {
        loop {
            if Instant::now() >= self.expires_at() {
                return Err(DeviceFlowError::Expired);
            }
            tokio::time::sleep(self.interval()).await;
            if let DevicePoll::Token(token) = self.poll(client).await? {
                return Ok(token);
            }
        }
    }

    /// Trade the code the approval page shows for pasting.
    pub async fn finish_with_pasted_code(
        &self,
        client: &Client,
        code: &str,
    ) -> Result<OAuthToken, DeviceFlowError> {
        let token = client
            .oauth()
            .exchange_code(
                &self.client_id,
                code.trim(),
                &self.pkce.verifier,
                OOB_REDIRECT_URI,
            )
            .await?;
        Ok(token.parse()?)
    }
}

/// The RFC 6749 `error` of a 400 from the token endpoint.
fn oauth_error(e: &Error) -> Option<&str> {
    let api = e.api()?;
    if api.status != 400 {
        return None;
    }
    api.message.as_deref()
}
