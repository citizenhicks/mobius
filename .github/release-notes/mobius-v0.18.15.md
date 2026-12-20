# mobius 0.18.15

Isolates cross-model compaction instructions from actor tool prompts: `PromptSection::with_portable_compaction(bool)` opts base instructions in while keeping actor tool manuals excluded from cross-model compaction writers by default, exposed via `ModelContext::portable_compaction_instructions()`.
