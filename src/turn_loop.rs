use crate::accounts::{
    InlineAcpError, InlineAcpErrorKind, classify_failover_error, classify_inline_acp_error_chunk,
    is_acp_transport_loss_error,
};
use crate::acp::client::{AcpBackend, PromptStream, wait_for_cancel};
use crate::acp::protocol::{AcpToolCallInfo, AcpUsage, ConfigOption, SessionUpdateEvent};
use crate::mcp::bridge::{EmittedToolCall, SessionBridge, omp_tool_result_to_mcp};
use crate::models::{DiscoveredModel, resolve_effort};
use crate::permissions::is_bridged_omp_server_name;
use crate::prompt_format::tool_result_is_error;
use crate::sync::{ConversationSync, UsageTracker};
use crate::types::{OutboundEvent, TurnRequest, TurnStreamEvent};
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{RwLock, mpsc, watch};
use tracing::{debug, warn};

const CANCEL_SETTLE_TIMEOUT: Duration = Duration::from_secs(10);
const CANCELLING_RETRY_BACKOFF_MS: &[u64] = &[50, 100, 200, 400, 800, 1000, 1000, 1500];
const ADAPTIVE_COALESCE_TAIL_MS: u64 = 8;

pub(crate) enum ConfigSyncOutcome {
    Synced { model_set_err: Option<String> },
    TransportLost(String),
    Aborted,
}

pub(crate) struct InFlightPrompt {
    pub(crate) stream: PromptStream,
    pub(crate) usage: UsageTracker,
}

pub(crate) enum TurnOutcome {
    Completed,
    PausedForTools,
    Aborted,
}

pub(crate) enum AttemptOutcome {
    Turn(TurnOutcome),
    Failed {
        message: String,
        emitted_visible_text: bool,
    },
    Stalled {
        emitted_visible_text: bool,
        idle_secs: u64,
    },
    BackendReplaced,
}

pub(crate) enum CancelSettleOutcome {
    Settled,
    Aborted,
    TimedOut,
}

#[derive(Default, Clone, Copy)]
pub(crate) struct UpdateEmission {
    pub(crate) any_content: bool,
    pub(crate) visible_text: bool,
}

impl UpdateEmission {
    fn merge(&mut self, other: Self) {
        self.any_content |= other.any_content;
        self.visible_text |= other.visible_text;
    }
}

struct PendingInlineError {
    raw_text: String,
    parsed: InlineAcpError,
}

fn flush_pending_inline_error(
    outbound_tx: &mpsc::UnboundedSender<OutboundEvent>,
    turn_id: &str,
    pending: &mut Option<PendingInlineError>,
    emission: &mut UpdateEmission,
) {
    if let Some(prev) = pending.take() {
        emit_turn_event(
            outbound_tx,
            TurnStreamEvent::TextDelta {
                turn_id: turn_id.to_string(),
                delta: prev.raw_text,
            },
        );
        emission.any_content = true;
        emission.visible_text = true;
    }
}

pub(crate) fn emit_turn_event(
    outbound_tx: &mpsc::UnboundedSender<OutboundEvent>,
    event: TurnStreamEvent,
) {
    let _ = outbound_tx.send(OutboundEvent::TurnEvent { payload: event });
}

pub(crate) fn emit_aborted(outbound_tx: &mpsc::UnboundedSender<OutboundEvent>, turn_id: &str) {
    emit_turn_event(
        outbound_tx,
        TurnStreamEvent::Error {
            turn_id: turn_id.to_string(),
            message: "Aborted".to_string(),
            aborted: true,
        },
    );
}

fn emit_tool_batch(
    outbound_tx: &mpsc::UnboundedSender<OutboundEvent>,
    turn_id: &str,
    batch: Vec<EmittedToolCall>,
    usage: AcpUsage,
) {
    for call in batch {
        emit_turn_event(
            outbound_tx,
            TurnStreamEvent::ToolCall {
                turn_id: turn_id.to_string(),
                id: call.id,
                name: call.omp_name,
                arguments: call.arguments,
            },
        );
    }
    emit_turn_event(
        outbound_tx,
        TurnStreamEvent::Done {
            turn_id: turn_id.to_string(),
            stop_reason: "toolUse".to_string(),
            usage,
        },
    );
}

pub(crate) fn park_cancelling_prompt(slot: &mut Option<PromptStream>, mut stream: PromptStream) {
    stream.updates_rx.close();
    while stream.updates_rx.try_recv().is_ok() {}
    *slot = Some(stream);
}

/// Wait for any previously cancelled `session/prompt` RPC on this ACP session to settle before
/// issuing the next `session/prompt`.
pub(crate) async fn settle_cancelled_prompt(
    slot: &mut Option<PromptStream>,
    acp_session_id: &str,
    cancel_rx: &mut watch::Receiver<bool>,
) -> CancelSettleOutcome {
    let Some(mut prev) = slot.take() else {
        return CancelSettleOutcome::Settled;
    };
    if *cancel_rx.borrow() {
        *slot = Some(prev);
        return CancelSettleOutcome::Aborted;
    }
    debug!(
        session_id = %acp_session_id,
        "waiting for previously cancelled ACP prompt to finish before starting next turn"
    );
    tokio::select! {
        biased;
        _ = wait_for_cancel(cancel_rx) => {
            *slot = Some(prev);
            CancelSettleOutcome::Aborted
        }
        res = tokio::time::timeout(CANCEL_SETTLE_TIMEOUT, &mut prev.done_rx) => {
            match res {
                Ok(_) => {
                    debug!(
                        session_id = %acp_session_id,
                        "previous cancelled ACP prompt finished cleanly"
                    );
                    CancelSettleOutcome::Settled
                }
                Err(_) => {
                    warn!(
                        session_id = %acp_session_id,
                        "timed out waiting for cancelled ACP prompt to finish"
                    );
                    CancelSettleOutcome::TimedOut
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn pump_prompt_stream(
    outbound_tx: &mpsc::UnboundedSender<OutboundEvent>,
    backend: &dyn AcpBackend,
    acp_session_id: &str,
    bridge_opt: Option<&Arc<SessionBridge>>,
    in_flight_slot: &mut Option<InFlightPrompt>,
    cancelling_slot: &mut Option<PromptStream>,
    turn_id: &str,
    coalesce: Duration,
    idle_stall_timeout: Option<Duration>,
    cancel_rx: &mut watch::Receiver<bool>,
) -> AttemptOutcome {
    let Some(mut inflight) = in_flight_slot.take() else {
        let msg = "No active ACP prompt in flight";
        if let Some(bridge) = bridge_opt {
            bridge.fail_all_pending(msg);
        }
        return AttemptOutcome::Failed {
            message: msg.to_string(),
            emitted_visible_text: false,
        };
    };

    let mut updates_closed = false;
    let mut emission = UpdateEmission::default();
    let mut pending_inline_err: Option<PendingInlineError> = None;
    let mut last_activity = tokio::time::Instant::now();

    loop {
        tokio::select! {
            biased;

            _ = wait_for_cancel(cancel_rx) => {
                let _ = backend.session_cancel(acp_session_id);
                if let Some(bridge) = bridge_opt {
                    bridge.fail_all_pending("Cancelled by user");
                }
                park_cancelling_prompt(cancelling_slot, inflight.stream);
                emit_aborted(outbound_tx, turn_id);
                return AttemptOutcome::Turn(TurnOutcome::Aborted);
            }

            maybe_ev = inflight.stream.updates_rx.recv(), if !updates_closed => {
                match maybe_ev {
                    Some(ev) => {
                        last_activity = tokio::time::Instant::now();
                        handle_prompt_update_with_inline_err(
                            outbound_tx,
                            &mut inflight,
                            turn_id,
                            ev,
                            &mut pending_inline_err,
                            &mut emission,
                        );
                    }
                    None => updates_closed = true,
                }
            }

            _ = async {
                match bridge_opt {
                    Some(b) => b.wait_until_unemitted().await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                last_activity = tokio::time::Instant::now();
                flush_pending_inline_error(
                    outbound_tx,
                    turn_id,
                    &mut pending_inline_err,
                    &mut emission,
                );
                if let Some(bridge) = bridge_opt {
                    // Brief adaptive coalesce window so parallel sibling MCP calls land in the
                    // same batch AND any in-flight `usage_update` notification is captured.
                    emission.merge(
                        drain_tool_batch(outbound_tx, &mut inflight, turn_id, coalesce, bridge)
                            .await,
                    );
                    let batch = bridge.take_unemitted_calls();
                    if !batch.is_empty() {
                        let delta = inflight.usage.take_delta(None);
                        // Keep `inflight` alive on the session for the resumption turn!
                        *in_flight_slot = Some(inflight);
                        emit_tool_batch(outbound_tx, turn_id, batch, delta);
                        return AttemptOutcome::Turn(TurnOutcome::PausedForTools);
                    }
                }
            }

            done_res = &mut inflight.stream.done_rx => {
                while let Ok(ev) = inflight.stream.updates_rx.try_recv() {
                    handle_prompt_update_with_inline_err(
                        outbound_tx,
                        &mut inflight,
                        turn_id,
                        ev,
                        &mut pending_inline_err,
                        &mut emission,
                    );
                }
                match done_res {
                    Ok(Ok(prompt_res)) => {
                        let delta = inflight.usage.take_delta(prompt_res.usage.as_ref());
                        if let Some(pending) = pending_inline_err.take() {
                            let is_cancelled = prompt_res.stop_reason == "cancelled";
                            let bare_has_model_tokens =
                                pending.parsed.kind == InlineAcpErrorKind::BareBanner
                                    && (delta.output_tokens > 0 || delta.thought_tokens > 0);
                            if !is_cancelled && !bare_has_model_tokens {
                                if let Some(bridge) = bridge_opt {
                                    bridge.fail_all_pending(&pending.parsed.message);
                                }
                                return AttemptOutcome::Failed {
                                    message: pending.parsed.message,
                                    emitted_visible_text: emission.visible_text,
                                };
                            }
                            emit_turn_event(
                                outbound_tx,
                                TurnStreamEvent::TextDelta {
                                    turn_id: turn_id.to_string(),
                                    delta: pending.raw_text,
                                },
                            );
                        }
                        let stop_reason = map_acp_stop_reason(&prompt_res.stop_reason);
                        emit_turn_event(
                            outbound_tx,
                            TurnStreamEvent::Done {
                                turn_id: turn_id.to_string(),
                                stop_reason: stop_reason.to_string(),
                                usage: delta,
                            },
                        );
                        return AttemptOutcome::Turn(TurnOutcome::Completed);
                    }
                    Ok(Err(mut err_msg)) => {
                        if let Some(pending) = pending_inline_err.take()
                            && classify_failover_error(&err_msg).is_none()
                        {
                            err_msg = format!("{err_msg}: {}", pending.parsed.message);
                        }
                        if let Some(bridge) = bridge_opt {
                            bridge.fail_all_pending(&err_msg);
                        }
                        return AttemptOutcome::Failed {
                            message: err_msg,
                            emitted_visible_text: emission.visible_text,
                        };
                    }
                    Err(_) => {
                        let msg = if let Some(pending) = pending_inline_err.take() {
                            pending.parsed.message
                        } else {
                            "ACP prompt worker terminated unexpectedly".to_string()
                        };
                        if let Some(bridge) = bridge_opt {
                            bridge.fail_all_pending(&msg);
                        }
                        return AttemptOutcome::Failed {
                            message: msg,
                            emitted_visible_text: emission.visible_text,
                        };
                    }
                }
            }

            _ = async {
                match idle_stall_timeout {
                    Some(limit) => tokio::time::sleep_until(last_activity + limit).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                let idle_secs = idle_stall_timeout
                    .map(|d| d.as_secs().max(1))
                    .unwrap_or(0);
                warn!(
                    session_id = %acp_session_id,
                    turn_id = %turn_id,
                    idle_secs,
                    emitted_visible_text = emission.visible_text,
                    "ACP prompt stream stalled with no upstream activity"
                );
                let _ = backend.session_cancel(acp_session_id);
                if let Some(bridge) = bridge_opt {
                    bridge.fail_all_pending("ACP stream stalled");
                }
                return AttemptOutcome::Stalled {
                    emitted_visible_text: emission.visible_text,
                    idle_secs,
                };
            }
        }
    }
}

async fn drain_tool_batch(
    outbound_tx: &mpsc::UnboundedSender<OutboundEvent>,
    inflight: &mut InFlightPrompt,
    turn_id: &str,
    window: Duration,
    bridge: &SessionBridge,
) -> UpdateEmission {
    let mut emission = UpdateEmission::default();
    let now = tokio::time::Instant::now();
    let hard_deadline = now + window;
    let idle_tail = window.min(Duration::from_millis(ADAPTIVE_COALESCE_TAIL_MS));
    let mut tail_deadline = (now + idle_tail).min(hard_deadline);
    let mut seen_pending = bridge.pending_count();

    loop {
        let now = tokio::time::Instant::now();
        let rem = tail_deadline.saturating_duration_since(now);
        if !rem.is_zero() {
            match tokio::time::timeout(rem, inflight.stream.updates_rx.recv()).await {
                Ok(Some(ev)) => {
                    emission.merge(handle_prompt_update(outbound_tx, inflight, turn_id, ev));
                    let next_now = tokio::time::Instant::now();
                    seen_pending = bridge.pending_count();
                    tail_deadline = (next_now + idle_tail).min(hard_deadline);
                    continue;
                }
                Ok(None) => break,
                Err(_) => {}
            }
        }
        let current_pending = bridge.pending_count();
        let next_now = tokio::time::Instant::now();
        if current_pending > seen_pending && next_now < hard_deadline {
            seen_pending = current_pending;
            tail_deadline = (next_now + idle_tail).min(hard_deadline);
            continue;
        }
        break;
    }
    emission
}

fn handle_prompt_update_with_inline_err(
    outbound_tx: &mpsc::UnboundedSender<OutboundEvent>,
    inflight: &mut InFlightPrompt,
    turn_id: &str,
    ev: SessionUpdateEvent,
    pending_inline_err: &mut Option<PendingInlineError>,
    emission: &mut UpdateEmission,
) {
    match ev {
        SessionUpdateEvent::AgentMessageChunk { ref text, .. } if text.is_empty() => {}
        SessionUpdateEvent::AgentThoughtChunk { ref text, .. } if text.is_empty() => {}
        SessionUpdateEvent::AgentMessageChunk { text, .. } => {
            if pending_inline_err.is_some() {
                flush_pending_inline_error(outbound_tx, turn_id, pending_inline_err, emission);
            }
            if let Some(parsed) = classify_inline_acp_error_chunk(&text)
                && (parsed.kind == InlineAcpErrorKind::WarningBanner || !emission.any_content)
            {
                *pending_inline_err = Some(PendingInlineError {
                    raw_text: text,
                    parsed,
                });
                return;
            }
            emit_turn_event(
                outbound_tx,
                TurnStreamEvent::TextDelta {
                    turn_id: turn_id.to_string(),
                    delta: text,
                },
            );
            emission.any_content = true;
            emission.visible_text = true;
        }
        SessionUpdateEvent::UsageUpdate { .. } => {
            emission.merge(handle_prompt_update(outbound_tx, inflight, turn_id, ev));
        }
        other => {
            if pending_inline_err.is_some() {
                flush_pending_inline_error(outbound_tx, turn_id, pending_inline_err, emission);
            }
            emission.merge(handle_prompt_update(outbound_tx, inflight, turn_id, other));
        }
    }
}

fn handle_prompt_update(
    outbound_tx: &mpsc::UnboundedSender<OutboundEvent>,
    inflight: &mut InFlightPrompt,
    turn_id: &str,
    ev: SessionUpdateEvent,
) -> UpdateEmission {
    match ev {
        SessionUpdateEvent::AgentThoughtChunk { text, .. } if !text.is_empty() => {
            emit_turn_event(
                outbound_tx,
                TurnStreamEvent::ThinkingDelta {
                    turn_id: turn_id.to_string(),
                    delta: text,
                },
            );
            UpdateEmission {
                any_content: true,
                visible_text: false,
            }
        }
        SessionUpdateEvent::AgentMessageChunk { text, .. } if !text.is_empty() => {
            emit_turn_event(
                outbound_tx,
                TurnStreamEvent::TextDelta {
                    turn_id: turn_id.to_string(),
                    delta: text,
                },
            );
            UpdateEmission {
                any_content: true,
                visible_text: true,
            }
        }
        SessionUpdateEvent::ToolCall { info, .. }
        | SessionUpdateEvent::ToolCallUpdate { info, .. } => {
            let tool_name = extract_progress_tool_name(&info);
            emit_turn_event(
                outbound_tx,
                TurnStreamEvent::TurnProgress {
                    turn_id: turn_id.to_string(),
                    phase: "tool_call".to_string(),
                    tool_name,
                },
            );
            UpdateEmission::default()
        }
        SessionUpdateEvent::UsageUpdate {
            turn_usage: Some(u),
            ..
        } => {
            inflight.usage.observe_cumulative(&u);
            let live_delta = inflight.usage.peek_delta();
            emit_turn_event(
                outbound_tx,
                TurnStreamEvent::Usage {
                    turn_id: turn_id.to_string(),
                    usage: live_delta,
                },
            );
            UpdateEmission::default()
        }
        _ => UpdateEmission::default(),
    }
}

fn is_mcp_wrapper_name(raw: &str) -> bool {
    raw == "call_mcp_tool"
        || raw.strip_prefix("call_mcp_tool").is_some_and(|rest| {
            rest.starts_with(|c: char| c.is_whitespace() || matches!(c, '(' | ':' | '-'))
        })
}

fn extract_mcp_wrapper_tool_name(args: &Value, raw_input: &Value) -> Option<String> {
    for container in [args, raw_input] {
        if let Some(name) = container
            .get("ToolName")
            .or_else(|| container.get("toolName"))
            .or_else(|| container.get("tool_name"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(name.to_string());
        }
    }
    None
}

fn strip_bridged_tool_prefix(raw: &str) -> &str {
    let candidate = raw.strip_prefix("mcp__").unwrap_or(raw);
    if let Some((server, tool)) = candidate.split_once("__")
        && is_bridged_omp_server_name(server)
    {
        return tool;
    }
    if let Some(rest) = raw.strip_prefix("mcp_omp_")
        && !rest.is_empty()
    {
        if let Some((maybe_hex, tool)) = rest.split_once('_')
            && !tool.is_empty()
            && maybe_hex.len() >= 8
            && maybe_hex.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
            && maybe_hex.bytes().any(|b| b.is_ascii_digit())
            && is_bridged_omp_server_name(&format!("omp_{maybe_hex}"))
        {
            return tool;
        }
        return rest;
    }
    raw
}

/// Extract a clean tool name for `TurnProgress { phase: "tool_call" }` by unwrapping
/// `call_mcp_tool` (`ToolName` from `args`/`raw_input`) and stripping bridged
/// `mcp__omp__`, `omp__`, `omp_<hex>__` / `omp-<id>__`, and `mcp_omp_` prefixes.
pub(crate) fn extract_progress_tool_name(info: &AcpToolCallInfo) -> Option<String> {
    let raw = if !info.name.trim().is_empty() {
        info.name.trim()
    } else {
        info.title.as_deref().map(str::trim).unwrap_or("")
    };
    let stripped = strip_bridged_tool_prefix(raw).trim();

    if stripped.is_empty() || is_mcp_wrapper_name(stripped) {
        let inner = extract_mcp_wrapper_tool_name(&info.args, &info.raw_input)?;
        let clean = strip_bridged_tool_prefix(&inner).trim();
        return (!clean.is_empty() && !is_mcp_wrapper_name(clean)).then(|| clean.to_string());
    }

    Some(stripped.to_string())
}

pub(crate) fn extract_current_model_and_effort(
    options: &[ConfigOption],
) -> (Option<String>, Option<String>) {
    let model = options
        .iter()
        .find(|c| c.id == "model")
        .and_then(|c| c.current_value.clone())
        .filter(|s| !s.trim().is_empty());
    let effort = options
        .iter()
        .find(|c| c.id == "thought_level")
        .and_then(|c| c.current_value.clone())
        .filter(|s| !s.trim().is_empty());
    (model, effort)
}

pub(crate) fn is_prompt_cancelling_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("running prompt is being cancelled")
        || lower.contains("being cancelled; wait for it to finish")
}

pub(crate) fn is_missing_model_executor_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("plan model not specified") || lower.contains("failed to construct executor")
}

pub(crate) fn enrich_prompt_failure_message(
    message: String,
    model_id: &str,
    model_set_err: Option<&str>,
    model_confirmed: bool,
) -> String {
    if is_missing_model_executor_error(&message) {
        if let Some(set_err) = model_set_err {
            return format!(
                "{message} (failed to select model '{model_id}': {set_err}; check network connectivity and Antigravity auth)"
            );
        }
        if !model_confirmed {
            return format!(
                "{message} (Antigravity ACP has no model catalog loaded for '{model_id}'; usually caused by offline/timed-out network access to Google APIs or missing auth — retry once online)"
            );
        }
    } else if let Some(set_err) = model_set_err {
        return format!("{message} (model '{model_id}' config error: {set_err})");
    }
    message
}

fn map_acp_stop_reason(raw: &str) -> &'static str {
    match raw {
        "max_tokens" => "length",
        "cancelled" => "aborted",
        _ => "stop",
    }
}

pub(crate) fn try_resume_in_flight(
    acp_session_id: &str,
    bridge: Option<&Arc<SessionBridge>>,
    sync: &ConversationSync,
    in_flight: &mut Option<InFlightPrompt>,
    cancelling_prompt: &mut Option<PromptStream>,
    backend: &dyn AcpBackend,
    messages: &[Value],
) -> bool {
    let Some(bridge) = bridge else {
        return false;
    };
    if in_flight.is_none() {
        return false;
    }

    let new_msgs = sync.unsynced(messages);
    let mut matched_results = Vec::new();
    let mut has_user_steering = false;

    for m in new_msgs {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("");
        if role == "toolResult" {
            if let Some(tc_id) = m.get("toolCallId").and_then(Value::as_str)
                && bridge.has_pending_call_id(tc_id)
            {
                let is_err = tool_result_is_error(m);
                let mcp_res =
                    omp_tool_result_to_mcp(m.get("content").unwrap_or(&Value::Null), is_err);
                matched_results.push((tc_id.to_string(), mcp_res));
            }
        } else if role != "assistant" {
            has_user_steering = true;
        }
    }

    if !matched_results.is_empty() && !has_user_steering {
        for (tc_id, mcp_res) in matched_results {
            bridge.resolve_tool_result(&tc_id, mcp_res);
        }
        let dropped = bridge.fail_unresolved_emitted(
            "Tool call was not resolved in the OMP resumption turn",
        );
        if dropped > 0 {
            debug!(
                session_id = %acp_session_id,
                dropped,
                "failed orphaned emitted MCP tool calls absent from OMP resumption batch"
            );
        }
        true
    } else {
        debug!("cancelling stale in-flight ACP prompt before starting fresh turn");
        let _ = backend.session_cancel(acp_session_id);
        bridge.fail_all_pending("Previous tool turn interrupted by new user input");
        if let Some(stale) = in_flight.take() {
            park_cancelling_prompt(cancelling_prompt, stale.stream);
        }
        false
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn sync_session_config(
    acp_session_id: &str,
    current_model: &mut Option<String>,
    current_effort: &mut Option<String>,
    backend: &dyn AcpBackend,
    models_cache: &RwLock<Vec<DiscoveredModel>>,
    req: &TurnRequest,
    cancel_rx: &mut watch::Receiver<bool>,
) -> ConfigSyncOutcome {
    let desired_effort = {
        let models = models_cache.read().await;
        resolve_effort(
            &models,
            &req.model_id,
            req.reasoning.as_deref(),
            req.disable_reasoning,
        )
    };

    let mut model_set_err = None;
    if current_model.as_deref() != Some(req.model_id.as_str()) {
        let set_res = tokio::select! {
            biased;
            _ = wait_for_cancel(cancel_rx) => return ConfigSyncOutcome::Aborted,
            res = backend.session_set_config_option(
                acp_session_id,
                "model",
                &req.model_id,
            ) => res,
        };
        match set_res {
            Ok(opts) => {
                let (m, e) = extract_current_model_and_effort(&opts);
                *current_model = m;
                if e.is_some() {
                    *current_effort = e;
                }
            }
            Err(err) => {
                let err_text = format!("{err:#}");
                warn!(model = %req.model_id, "failed to set ACP model: {err_text}");
                *current_model = None;
                *current_effort = None;
                if is_acp_transport_loss_error(&err_text) {
                    return ConfigSyncOutcome::TransportLost(err_text);
                }
                model_set_err = Some(err_text);
            }
        }
    }

    if let Some(eff) = &desired_effort
        && current_effort.as_deref() != Some(eff.as_str())
    {
        let set_res = tokio::select! {
            biased;
            _ = wait_for_cancel(cancel_rx) => return ConfigSyncOutcome::Aborted,
            res = backend.session_set_config_option(
                acp_session_id,
                "thought_level",
                eff,
            ) => res,
        };
        match set_res {
            Ok(opts) => {
                let (m, e) = extract_current_model_and_effort(&opts);
                if m.is_some() {
                    *current_model = m;
                }
                *current_effort = e;
            }
            Err(err) => {
                let err_text = format!("{err:#}");
                warn!(effort = %eff, "failed to set ACP thought_level: {err_text}");
                *current_effort = None;
                if is_acp_transport_loss_error(&err_text) {
                    return ConfigSyncOutcome::TransportLost(err_text);
                }
            }
        }
    }

    ConfigSyncOutcome::Synced { model_set_err }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn drive_with_cancel_retries(
    outbound_tx: &mpsc::UnboundedSender<OutboundEvent>,
    backend: &dyn AcpBackend,
    acp_session_id: &str,
    bridge_opt: Option<&Arc<SessionBridge>>,
    sync: &ConversationSync,
    in_flight: &mut Option<InFlightPrompt>,
    cancelling_prompt: &mut Option<PromptStream>,
    req: &TurnRequest,
    resumed_in_flight: bool,
    coalesce: Duration,
    idle_stall_timeout: Option<Duration>,
    cancel_rx: &mut watch::Receiver<bool>,
) -> AttemptOutcome {
    let mut cancel_retry_idx = 0usize;
    loop {
        let attempt = pump_prompt_stream(
            outbound_tx,
            backend,
            acp_session_id,
            bridge_opt,
            in_flight,
            cancelling_prompt,
            &req.turn_id,
            coalesce,
            idle_stall_timeout,
            cancel_rx,
        )
        .await;

        let retry_cancelling = !resumed_in_flight
            && cancel_retry_idx < CANCELLING_RETRY_BACKOFF_MS.len()
            && matches!(
                &attempt,
                AttemptOutcome::Failed {
                    message,
                    emitted_visible_text: false,
                } if is_prompt_cancelling_error(message)
            );

        if !retry_cancelling {
            return attempt;
        }

        let delay = Duration::from_millis(CANCELLING_RETRY_BACKOFF_MS[cancel_retry_idx]);
        cancel_retry_idx += 1;
        debug!(
            session_id = %acp_session_id,
            retry = cancel_retry_idx,
            delay_ms = delay.as_millis() as u64,
            "ACP session still finishing previous cancellation; retrying session/prompt"
        );

        tokio::select! {
            biased;
            _ = wait_for_cancel(cancel_rx) => {
                emit_aborted(outbound_tx, &req.turn_id);
                return AttemptOutcome::Turn(TurnOutcome::Aborted);
            }
            _ = tokio::time::sleep(delay) => {}
        }

        let prompt_blocks = sync.build_prompt_blocks(&req.messages, req.tool_choice.as_ref());
        let stream = backend.start_prompt(acp_session_id.to_string(), prompt_blocks);
        *in_flight = Some(InFlightPrompt {
            stream,
            usage: UsageTracker::default(),
        });
    }
}

pub(crate) fn format_turn_errors(errors: &[(String, String)]) -> anyhow::Error {
    if errors.len() <= 1 {
        let msg = errors
            .first()
            .map(|(_, e)| e.clone())
            .unwrap_or_else(|| "Antigravity ACP error".to_string());
        return anyhow::anyhow!("{msg}");
    }
    let summary: Vec<String> = errors
        .iter()
        .map(|(acct, err)| format!("{acct}: {err}"))
        .collect();
    anyhow::anyhow!(
        "All {} Antigravity accounts failed: {}",
        errors.len(),
        summary.join(" | ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tc(name: &str, title: Option<&str>, args: Value, raw_input: Value) -> AcpToolCallInfo {
        AcpToolCallInfo {
            tool_call_id: "tc-1".to_string(),
            name: name.to_string(),
            args,
            raw_input,
            status: None,
            kind: None,
            title: title.map(str::to_string),
            raw_output: None,
            content: None,
        }
    }

    #[test]
    fn extract_progress_tool_name_unwraps_call_mcp_tool_and_strips_prefixes() {
        assert_eq!(
            extract_progress_tool_name(&tc(
                "call_mcp_tool",
                None,
                Value::Null,
                json!({ "ServerName": "omp", "ToolName": "bash" }),
            )),
            Some("bash".to_string())
        );
        assert_eq!(
            extract_progress_tool_name(&tc(
                "",
                Some("call_mcp_tool"),
                json!({ "serverName": "omp_b87e64e5", "toolName": "edit" }),
                Value::Null,
            )),
            Some("edit".to_string())
        );
        // Never leak the internal `call_mcp_tool` wrapper name before ToolName arrives.
        assert_eq!(
            extract_progress_tool_name(&tc("call_mcp_tool", None, json!({}), Value::Null)),
            None
        );
        assert_eq!(
            extract_progress_tool_name(&tc("", Some("call_mcp_tool"), Value::Null, Value::Null)),
            None
        );
        // Eager and suffixed bridged prefixes strip cleanly.
        assert_eq!(
            extract_progress_tool_name(&tc("mcp_omp_read", None, Value::Null, Value::Null)),
            Some("read".to_string())
        );
        assert_eq!(
            extract_progress_tool_name(&tc(
                "mcp_omp_b87e64e5_read",
                None,
                Value::Null,
                Value::Null
            )),
            Some("read".to_string())
        );
        assert_eq!(
            extract_progress_tool_name(&tc(
                "mcp__omp_b87e64e5__grep",
                None,
                Value::Null,
                Value::Null
            )),
            Some("grep".to_string())
        );
        // Nameless follow-up update with rawInput.ToolName still resolves.
        assert_eq!(
            extract_progress_tool_name(&tc(
                "",
                None,
                Value::Null,
                json!({ "ToolName": "todo" }),
            )),
            Some("todo".to_string())
        );
    }
}
