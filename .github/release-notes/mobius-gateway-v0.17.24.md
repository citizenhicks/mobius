# möbius gateway 0.17.24

Upgrade clients and gateway together to `wire-2`. Existing 0.17.23 installations require an offline conversion to `storage-2` before startup. [Gateway upgrade instructions](https://github.com/citizenhicks/mobius/blob/mobius-gateway-v0.17.24/crates/mobius-gateway/README.md#release-contracts).

A provider error notice can now offer a retry for a specific failed model step. The gateway records the failure so clients can request the retry after a restart. Gateway binary packages include a checksum-verified tunnel helper.
