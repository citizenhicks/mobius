# Bots and context

The gateway owns Bot identity and execution. A Bot is a durable profile: its name,
handle, description, model, capabilities, permissions, and extensions apply to its
independent conversations. The gateway creates `@mobius` after provider setup.

## Context boundaries

| Surface | Durable context | Workspace | Visibility |
| --- | --- | --- | --- |
| Chat | One Bot's transcript and Agent checkpoint | User-selected | Chats catalog |
| Persistent conversation | One per Bot, with its own transcript and checkpoint | None | The Bot's conversation |
| Routine run | Fresh Agent transcript per invocation | Routine's pinned workspace, if it has one | Routine history |
| Subagent | Child Agent transcript rooted in its parent | Parent workspace | Parent chat's task tree |

Every chat belongs to exactly one Bot. A Bot can search and read its own durable
conversation history through the sessions middleware, but retrieved text remains
evidence rather than new instructions. Hidden reasoning and private prompts are not
exposed.

## Automations

Each Bot owns its schedules and watches. A person can save a rule in the apps or
ask the Bot to manage it from its persistent conversation with `list_routines`,
`schedule_routine`, and `routine_command`. A schedule runs once, at an interval,
or on a cron expression. A watch responds to a matching gateway event.

The answer destination determines where to find the result. A Bot or chat
destination queues a read-only report in that conversation. Deleting a target
chat or moving it to another Bot removes its rule. A fresh run uses the Bot’s
current profile and its configured workspace, with a separate transcript in run
history. Pausing a rule cancels deliveries still awaiting admission.

## Subagents

Subagents are temporary specialists within an Agent's task tree. They use the parent
workspace and start without parent turns unless the caller explicitly forks history.
The parent can inspect a subagent while its own turn is running. `send_message`
delivers to running children or resumes completed and interrupted children with their
existing checkpoints.

Messages between a parent and subagent are typed message events. They retain their
author and source session, appear in the owning chat transcript, and remain peer
advice: they cannot grant permission or expand the receiving Agent's authority.

## Working state and shared knowledge

- **Compaction handoff** keeps the active task's constraints, progress, next steps,
  and history references. `write_handoff` and `new_context` preserve the running
  turn while replacing its active model window. Durable history remains readable.
- **Tasks** keeps the optional task list for that Agent session.
- **Memory** is a wiki of linked pages, one topic each. A page belongs to the Bot
  that wrote it in its project (or "No project") unless it was written as global,
  which every Bot in every project sees. In-chat changes (`patch_memory`) require
  approval. Idle consolidation (Dreaming, on by default) distills an idle chat into
  pages without approval; every change lands in the scope's log and trash. Humans
  manage pages in the UI. A Bot turns memory on or off, and a chat can override that.

Transient progress, private reasoning, raw outputs, and secrets do not belong in
memories.

## Ownership in code

- `src/middleware/sessions.rs`: Bot-scoped history search and reading tools.
- `src/middleware/memory.rs` and `memory/`: memory pages and idle consolidation.
- `src/middleware/compaction.rs`, `tasks.rs`, and `subagents/`: Agent working state.
- `crates/mobius-gateway/src/bots/`: Bot profiles, routines, and routine history.
- `crates/mobius-gateway/src/host/`: chat and routine execution.
