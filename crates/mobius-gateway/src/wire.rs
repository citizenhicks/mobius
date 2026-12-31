//! Versioned, bounded JSON frames shared by gateway clients and the server.

mod codec;
pub(crate) use codec::{read_raw_frame, write_raw_frame};
mod connectors;
mod harness;
mod memory;
mod messages;
mod receiver;
mod records;
mod transcript;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::Duration;

use mobius::backend::checkpoint::StreamMetrics;
use mobius::backend::model::provider::{HostedWebSearch, UsageLimit};
use mobius::protocol::{
    Event, FrontendContribution, FrontendPreviewUpdate, FrontendSettingOption,
    FrontendSettingValue, FrontendSymbol, FrontendWidget, MessageTarget, MiddlewareFeature,
    ModelChoice, Op, SessionConfiguredEvent, SessionFileLimits, SessionFileRecord,
    SessionFileReference, Submission, TokenUsage, ToolDiscoveryMode,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_tungstenite::tungstenite::error::Error as WebSocketError;

use crate::{Error, Result};

pub(crate) use self::codec::validate_versions;
pub use self::codec::{FrameReader, read_frame, validate_wire, write_frame};
pub(crate) use self::codec::{
    SharedFrame, encode_bounded_frame, read_frame_with_limit, websocket_error, write_encoded,
};
pub use self::connectors::*;
pub use self::harness::*;
pub use self::memory::*;
pub use self::messages::{
    ClientFrame, ClientMessage, GatewayResponseError, ReplacementCredential, ServerFrame,
    ServerMessage,
};
pub use self::receiver::*;
pub use self::records::*;
pub use self::transcript::*;
pub use mobius::backend::checkpoint::{RunStats, RunSummary};

mod base64_bytes {
    use base64::Engine as _;
    use serde::{Deserialize as _, Deserializer, Serializer};

    pub(super) fn serialize<S>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&base64::engine::general_purpose::STANDARD.encode(bytes))
    }

    pub(super) fn deserialize<'de, D>(deserializer: D) -> Result<Vec<u8>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let encoded = String::deserialize(deserializer)?;
        base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(serde::de::Error::custom)
    }
}

mod desktop_bytes {
    use base64::Engine as _;
    use serde::{Deserialize as _, Deserializer, Serializer};

    pub(super) fn serialize<S>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        super::base64_bytes::serialize(bytes, serializer)
    }

    pub(super) fn deserialize<'de, D>(deserializer: D) -> Result<Vec<u8>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let encoded = String::deserialize(deserializer)?;
        if encoded.len() > super::MAX_DESKTOP_CHUNK_BYTES.div_ceil(3) * 4 {
            return Err(serde::de::Error::custom(
                "desktop data exceeds its chunk limit",
            ));
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(serde::de::Error::custom)?;
        if bytes.is_empty() || bytes.len() > super::MAX_DESKTOP_CHUNK_BYTES {
            return Err(serde::de::Error::custom(
                "desktop data must be 1–16384 bytes",
            ));
        }
        Ok(bytes)
    }
}

pub use mobius::contract::WIRE;
/// Maximum raw RFB payload in one desktop data frame.
pub const MAX_DESKTOP_CHUNK_BYTES: usize = 16 * 1024;
/// The largest file read one request may ask for, stored or workspace.
pub use mobius::backend::session_files::MAX_READ_CHUNK_BYTES;
/// Maximum encoded JSON payload accepted in one frame.
pub const MAX_FRAME_BYTES: usize = 50 * 1024 * 1024;
/// Maximum encoded authentication frame, and the first encrypted WebSocket record.
pub(crate) const MAX_PRE_AUTH_FRAME_BYTES: usize = 4 * 1024;
pub(crate) const WRITE_TIMEOUT: Duration = Duration::from_secs(30);

#[cfg(test)]
mod tests;
