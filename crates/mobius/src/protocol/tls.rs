//! TLS policy for Mobius peers and third-party connections.
/// Authenticated, pure-preferred TLS for third-party services.
pub mod external;
mod policy;

pub use policy::{
    PROVIDER, client_builder, client_config, managed_roots, server_builder,
    server_builder_with_provider,
};
