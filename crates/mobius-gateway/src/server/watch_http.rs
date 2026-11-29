//! The gateway's webhook listener and local event entry point.
mod ingress;
mod payload;
mod verify;

pub(super) use ingress::{emit, presets, serve, valid};

#[cfg(test)]
mod tests;
