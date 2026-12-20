use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;

use super::{Compaction, apply_compaction, text};
use crate::backend::model::{
    ModelInput, ModelRequest, PromptCacheIdentity, ToolDefinition, internal_user_message,
    prompt_cache_key, tool_output,
};
use crate::middleware::tools::{Catalog, Tool, ToolContext, ToolExposure};
use crate::middleware::{ModelContext, PostToolUseContext};
use crate::protocol::{
    EventMsg, MessageDelivery, ToolCallBeginEvent, ToolCallEndEvent, internal_message_kind,
    is_internal_message, message_metadata, tool_complete_boundaries,
};
use crate::{BoxFuture, Error, Result};

/// Requests for one checkpoint before an unusable response fails the turn.
const HANDOFF_ATTEMPTS: usize = 2;
const NOTES: &str = "handoff_notes";
const REQUEST: &str = "handoff_request";

pub(super) fn register(catalog: &mut Catalog, allow: bool) -> Result<()> {
    for write in [true, false] {
        catalog.register(Arc::new(HandoffTool { write, allow }))?;
    }
    Ok(())
}

struct HandoffTool {
    write: bool,
    allow: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteNotes<'a> {
    notes: &'a str,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewContext {}

impl Tool for HandoffTool {
    fn definition(&self) -> &Arc<ToolDefinition> {
        if self.write {
            &text::DEFINITION.write_handoff.tool
        } else {
            &text::DEFINITION.new_context.tool
        }
    }

    fn exposure(&self) -> ToolExposure {
        ToolExposure::Direct
    }

    fn call(
        &self,
        _context: ToolContext,
        arguments: Value,
    ) -> BoxFuture<'_, Result<crate::protocol::ToolResponse>> {
        Box::pin(async move {
            if !self.allow {
                return Err(Error::Tool(
                    text::DEFINITION.message_disabled.as_str().into(),
                ));
            }
            if self.write {
                let args = WriteNotes::deserialize(&arguments)?;
                validate_notes(args.notes)?;
                Ok(text::DEFINITION.handoff_saved_result.as_str().into())
            } else {
                let _: NewContext = serde_json::from_value(arguments)?;
                Ok(text::DEFINITION.handoff_requested_result.as_str().into())
            }
        })
    }
}

fn validate_notes(notes: &str) -> Result<()> {
    if notes.trim().is_empty() {
        return Err(Error::Tool(
            text::DEFINITION.message_empty_notes.as_str().into(),
        ));
    }
    Ok(())
}

fn checkpoint_note(
    mut calls: Vec<crate::protocol::ToolCall>,
) -> Result<(crate::protocol::ToolCall, Value)> {
    let call = match calls.pop() {
        Some(call) if calls.is_empty() && &*call.name == "write_handoff" => call,
        Some(_) | None => {
            return Err(Error::Provider(
                text::DEFINITION.message_one_handoff_call.as_str().into(),
            ));
        }
    };
    let notes = WriteNotes::deserialize(&call.arguments)?.notes;
    validate_notes(notes)?;
    let note = note_message(notes);
    Ok((call, note))
}

pub(super) fn is_control(item: &Value) -> bool {
    matches!(internal_message_kind(item), Some(NOTES | REQUEST))
}

fn note_message(notes: &str) -> Value {
    internal_user_message(
        NOTES,
        &format!("{}\n\n{notes}", text::DEFINITION.prompt_restored),
    )
}

pub(super) fn post_tool(context: &mut PostToolUseContext<'_>) -> Result<()> {
    if context.result().is_error {
        return Ok(());
    }
    if &*context.call.name == "write_handoff" {
        let notes = WriteNotes::deserialize(&context.call.arguments)?.notes;
        context.push_input(note_message(notes));
    } else if &*context.call.name == "new_context" {
        context.push_input(internal_user_message(
            REQUEST,
            &text::DEFINITION.handoff_requested_context,
        ));
    }
    Ok(())
}

/// Compacts past the token threshold or on a model request; returns the input tokens left.
pub(super) async fn prepare(context: &mut ModelContext<'_>, policy: &Compaction) -> Result<i64> {
    if !policy.allow_model_compaction {
        context.available_tools.remove("new_context");
        context.available_tools.remove("write_handoff");
    }
    // Requests belong to their originating turn; a failed reset must not replay on later turns.
    let requested = policy.allow_model_compaction && requested_in_active_turn(context.input());
    let switching = switching(context);
    let threshold = if switching {
        context
            .context_window
            .saturating_sub(policy.reserve(context.context_window))
            .max(1)
    } else {
        policy.trigger_tokens(context.context_window)
    };
    let observed = observed_tokens(context, switching);
    if !requested && observed < threshold {
        return Ok(observed);
    }
    compact(context, policy, switching).await?;
    Ok(context.estimated_input_tokens())
}

/// Compacts a chat that sat idle, when it still holds enough context to be worth it.
pub(super) async fn idle(context: &mut ModelContext<'_>, policy: &Compaction) -> Result<()> {
    let switching = switching(context);
    if observed_tokens(context, switching) < policy.idle_min_tokens {
        return Ok(());
    }
    compact(context, policy, switching).await
}

fn switching(context: &ModelContext<'_>) -> bool {
    !context
        .model
        .same_context_model(context.context_provider, context.provider)
}

fn observed_tokens(context: &ModelContext<'_>, switching: bool) -> i64 {
    context.estimated_input_tokens().max(if switching {
        0
    } else {
        context.last_usage.map_or(0, |usage| usage.input_tokens)
    })
}

async fn compact(
    context: &mut ModelContext<'_>,
    policy: &Compaction,
    switching: bool,
) -> Result<()> {
    context.pre_compact().await?;
    if context.turn_stopped() {
        return Ok(());
    }
    super::start_notice(context)?;
    let attempts = tool_complete_boundaries(context.input().iter())
        .len()
        .max(1);
    let fit = context
        .context_window
        .saturating_sub(policy.reserve(context.context_window))
        .max(1);
    let mut previous = context.estimated_input_tokens();
    for _ in 0..attempts {
        let (input, partial) = prepare_checkpoint(context, policy, switching).await?;
        apply_compaction(context, policy, input).await?;
        if context.turn_stopped() {
            return Ok(());
        }
        let remaining = context.estimated_input_tokens();
        if remaining < fit {
            return Ok(());
        }
        if !partial || remaining >= previous {
            break;
        }
        previous = remaining;
    }
    Err(Error::Stopped(
        text::DEFINITION
            .message_checkpoint_too_large
            .as_str()
            .into(),
    ))
}

async fn prepare_checkpoint(
    context: &mut ModelContext<'_>,
    policy: &Compaction,
    switching: bool,
) -> Result<(Vec<Arc<Value>>, bool)> {
    let pending = if switching {
        active_turn(context.input())
    } else {
        context.input().len()
    };
    let definitions = context.tools.direct_definitions();
    let definition = definitions
        .iter()
        .find(|tool| tool.name == "write_handoff")
        .ok_or_else(|| Error::Internal("checkpoint writer is not registered".into()))?;
    let tools = std::slice::from_ref(definition);
    let source = policy
        .model_route
        .as_deref()
        .unwrap_or(context.context_provider);
    // A model sometimes carries on with the task instead of writing the checkpoint; the
    // same request usually succeeds, so ask once more before failing the turn.
    let mut attempts_left = HANDOFF_ATTEMPTS;
    let (output, call, note, summarized) = loop {
        let result = if context
            .model
            .same_context_model(source, context.context_provider)
        {
            prepare_response(
                context,
                policy,
                source,
                context.instructions,
                context.input(),
                pending,
                tools,
            )
            .await
        } else {
            prepare_portable_response(context, policy, source, switching, tools).await
        };
        let (output, summarized, route) = match result {
            Ok((output, summarized)) => (output, summarized, source),
            Err(error)
                if policy.model_route.is_none()
                    && switching
                    && matches!(
                        error,
                        Error::Provider(_)
                            | Error::Auth(_)
                            | Error::Unknown(_)
                            | Error::Http(_)
                            | Error::Io(_)
                    ) =>
            {
                let (output, summarized) =
                    prepare_portable_response(context, policy, context.provider, switching, tools)
                        .await?;
                (output, summarized, context.provider)
            }
            Err(error) => return Err(error),
        };
        let (output, calls, usage) = output.into_parts();
        context.record_usage(route, usage);
        attempts_left -= 1;
        match checkpoint_note(calls) {
            Ok((call, note)) => break (output, call, note, summarized),
            Err(error) if attempts_left == 0 => return Err(error),
            Err(_) => {}
        }
    };
    let mut fresh = retained_input_until(context.input(), summarized)?;
    fresh.insert(0, Arc::new(note));
    // Journal the genuine preparation output without retaining the checkpoint tool's duplicate notes.
    for item in output {
        context.record_transcript_item(item);
    }
    let result = tool_output(
        &call.call_id,
        &text::DEFINITION.handoff_saved_result.as_str().into(),
        false,
    );
    context.record_transcript_item(result);
    context
        .events
        .push(EventMsg::ToolCallBegin(ToolCallBeginEvent {
            output_index: None,
            model_step_id: None,
            turn_id: context.turn_id.into(),
            call_id: Arc::clone(&call.call_id),
            name: Arc::clone(&call.name),
            arguments: call.arguments,
        }));
    context.events.push(EventMsg::ToolCallEnd(ToolCallEndEvent {
        model_step_id: None,
        turn_id: context.turn_id.into(),
        call_id: call.call_id,
        name: call.name,
        output: text::DEFINITION.handoff_saved_result.as_str().into(),
        is_error: false,
    }));
    Ok((fresh, summarized < pending))
}

async fn prepare_portable_response(
    context: &ModelContext<'_>,
    policy: &Compaction,
    route: &str,
    switching: bool,
    tools: &[Arc<ToolDefinition>],
) -> Result<(crate::backend::model::ModelOutput, usize)> {
    let mut portable = (0..context.input().len())
        .map(|index| {
            context
                .input()
                .shared_item(index)
                .map(Arc::clone)
                .ok_or_else(|| {
                    Error::Checkpoint("checkpoint preparation requires shared history".into())
                })
        })
        .collect::<Result<Vec<_>>>()?;
    crate::backend::model::strip_shared_provider_reasoning(&mut portable);
    let pending = if switching {
        active_turn(portable.as_slice().into())
    } else {
        portable.len()
    };
    let (output, summarized) = prepare_response(
        context,
        policy,
        route,
        context.portable_compaction_instructions,
        portable.as_slice().into(),
        pending,
        tools,
    )
    .await?;
    // Top-level reasoning is omitted; map partial progress to its durable boundary.
    let summarized = if summarized == pending {
        if switching {
            active_turn(context.input())
        } else {
            context.input().len()
        }
    } else {
        context
            .input()
            .iter()
            .enumerate()
            .filter(|(_, item)| !crate::backend::model::is_provider_reasoning(item))
            .nth(summarized - 1)
            .map(|(index, _)| index + 1)
            .ok_or_else(|| {
                Error::Checkpoint("checkpoint preparation lost its source boundary".into())
            })?
    };
    Ok((output, summarized))
}

async fn prepare_response(
    context: &ModelContext<'_>,
    policy: &Compaction,
    route: &str,
    instructions: &str,
    history: ModelInput<'_>,
    pending: usize,
    tools: &[Arc<ToolDefinition>],
) -> Result<(crate::backend::model::ModelOutput, usize)> {
    let source_window = context
        .model
        .resolve_choice(route, None)?
        .context_window
        .unwrap_or(context.context_window);
    // A target for the model, not a cap: the fit check after compaction is the only limit.
    let note_tokens = policy.checkpoint_tokens(source_window);
    let guidance = internal_user_message(
        "handoff_preparation",
        &text::DEFINITION
            .prompt_prepare
            .replace("{max_tokens}", &note_tokens.to_string()),
    );
    let overhead = context
        .token_estimate
        .tokens(
            instructions
                .len()
                .saturating_add(crate::serialized_len(&tools)?),
        )
        .saturating_add(context.token_estimate.item_tokens(&guidance));
    let budget = usize::try_from(
        source_window
            .saturating_sub(policy.reserve(source_window))
            .max(1),
    )
    .unwrap_or(usize::MAX);
    let mut estimate = overhead;
    let mut fitted = 0;
    let boundaries = tool_complete_boundaries(history.iter());
    for (index, item) in history.iter().take(pending).enumerate() {
        estimate = estimate.saturating_add(context.token_estimate.item_tokens(item));
        if estimate >= budget {
            break;
        }
        if boundaries.binary_search(&(index + 1)).is_ok() {
            fitted = index + 1;
        }
    }
    if fitted == 0 {
        return Err(Error::Provider(
            text::DEFINITION.message_input_too_large.as_str().into(),
        ));
    }
    let input = history
        .prefix(fitted)
        .with_appended(std::slice::from_ref(&guidance).into())?;
    let cache_key = prompt_cache_key(context.session_id);
    let request = ModelRequest {
        session_id: Some(context.session_id),
        cancellation: context.cancellation,
        prompt_cache: Some(PromptCacheIdentity {
            key: &cache_key,
            context_epoch: *context.context_epoch,
        }),
        instructions,
        input,
        catalog_revision: context.tools.revision()?,
        tools,
        deferred_tools: &[],
        allow_hosted_tools: false,
        allow_continuation: false,
    }
    .with_required_tool("write_handoff");
    let transport = context.model.transport_settings_for(route)?;
    let retry_limit = usize::try_from(transport.stream_retry_limit).map_err(|error| {
        Error::Internal(format!(
            "stream retry limit exceeds platform range: {error}"
        ))
    })?;
    let mut retries = 0;
    let mut fallback_attempted = false;
    loop {
        let error = match context
            .model
            .respond(route, request, Arc::new(|_| Box::pin(async { Ok(()) })))
            .await
        {
            Ok(output) => return Ok((output, fitted)),
            Err(Error::Provider(error))
                if error.is_stream_interrupted() || error.is_retryable() =>
            {
                error
            }
            Err(error) => return Err(error),
        };
        let mut delay =
            crate::backend::model::retry_delay(&error, retries, context.turn_id, &transport);
        if retries < retry_limit {
            retries += 1;
        } else {
            if fallback_attempted {
                return Err(Error::Provider(error));
            }
            fallback_attempted = true;
            if !context
                .model
                .fallback_transport(route, context.session_id)
                .await?
            {
                return Err(Error::Provider(error));
            }
            retries = 0;
            if error.retry_after().is_none() {
                delay = std::time::Duration::ZERO;
            }
        }
        tokio::time::sleep(delay).await;
    }
}

fn requested_in_active_turn(input: ModelInput<'_>) -> bool {
    input
        .suffix(active_turn(input))
        .iter()
        .any(|item| internal_message_kind(item) == Some(REQUEST))
}

fn active_turn(input: ModelInput<'_>) -> usize {
    input
        .iter()
        .rposition(|item| {
            message_metadata(item).is_some_and(|message| message.delivery != MessageDelivery::Steer)
        })
        .or_else(|| {
            input.iter().rposition(|item| {
                !is_internal_message(item)
                    && item.get("role").and_then(Value::as_str) == Some("user")
            })
        })
        .unwrap_or(0)
}

#[cfg(test)]
fn retained_input(input: ModelInput<'_>) -> Result<Vec<Arc<Value>>> {
    retained_input_until(input, input.len())
}

fn retained_input_until(input: ModelInput<'_>, summarized: usize) -> Result<Vec<Arc<Value>>> {
    let boundaries = tool_complete_boundaries(input.iter());
    if boundaries.last().copied() != Some(input.len()) {
        return Err(Error::Checkpoint(
            "handoff requires a completed tool batch".into(),
        ));
    }
    let active = active_turn(input);
    // Preserve the latest complete batch; other tool results may be newer than the notes.
    let tail = input
        .iter()
        .rposition(|item| item.get("type").and_then(Value::as_str) == Some("function_call"))
        .filter(|call| *call >= active)
        .map_or(input.len(), |call| {
            boundaries
                .iter()
                .copied()
                .take_while(|boundary| *boundary <= call)
                .last()
                .unwrap_or(0)
        });
    input
        .iter()
        .enumerate()
        .filter(|(index, item)| {
            internal_message_kind(item) != Some(REQUEST)
                && (!is_control(item) || *index >= summarized)
                && (*index >= summarized
                    || *index >= tail
                    || (*index >= active
                        && item.get("role").and_then(Value::as_str) == Some("user")))
        })
        .map(|(index, _)| {
            input.shared_item(index).map(Arc::clone).ok_or_else(|| {
                Error::Checkpoint("checkpoint retention requires shared durable history".into())
            })
        })
        .collect()
}

#[cfg(test)]
mod tests;
