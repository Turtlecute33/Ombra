use std::fmt::Formatter;
use std::io;
use std::time::Instant;

use obscuravpn_api::{ClientError, cmd::ApiErrorKind};
use serde::{Deserialize, Serialize};
use strum::IntoStaticStr;
use thiserror::Error;

use crate::config::ConfigSaveError;
use crate::quicwg::QuicWgConnectError;

use crate::network_config::NetworkConfigError;

/// High-level connection error codes, which are actionable for frontends.
/// Actionable means any of:
/// - Useful to trigger specific frontend behavior (e.g. control flow branches)
/// - Correlates with specific error messages shown to users
///
/// All remaining errors are mapped to the `Other` variant.
/// Make sure `obscura-ui/src/translations/en.json` contains an entry for each variant.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, IntoStaticStr, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[strum(serialize_all = "camelCase")]
pub enum ConnectErrorCode {
    AccountExpired,
    ApiError,
    ApiRateLimitExceeded,
    ApiUnreachable,
    InvalidAccountId,
    /// Ombra patch P53: the hosting rules leave no relay and exit pair, or the API answered with a server that breaks them.
    NoAllowedServer,
    NoInternet,
    NoLongerSupported,
    NoRelay,
    NoSlotsLeft,
    NotLoggedIn,
    Other,
    /// Speed mode (Ombra patch P5): the exit did not answer the WireGuard handshake over UDP in about 5 s.
    UdpHandshakeFailed,
}

impl ConnectErrorCode {
    pub fn as_static_str(&self) -> &'static str {
        self.into()
    }
}

impl From<&TunnelConnectError> for ConnectErrorCode {
    fn from(err: &TunnelConnectError) -> Self {
        use ApiErrorKind::*;
        tracing::info!(message_id = "qwt58GUq", "deriving connect error code for {}", err);
        match err {
            TunnelConnectError::ApiError(err) => match err {
                ApiError::NotLoggedIn => Self::NotLoggedIn,
                ApiError::ApiClient(err) => match err {
                    ClientError::ApiError(err) => match err.body.error {
                        AccountExpired {} => Self::AccountExpired,
                        InvalidAccountId {} => Self::InvalidAccountId,
                        NoLongerSupported {} => Self::NoLongerSupported,
                        TunnelLimitExceeded {} => Self::NoSlotsLeft,
                        RateLimitExceeded { pow_challenge: _ } => Self::ApiRateLimitExceeded,
                        AllFriendCodesClaimed {}
                        | AlreadyReferred {}
                        | AssociateAccountConflict {}
                        | BadRequest {}
                        | IneligibleForReferral {}
                        | InternalError {}
                        | InvalidReferralCode {}
                        | LightningTopUpNotFound {}
                        | MiscUnauthorized {}
                        | MissingOrInvalidAuthToken {}
                        | MoneroTopUpNotFound {}
                        | NoApiRoute {}
                        | NoMatchingExit {}
                        | NnnAlreadySubmitted {}
                        | NnnShareNotFound {}
                        | NnnSubmissionsClosed {}
                        | NnnUnavailable {}
                        | PayloadTooLarge {}
                        | SaleNotFound {}
                        | SignupLimitExceeded { pow_challenge: _ }
                        | WgKeyRotationRequired {}
                        | Unknown(_) => Self::ApiError,
                    },
                    ClientError::ProofOfWork(_) | ClientError::ProofOfWorkTimeout => Self::ApiRateLimitExceeded,
                    ClientError::RequestExecError(_) => Self::ApiUnreachable,
                    ClientError::ResponseTooLarge | ClientError::InvalidHeaderValue | ClientError::Other(_) | ClientError::ProtocolError(_) => {
                        Self::Other
                    }
                },
            },
            TunnelConnectError::NoAllowedServer => Self::NoAllowedServer,
            TunnelConnectError::NoInternet => Self::NoInternet,
            TunnelConnectError::UdpHandshakeFailed => Self::UdpHandshakeFailed,
            TunnelConnectError::RelaySelection(RelaySelectionError::NoSuccess | RelaySelectionError::NoMatchingRelay) => Self::NoRelay,
            TunnelConnectError::NetworkConfig(_)
            | TunnelConnectError::NoExit
            | TunnelConnectError::SetOsNetworkConfig
            | TunnelConnectError::TunnelConnect(_)
            | TunnelConnectError::InvalidTunnelId
            | TunnelConnectError::UnexpectedRelay
            | TunnelConnectError::UnexpectedTunnelKind
            | TunnelConnectError::UnexpectedInternalTunnelLifecycleState
            | TunnelConnectError::RelaySelection(_)
            | TunnelConnectError::ConfigSave(_) => Self::Other,
        }
    }
}

#[derive(Debug, Error)]
pub enum TunnelConnectError {
    #[error("tunnel creation: {0}")]
    ApiError(#[from] ApiError),
    #[error("failed to save config file")]
    ConfigSave(#[from] ConfigSaveError),
    #[error("api returned invalid tunnel id")]
    InvalidTunnelId,
    #[error("could not construct network config: {0}")]
    NetworkConfig(#[from] NetworkConfigError),
    /// Ombra patch P53.
    #[error("no relay and exit pair fits the hosting rules")]
    NoAllowedServer,
    #[error("No matching exit.")]
    NoExit,
    #[error("No internet.")]
    NoInternet,
    #[error("relay selection failed: {0}")]
    RelaySelection(#[from] RelaySelectionError),
    #[error("failed to set os network config")]
    SetOsNetworkConfig,
    #[error("tunnel connect: {0}")]
    TunnelConnect(#[from] QuicWgConnectError),
    #[error("tunnel is in unexpected internal lifecycle state")]
    UnexpectedInternalTunnelLifecycleState,
    #[error("api returned unexpected relay")]
    UnexpectedRelay,
    #[error("api returned unexpected tunnel kind")]
    UnexpectedTunnelKind,
    #[error("no WireGuard handshake over UDP")]
    UdpHandshakeFailed,
}

#[derive(Debug, Error)]
pub enum ApiError {
    #[error(transparent)]
    ApiClient(ClientError),
    #[error("not logged in")]
    NotLoggedIn,
}

/// Drops the response body of a `ProtocolError` and the values in its JSON error (Ombra patch P3). An answer that does
/// not decode can hold the account number, a token or tunnel addresses, and these errors go into logs.
impl From<ClientError> for ApiError {
    fn from(mut error: ClientError) -> Self {
        if let ClientError::ProtocolError(protocol_error) = &mut error {
            protocol_error.raw.clear();
            if let Some(json_error) = protocol_error.source.downcast_ref::<serde_json::Error>() {
                protocol_error.source = anyhow::anyhow!(crate::manager_cmd::redacted_json_error(json_error));
            }
        }
        Self::ApiClient(error)
    }
}

#[derive(Debug, Error)]
pub enum ConfigDirtyOrApiError {
    #[error(transparent)]
    ApiError(#[from] ApiError),
    #[error(transparent)]
    ConfigDirty(#[from] ConfigDirty),
}

#[derive(Debug, Error)]
pub struct ConfigDirty;

impl std::fmt::Display for ConfigDirty {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "config not saved to file")
    }
}

impl ApiError {
    pub fn api_error_kind(&self) -> Option<&obscuravpn_api::cmd::ApiErrorKind> {
        if let Self::ApiClient(ClientError::ApiError(error)) = self {
            return Some(&error.body.error);
        }
        None
    }
}

#[derive(Debug, Error)]
pub enum RelaySelectionError {
    #[error("all relay connections failed")]
    NoSuccess,
    #[error("no relay matches the relay selector")]
    NoMatchingRelay,
    #[error("quic setup: {0}")]
    QuicSetup(anyhow::Error),
    #[error("udp socket setup: {0}")]
    UdpSetup(io::Error),
}

#[derive(Debug, Error)]
pub struct ErrorAt<T: std::error::Error> {
    pub error: T,
    pub at: Instant,
}

impl<T: std::error::Error> From<T> for ErrorAt<T> {
    fn from(error: T) -> Self {
        Self { error, at: Instant::now() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relay_selector_without_match_is_no_relay() {
        let error = TunnelConnectError::RelaySelection(RelaySelectionError::NoMatchingRelay);
        assert_eq!(ConnectErrorCode::from(&error), ConnectErrorCode::NoRelay);
    }

    #[test]
    fn udp_handshake_failure_has_its_own_code() {
        let code = ConnectErrorCode::from(&TunnelConnectError::UdpHandshakeFailed);
        assert_eq!(code, ConnectErrorCode::UdpHandshakeFailed);
        assert_eq!(serde_json::to_value(code).unwrap(), serde_json::json!("udpHandshakeFailed"));
        assert_eq!(code.as_static_str(), "udpHandshakeFailed");
    }

    #[test]
    fn hosting_rules_without_a_pair_have_their_own_code() {
        let code = ConnectErrorCode::from(&TunnelConnectError::NoAllowedServer);
        assert_eq!(code, ConnectErrorCode::NoAllowedServer);
        assert_eq!(serde_json::to_value(code).unwrap(), serde_json::json!("noAllowedServer"));
        assert_eq!(code.as_static_str(), "noAllowedServer");
    }
}
