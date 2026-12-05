# Gateway wire and storage contracts

Storage-3 is a clean cutoff. A gateway with storage-2 cannot open a storage-3 volume, and this release refuses storage-2. Provision the new state and pair devices before directing traffic to it. A rollback requires the matching binary and its matching pre-cutover volume.

The public contracts are **wire-3** for gateway communication and **storage-3**
for durable state. The frame carries the numeric `wire` field. Wire covers the
encrypted WebSocket and direct connections, gateway operations and events,
and the Mobius-owned interfaces used by clients, relays and provider adapters.
A provider's upstream API version is independent.

Storage covers gateway configuration, chat specifications, Bot catalogs and run
history, checkpoints and journals. A mismatched store must be rejected before
writers start. Keep the independently openable stores identifiable.

Assign each number once during release preparation. Feature commits record a
pending break and the released peer or store that would fail. Use a disposable
state directory for development builds with a pending break. Keep Wire when old
and new peers can use their shared operations in both directions. Advertise new
operations before use and send optional events only to interested connections.
Keep Storage when existing state retains its meaning and older writers are safe.
A release can change either, both or neither. Check the previous released
artifacts against the candidate, including refusal before writes for an
incompatible store. Pre-1.0 runtimes implement only the current pair.

## Checking consumers

Run `python3 .github/sync-gateway-contract.py --check --swift apps/macos/platform/desktop/GatewayWire.swift` from the framework. Add `--ios <iOS checkout>` and `--cloud <Cloud ingress.ts>` to check the private consumers in the same pass. Omit `--check` to regenerate them. Each consumer qualifies against a pinned framework revision.

The check covers the wire revision, pairing prefix and WebSocket subprotocol, WebSocket message ceiling, TLS policy snapshots and record sizes, application frame ceiling, desktop, dictation and file-read chunks, and the webhook body limit. The mobile bridge's 16-bit count is an ABI constraint. Release-specific storage transitions and negotiated upload chunk sizes come from release manifests and gateway responses, respectively.

## Historical upgrade from 0.17.23 to 0.17.24

Version 0.17.24 requires wire-2 because a Bot catalog can contain the new
`cross` and `pill` shapes. Storage-2 covers these persisted shapes and the
saved `failed_reply` checkpoint field. Clients and gateways must upgrade together.

To convert a stopped 0.17.23 gateway, first verify an independent backup of its
entire state directory. Work on a copy. In `gateway.toml`, change the top-level
`storage` from 1 to 2. For each existing `bots.sqlite3` and `checkpoints.sqlite3`,
verify its `PRAGMA application_id` is `0x4d424254` (Bots) or `0x4d424350`
(checkpoints) and its `PRAGMA user_version` is 1, then set
`PRAGMA user_version = 2` in that database. Preserve all other files and records.
Run `mobius-gateway check-config --state-dir <copy>` with 0.17.24 and verify the
gateway starts and opens the expected Bots and sessions before switching state.
To roll back, stop the gateway and restore the complete 0.17.23 backup.

## Client requests and recovery

An error notice with a `reply_retry` field advertises `retry_reply` for its specific
failed model step. The authenticated client submits the step ID with a fresh
submission ID. The session claims the checkpoint before starting the model.
A subsequent failed attempt links to the previous step through `retry_of`.

Authenticated clients may send `set_notifications` with a request ID and a `disabled` array
containing `sessions` and/or `bots` to suppress unsolicited catalog updates. An empty array
restores them. Preferences last for that connection; initial and recovery `ready` snapshots,
explicit responses, approvals, and session events remain mandatory. Provider command clients
use these exclusions while awaiting their responses.

`ready` and `gateway_configured` carry `revisions`, a content hash of each `config`, `bots`,
`sessions`, and `harnesses` section. Each connection receives only the sections it does not already hold: those
equal to what it last received, or to the `known` revisions and `skip` list of the optional
`catalog` hint in its `authenticate`, arrive empty and are named in `omitted`, so a client keeps
its own copy of them. A Bot catalog broadcast the connection already holds is not repeated, and
unsolicited session catalog updates arrive as `sessions_changed`: the whole ordered catalog,
unchanged chats as bare IDs, with the new `revision`. `select_session` selects a chat for file,
history, and workspace requests without replay or live events.
`get_git_diff` with `totals: true` answers `git_diff_totals` with Git's own `--numstat` line counts
(untracked files included for the unstaged scope), not the size-limited display diff.

Full session request queues reject new external work with `server_busy` before accepting it;
clients may retry that rejection with backoff. Internal shutdown, accounting, and routine
delivery still wait for capacity. Each frame write has a 30-second deadline; failed or cancelled
writes invalidate the client writer, and server write failures close the connection. Reconnect
using the last received sequence; do not blindly resubmit a mutation after losing its response.
Immutable agent-event frames share their validated JSON bytes across replay and subscribers.
The replay budget charges both event data and cached bytes; an event that exceeds that budget
is delivered live and remains recoverable from the durable journal.
