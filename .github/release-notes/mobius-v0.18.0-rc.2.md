# möbius 0.18.0-rc.2

Bash now waits up to 12 seconds by default. A longer command continues in the background and returns a command ID so the Bot can keep working. Callers can still set an explicit wait or request an immediate background start.

Registering the first chat provider creates the built-in `@mobius` Bot. On a fresh gateway it has full access, shell and file tools, context compaction and model-requested handoff. Run a task noninteractively with `mobius run task.md`, or pass a Bot handle explicitly. Existing Bots keep their saved settings.
