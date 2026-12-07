# möbius 0.18.0-rc.1

This first nightly candidate updates certificate verification and TLS negotiation for outbound connections. Hosted gateway connections require post-quantum key exchange. Interrupted chat deletions can now recover on restart.

The matching gateway uses wire-3 and storage-3. Test with a fresh state directory and matching clients. Keep the previous gateway binary and its state together for rollback. See the [gateway contract](https://github.com/citizenhicks/mobius/blob/mobius-v0.18.0-rc.1/crates/mobius-gateway/CONTRACTS.md).
