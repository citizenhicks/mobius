# möbius 0.17.24

The agent can retry an interrupted provider reply from the saved model step without repeating tools that already finished. Provider failures retain their request IDs when available. The coding tool set now uses `apply_patch` for file edits and removes `write_file`.

This release uses `wire-2` for gateway traffic and `storage-2` for durable state.
