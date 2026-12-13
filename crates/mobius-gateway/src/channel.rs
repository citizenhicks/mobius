//! Pinned, post-quantum TLS 1.3 inside the relayed WebSocket.

pub(crate) use mobius::protocol::tls as policy;
mod stream;
pub(crate) mod tls;

#[cfg(test)]
use stream::byte_stream;
pub(crate) use stream::{
    CloseSignal, Identity, byte_stream_with_close_signal, connect, credential_key, finish_probe,
    verify_gateway, websocket_config,
};

pub(crate) const SUBPROTOCOL: &str = "mobius-wire-4-pq";

#[cfg(test)]
mod tests;
