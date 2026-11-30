//! SIP signaling and fax media with thread-confined native ownership.

#![deny(unsafe_op_in_unsafe_fn)]

mod fax;
mod g711;
mod logging;
mod nat;
mod network;
mod playout;
pub use playout::{DEFAULT_AUDIO_PLAYOUT_DELAY_MS, validate_audio_playout_delay};
mod recovery;
pub use recovery::*;
mod sdp;
mod sip;
mod tls;
pub use fax::{
    AudioFax, FRAME_SAMPLES, FaxEvent, FaxFailure, FaxStage, IfpPacket, PacketFax, PageProgress,
    TransferStats,
};
pub use g711::G711;
pub use sip::{
    Account, AdmissionRequest, CallLimits, ListenerConfig, Mode, ReceiveConfig, ReceiveEvent,
    ReceiveState, SendRequest, SendUpdate, ServiceAccount, ServiceOptions, ServiceSend,
    SignalingTransport, SipService, send,
};

/// Failures are categorised at their source so callers (and the service's
/// retry policy) never have to interpret message text. `Display` stays
/// suitable for showing to a user.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Io(#[from] std::io::Error),
    /// Catch-all for SIP/SDP protocol and native-stack failures without a
    /// more specific category below.
    #[error("SIP: {0}")]
    Sip(String),
    #[error("Fax cancelled")]
    Cancelled,
    #[error(transparent)]
    Fax(#[from] FaxFailure),
    #[error("SpanDSP: {0}")]
    Dsp(#[from] spandsp::error::SpanDspError),
    #[error("{0}")]
    Invalid(String),
    /// The registrar refused the account's credentials (SIP 401, 403 or 407).
    /// Retrying unchanged credentials cannot succeed and may trip a ban.
    #[error("SIP: Registration failed: {code} {reason}")]
    Authentication { code: u16, reason: String },
    /// The registrar answered REGISTER with another final failure status,
    /// e.g. a transient 503.
    #[error("SIP: Registration failed: {code} {reason}")]
    RegistrationRejected { code: u16, reason: String },
    /// The server certificate (or the local trust store) was not acceptable.
    #[error("SIP: {0}")]
    Certificate(String),
    /// Any other TLS failure: protocol errors, alerts, a closed session.
    #[error("SIP: {0}")]
    Tls(String),
    /// The signaling or media path is gone or unusable: closed transports,
    /// vanished local addresses, unreachable peers.
    #[error("SIP: {0}")]
    Network(String),
    /// An expected answer or media did not arrive in time.
    #[error("SIP: {0}")]
    Timeout(String),
}

impl Error {
    /// `std::io::Error` is not `Clone`, yet one connection failure has to be
    /// reported to every call that depended on it. Keeps the category.
    pub(crate) fn replicate(&self) -> Self {
        match self {
            Self::Io(error) => Self::Io(std::io::Error::new(error.kind(), error.to_string())),
            Self::Sip(text) => Self::Sip(text.clone()),
            Self::Cancelled => Self::Cancelled,
            Self::Fax(failure) => Self::Fax(failure.clone()),
            Self::Dsp(error) => Self::Sip(format!("SpanDSP: {error}")),
            Self::Invalid(text) => Self::Invalid(text.clone()),
            Self::Authentication { code, reason } => Self::Authentication {
                code: *code,
                reason: reason.clone(),
            },
            Self::RegistrationRejected { code, reason } => Self::RegistrationRejected {
                code: *code,
                reason: reason.clone(),
            },
            Self::Certificate(text) => Self::Certificate(text.clone()),
            Self::Tls(text) => Self::Tls(text.clone()),
            Self::Network(text) => Self::Network(text.clone()),
            Self::Timeout(text) => Self::Timeout(text.clone()),
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;
