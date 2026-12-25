//! Seamless, silent background context compaction for long-lived Telegram and QQ sessions.
//!
//! Features:
//! - Model-aware soft cap (`min(configured, cap)`: Claude `110_000`, GPT-OSS `80_000`,
//!   Gemini/default `160_000`).
//! - Tier-1 immediate idle delay (`auto_compact_idle_secs`, default `30s`) above Tier-1 threshold.
//! - Tier-2 idle-decay delay (`auto_compact_idle_decay_secs`, default `1800s`) above
//!   `auto_compact_idle_threshold_tokens` (default `95_000`).
//! - Single `+60s` reschedule when skipped solely due to host busyness.
//! - Reuses an already-parked warm `Persistent` worker for `chat_id` when slash-capable;
//!   otherwise falls back to low-cost one-shot `Print` (`effort = "low"`, `print_timeout_secs = 80`).
//! - Wires a `CancellationToken` into execution so new user turns, `/cancel`, and daemon shutdown
//!   abort in-flight background compactions cleanly.

use crate::config::{Config, ExecutorBackend};
use crate::executor::{
    AgyExecutor, ExecutionParams, StreamEvent, build_session_settings_json,
    default_sensitive_deny_paths,
};
use crate::models::{Effort, sibling_model_for_effort};
use crate::session::{
    BgCompactAttempt, BgCompactStartParams, ChatSession, SessionManager, TurnGuard,
};
use rustc_hash::FxHashMap;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

const BG_COMPACT_IDLE_TIMEOUT_SECS: u64 = 75;
const BG_COMPACT_MAX_EXEC_SECS: u64 = 85;
const BG_COMPACT_PRINT_TIMEOUT_SECS: u64 = 80;
pub(crate) const BG_COMPACT_MIN_TURN_COOLDOWN: u64 = 5;
pub(crate) const BG_COMPACT_FAILURE_BACKOFF_TURNS: u64 = 3;
const BG_COMPACT_BUSY_RESCHEDULE_SECS: u64 = 60;
const NO_DROP_BACKOFF_STREAK: u8 = 2;
const MAX_NO_DROP_ENTRIES: usize = 256;
const CLAUDE_SOFT_CAP_TOKENS: u64 = 110_000;
const GPT_OSS_SOFT_CAP_TOKENS: u64 = 80_000;

static NO_DROP_STREAKS: OnceLock<StdMutex<FxHashMap<(i64, String), u8>>> = OnceLock::new();

fn no_drop_streaks() -> &'static StdMutex<FxHashMap<(i64, String), u8>> {
    NO_DROP_STREAKS.get_or_init(|| StdMutex::new(FxHashMap::default()))
}

/// Records a compaction attempt that completed without a `CHECKPOINT` or verified token drop.
/// Returns `false` on the first miss (allowing a retry on the next eligible idle window instead of
/// locking out permanently on the same turn count), and `true` once consecutive misses reach
/// [`NO_DROP_BACKOFF_STREAK`] so failure backoff prevents tight loops.
fn record_no_drop_should_backoff(chat_id: i64, conv_id: &str) -> bool {
    let mut map = match no_drop_streaks().lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    if map.len() >= MAX_NO_DROP_ENTRIES {
        map.clear();
    }
    let key = (chat_id, conv_id.to_string());
    let next = map.get(&key).copied().unwrap_or(0).saturating_add(1);
    if next >= NO_DROP_BACKOFF_STREAK {
        map.remove(&key);
        true
    } else {
        map.insert(key, next);
        false
    }
}

fn clear_no_drop_streak(chat_id: i64, conv_id: &str) {
    let mut map = match no_drop_streaks().lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    map.remove(&(chat_id, conv_id.to_string()));
}

/// RAII guard keeping `chat_id`'s background compaction `CancellationToken` registered in
/// [`SessionManager`] until both the idle timer and the in-flight `/compact` execution finish,
/// so new user turns, `/cancel`, and daemon shutdown cancel running compactions cleanly.
struct PendingBgCompactGuard {
    session_mgr: Arc<SessionManager>,
    chat_id: i64,
    token_id: u64,
}

impl Drop for PendingBgCompactGuard {
    fn drop(&mut self) {
        self.session_mgr
            .clear_pending_bg_compact_if_match(self.chat_id, self.token_id);
    }
}

/// Computes the effective auto-compact context threshold after applying model-aware soft caps
/// (`min(configured, cap)`: Claude `110_000`, GPT-OSS `80_000`, Gemini/default `configured`).
#[must_use]
pub(crate) fn effective_compact_threshold(configured: u64, model: &str) -> u64 {
    if configured == 0 {
        return 0;
    }
    let lower = model.trim().to_ascii_lowercase();
    if lower.starts_with("claude") {
        configured.min(CLAUDE_SOFT_CAP_TOKENS)
    } else if lower.starts_with("gpt-oss") || lower.starts_with("gpt-") {
        configured.min(GPT_OSS_SOFT_CAP_TOKENS)
    } else {
        configured
    }
}

struct CompactExecutionPlan {
    backend: ExecutorBackend,
    model: String,
    effort: String,
    mode: String,
    agent: String,
    project: String,
    workspace: String,
    extra_dirs: Vec<String>,
    sandbox: bool,
    remote_agent: bool,
    settings_json: Option<String>,
    auto_compact_override_tokens: Option<u64>,
}

fn is_quota_sensitive_compact_model(model: &str, effort: &str) -> bool {
    let lower_m = model.trim().to_ascii_lowercase();
    let lower_e = effort.trim().to_ascii_lowercase();
    lower_m.contains("opus")
        || lower_m.ends_with("-xhigh")
        || lower_m.ends_with("-max")
        || (lower_m.is_empty() && matches!(lower_e.as_str(), "xhigh" | "max"))
}

fn compact_plan_uses_warm_persistent(
    has_idle: bool,
    warm_profile: Option<&crate::executor::persistent::WorkerLaunchProfile>,
) -> bool {
    has_idle
        && warm_profile.is_some_and(|p| {
            !p.disable_slash_commands && !is_quota_sensitive_compact_model(&p.model, &p.effort)
        })
}

/// Evaluates whether Tier-1 or Tier-2 idle-decay background compaction should be scheduled.
/// Returns `Some((effective_threshold, idle_delay, tier_label))` when eligible.
#[must_use]
fn select_compact_tier(
    config: &Config,
    post_session: &ChatSession,
) -> Option<(u64, Duration, &'static str)> {
    let tier1_threshold =
        effective_compact_threshold(config.auto_compact_threshold_tokens, &post_session.model);
    if tier1_threshold == 0 {
        return None;
    }

    if post_session.last_context_tokens >= tier1_threshold {
        return Some((
            tier1_threshold,
            Duration::from_secs(config.auto_compact_idle_secs),
            "tier1",
        ));
    }

    if config.auto_compact_idle_decay_secs > 0 && config.auto_compact_idle_threshold_tokens > 0 {
        let tier2_threshold = effective_compact_threshold(
            config.auto_compact_idle_threshold_tokens,
            &post_session.model,
        )
        .min(tier1_threshold);
        if tier2_threshold > 0 && post_session.last_context_tokens >= tier2_threshold {
            return Some((
                tier2_threshold,
                Duration::from_secs(config.auto_compact_idle_decay_secs),
                "tier2_idle_decay",
            ));
        }
    }

    None
}

/// Schedules a debounced silent background `/compact` for `chat_id` if the session crossed
/// its model-aware Tier-1 or Tier-2 idle-decay threshold and all safety preconditions hold.
pub(crate) fn maybe_schedule_background_compact(
    session_mgr: Arc<SessionManager>,
    config: Arc<Config>,
    chat_id: i64,
    post_session: &ChatSession,
    is_compact_turn: bool,
    is_detached: bool,
    saw_checkpoint: bool,
) -> bool {
    if is_compact_turn || is_detached || saw_checkpoint {
        return false;
    }

    let Some(expected_conv_id) = post_session
        .conversation_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
    else {
        return false;
    };

    let Some((threshold, idle_delay, tier_label)) = select_compact_tier(&config, post_session)
    else {
        return false;
    };

    // Allow the very first compaction (`last_auto_compact_turn.is_none()`) even on turns 1..4.
    if let Some(last_compact) = post_session.last_auto_compact_turn
        && post_session.turn_count.saturating_sub(last_compact) < BG_COMPACT_MIN_TURN_COOLDOWN
    {
        debug!(
            chat_id,
            turn_count = post_session.turn_count,
            last_auto_compact_turn = last_compact,
            "skipping background auto-compact due to turn cooldown"
        );
        return false;
    }

    if let Some(last_attempt) = post_session.last_auto_compact_attempt_turn
        && post_session.turn_count.saturating_sub(last_attempt) < BG_COMPACT_FAILURE_BACKOFF_TURNS
    {
        debug!(
            chat_id,
            turn_count = post_session.turn_count,
            last_auto_compact_attempt_turn = last_attempt,
            "skipping background auto-compact due to recent attempt backoff"
        );
        return false;
    }

    let expected_turn_count = post_session.turn_count;
    let pre_context_tokens = post_session.last_context_tokens;
    let (token_id, cancel_token) = session_mgr.register_pending_bg_compact(chat_id);

    info!(
        chat_id,
        tier = tier_label,
        conversation_id = %expected_conv_id,
        context_tokens = pre_context_tokens,
        threshold,
        idle_delay_secs = idle_delay.as_secs(),
        "Scheduled silent background auto-compact"
    );

    tokio::spawn(async move {
        let _pending_guard = PendingBgCompactGuard {
            session_mgr: session_mgr.clone(),
            chat_id,
            token_id,
        };

        if !idle_delay.is_zero() {
            tokio::select! {
                biased;
                _ = cancel_token.cancelled() => {
                    debug!(chat_id, "Cancelled pending silent background auto-compact timer");
                    return;
                }
                _ = tokio::time::sleep(idle_delay) => {}
            }
        }

        let mut rescheduled_once = false;
        let (generation, session, exec_slot) = loop {
            if cancel_token.is_cancelled() {
                return;
            }

            match session_mgr
                .try_begin_bg_compact(BgCompactStartParams {
                    chat_id,
                    expected_conv_id: &expected_conv_id,
                    expected_turn_count,
                    threshold,
                    min_turn_cooldown: BG_COMPACT_MIN_TURN_COOLDOWN,
                    failure_backoff_turns: BG_COMPACT_FAILURE_BACKOFF_TURNS,
                })
                .await
            {
                BgCompactAttempt::Started(gen_id, sess) => {
                    if let Some(slot) = session_mgr.try_acquire_exec_slot() {
                        break (gen_id, sess, slot);
                    }
                    // Global exec slots busy: release without recording a failed compaction attempt.
                    session_mgr.release_turn(chat_id, gen_id).await;
                    if rescheduled_once {
                        debug!(
                            chat_id,
                            "Skipped silent background auto-compact: global exec slots still busy after reschedule"
                        );
                        return;
                    }
                }
                BgCompactAttempt::HostBusy => {
                    if rescheduled_once {
                        debug!(
                            chat_id,
                            "Skipped silent background auto-compact: host still busy after reschedule"
                        );
                        return;
                    }
                }
                BgCompactAttempt::Skipped => {
                    debug!(
                        chat_id,
                        "Skipped silent background auto-compact: session preconditions no longer hold"
                    );
                    return;
                }
            }

            rescheduled_once = true;
            info!(
                chat_id,
                delay_secs = BG_COMPACT_BUSY_RESCHEDULE_SECS,
                "Host busy during silent background auto-compact; rescheduling once"
            );
            tokio::select! {
                biased;
                _ = cancel_token.cancelled() => {
                    debug!(chat_id, "Cancelled rescheduled silent background auto-compact timer");
                    return;
                }
                _ = tokio::time::sleep(Duration::from_secs(BG_COMPACT_BUSY_RESCHEDULE_SECS)) => {}
            }
        };

        let mut turn_guard = TurnGuard::new(session_mgr.clone(), chat_id, generation);

        let workspace = session.get_valid_workspace();
        let deny_paths = default_sensitive_deny_paths();
        let has_idle = crate::executor::has_idle_worker(chat_id);
        let warm_profile = if has_idle {
            crate::executor::persistent::peek_idle_worker_profile(chat_id, &expected_conv_id)
        } else {
            None
        };
        let use_warm_persistent =
            compact_plan_uses_warm_persistent(has_idle, warm_profile.as_ref());

        let plan = if use_warm_persistent && let Some(profile) = warm_profile {
            debug!(
                chat_id,
                conversation_id = %expected_conv_id,
                "Reusing warm parked persistent worker for silent background /compact"
            );
            CompactExecutionPlan {
                backend: ExecutorBackend::Persistent,
                model: profile.model,
                effort: profile.effort,
                mode: profile.mode,
                agent: profile.agent,
                project: profile.project,
                workspace: profile.workspace,
                extra_dirs: profile.extra_dirs,
                sandbox: profile.sandbox,
                remote_agent: profile.remote_agent,
                settings_json: profile.settings_json,
                auto_compact_override_tokens: profile.auto_compact_override_tokens,
            }
        } else {
            // Cold fallback: evict any incompatible warm worker for this chat before one-shot Print.
            crate::executor::evict_chat_worker(chat_id).await;
            let low_model = sibling_model_for_effort(&session.model, Effort::Low)
                .unwrap_or_else(|| session.model.clone());
            CompactExecutionPlan {
                backend: ExecutorBackend::Print,
                model: low_model,
                effort: Effort::Low.as_str().to_string(),
                mode: session.mode.clone(),
                agent: session.agent.clone(),
                project: session.project.clone(),
                workspace,
                extra_dirs: session.extra_dirs.clone(),
                sandbox: session.sandbox,
                remote_agent: session.remote_agent,
                settings_json: build_session_settings_json(Some(false), None, None, &deny_paths),
                auto_compact_override_tokens: None,
            }
        };

        let (stream_tx, mut stream_rx) = mpsc::channel::<StreamEvent>(64);
        let (pid_tx, pid_rx) = tokio::sync::oneshot::channel::<u32>();

        let params = ExecutionParams {
            chat_id,
            prompt: "/compact",
            conversation_id: Some(&expected_conv_id),
            is_first_turn: false,
            workspace: &plan.workspace,
            extra_dirs: &plan.extra_dirs,
            model: &plan.model,
            effort: &plan.effort,
            mode: &plan.mode,
            agent: &plan.agent,
            system_prompt: "",
            sandbox: plan.sandbox,
            project: &plan.project,
            settings_json: plan.settings_json,
            json_schema: None,
            remote_agent: plan.remote_agent,
            disable_slash_commands: false,
            print_timeout_secs: Some(BG_COMPACT_PRINT_TIMEOUT_SECS),
            auto_compact_override_tokens: plan.auto_compact_override_tokens,
            backend: plan.backend,
        };

        let start = Instant::now();
        let exec_fut = Box::pin(AgyExecutor::run_prompt_streaming(
            params,
            stream_tx,
            Some(pid_tx),
            BG_COMPACT_IDLE_TIMEOUT_SECS,
            BG_COMPACT_MAX_EXEC_SECS,
            Some(cancel_token.clone()),
        ));

        let session_mgr_pid = session_mgr.clone();
        let drain_fut = async move {
            let mut pid_rx = Some(pid_rx);
            let mut saw_checkpoint = false;
            loop {
                tokio::select! {
                    biased;
                    pid_res = async {
                        match pid_rx.as_mut() {
                            Some(rx) => rx.await,
                            None => std::future::pending().await,
                        }
                    }, if pid_rx.is_some() => {
                        pid_rx = None;
                        if let Ok(pid) = pid_res {
                            session_mgr_pid.set_pid(chat_id, pid, generation).await;
                        }
                    }
                    maybe_ev = stream_rx.recv() => {
                        let Some(ev) = maybe_ev else { break };
                        if matches!(ev, StreamEvent::Checkpoint) {
                            saw_checkpoint = true;
                        }
                    }
                }
            }
            saw_checkpoint
        };

        let (exec_res, stream_saw_checkpoint) = tokio::join!(exec_fut, drain_fut);
        drop(exec_slot);
        let elapsed_secs = start.elapsed().as_secs_f64();

        match exec_res {
            Ok(res) => {
                if res.status.eq_ignore_ascii_case("CANCELED") || cancel_token.is_cancelled() {
                    debug!(
                        chat_id,
                        generation,
                        tier = tier_label,
                        elapsed_secs,
                        "Silent background auto-compact cancelled cleanly; releasing turn without lockout"
                    );
                    session_mgr.release_turn(chat_id, generation).await;
                    turn_guard.disarm();
                    return;
                }

                let succeeded = res.status.eq_ignore_ascii_case("SUCCESS");
                let saw_cp = stream_saw_checkpoint || res.saw_checkpoint;
                let verified_compact =
                    saw_cp || (succeeded && res.context_tokens.is_some_and(|c| c < threshold));
                if verified_compact {
                    clear_no_drop_streak(chat_id, &expected_conv_id);
                    session_mgr
                        .finish_bg_compact(
                            chat_id,
                            generation,
                            succeeded,
                            res.context_tokens,
                            saw_cp,
                            threshold,
                        )
                        .await;
                    turn_guard.disarm();
                    info!(
                        chat_id,
                        generation,
                        tier = tier_label,
                        backend = plan.backend.as_str(),
                        conversation_id = %expected_conv_id,
                        compact_model = %plan.model,
                        pre_context_tokens,
                        post_context_tokens = ?res.context_tokens,
                        saw_checkpoint = saw_cp,
                        elapsed_secs,
                        "Silent background auto-compact completed"
                    );
                } else if record_no_drop_should_backoff(chat_id, &expected_conv_id) {
                    session_mgr
                        .finish_bg_compact(
                            chat_id,
                            generation,
                            false,
                            res.context_tokens,
                            false,
                            threshold,
                        )
                        .await;
                    turn_guard.disarm();
                    warn!(
                        chat_id,
                        generation,
                        tier = tier_label,
                        backend = plan.backend.as_str(),
                        status = %res.status,
                        post_context_tokens = ?res.context_tokens,
                        elapsed_secs,
                        "Silent background auto-compact ended repeatedly without checkpoint or verified drop; applying failure backoff"
                    );
                } else {
                    session_mgr.release_turn(chat_id, generation).await;
                    turn_guard.disarm();
                    warn!(
                        chat_id,
                        generation,
                        tier = tier_label,
                        backend = plan.backend.as_str(),
                        status = %res.status,
                        post_context_tokens = ?res.context_tokens,
                        elapsed_secs,
                        "Silent background auto-compact ended without checkpoint or verified drop; allowing retry on next idle window"
                    );
                }
            }
            Err(err) => {
                warn!(
                    chat_id,
                    generation,
                    tier = tier_label,
                    elapsed_secs,
                    error = %format!("{err:#}"),
                    "Silent background auto-compact failed"
                );
                session_mgr
                    .finish_bg_compact(chat_id, generation, false, None, false, threshold)
                    .await;
                turn_guard.disarm();
            }
        }
    });

    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::TurnOutcome;

    fn test_mgr(name: &str) -> Arc<SessionManager> {
        let dir = std::env::temp_dir().join(format!(
            "agygram_bg_compact_{}_{}",
            name,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Arc::new(SessionManager::with_storage_path(
            dir.to_string_lossy().into_owned(),
            String::new(),
            "accept-edits".to_string(),
            dir.join("sessions.json"),
        ))
    }

    #[test]
    fn model_aware_soft_cap_applies_claude_and_gpt_limits() {
        assert_eq!(effective_compact_threshold(160_000, ""), 160_000);
        assert_eq!(
            effective_compact_threshold(160_000, "gemini-4-neon-high"),
            160_000
        );
        assert_eq!(
            effective_compact_threshold(160_000, "claude-opus-4-6-thinking"),
            110_000
        );
        assert_eq!(
            effective_compact_threshold(90_000, "claude-sonnet-4-6"),
            90_000
        );
        assert_eq!(
            effective_compact_threshold(160_000, "gpt-oss-120b-medium"),
            80_000
        );
        assert_eq!(effective_compact_threshold(0, "claude-sonnet-4-6"), 0);
    }

    #[tokio::test]
    async fn skips_scheduling_when_below_threshold_or_disabled_or_detached() {
        let mgr = test_mgr("skip_conditions");
        let mut session =
            ChatSession::new("/tmp".into(), String::new(), "auto".into(), "high".into());
        session.conversation_id = Some("conv-1".into());
        session.turn_count = 10;
        session.last_context_tokens = 100_000;

        let cfg = Arc::new(Config {
            auto_compact_threshold_tokens: 160_000,
            auto_compact_idle_secs: 30,
            auto_compact_idle_decay_secs: 1800,
            auto_compact_idle_threshold_tokens: 120_000,
            ..Config::default()
        });

        assert!(!maybe_schedule_background_compact(
            mgr.clone(),
            cfg.clone(),
            1,
            &session,
            false,
            false,
            false,
        ));

        // Tier-2 idle-decay schedules when context is between 120K and 160K.
        session.last_context_tokens = 130_000;
        let (t2_thresh, t2_delay, t2_label) =
            select_compact_tier(&cfg, &session).expect("tier-2 idle-decay selected");
        assert_eq!(t2_thresh, 120_000);
        assert_eq!(t2_delay, Duration::from_secs(1800));
        assert_eq!(t2_label, "tier2_idle_decay");

        // Claude model caps Tier-1 down to 110K.
        session.model = "claude-sonnet-4-6".to_string();
        session.last_context_tokens = 115_000;
        let (cl_thresh, cl_delay, cl_label) =
            select_compact_tier(&cfg, &session).expect("claude tier-1 selected");
        assert_eq!(cl_thresh, 110_000);
        assert_eq!(cl_delay, Duration::from_secs(30));
        assert_eq!(cl_label, "tier1");

        // First compaction works even on Turn 2 (`last_auto_compact_turn == None`).
        session.turn_count = 2;
        session.last_auto_compact_turn = None;
        assert!(maybe_schedule_background_compact(
            mgr.clone(),
            cfg.clone(),
            1,
            &session,
            false,
            false,
            false,
        ));
        mgr.cancel_pending_bg_compact(1);

        // Skips when disabled (threshold == 0), detached, compact turn, or checkpoint already seen.
        let disabled_cfg = Arc::new(Config {
            auto_compact_threshold_tokens: 0,
            ..Config::default()
        });
        assert!(!maybe_schedule_background_compact(
            mgr.clone(),
            disabled_cfg,
            1,
            &session,
            false,
            false,
            false,
        ));
        assert!(!maybe_schedule_background_compact(
            mgr.clone(),
            cfg.clone(),
            1,
            &session,
            true,
            false,
            false,
        ));
        assert!(!maybe_schedule_background_compact(
            mgr.clone(),
            cfg.clone(),
            1,
            &session,
            false,
            true,
            false,
        ));
        assert!(!maybe_schedule_background_compact(
            mgr.clone(),
            cfg.clone(),
            1,
            &session,
            false,
            false,
            true,
        ));
    }

    #[tokio::test]
    async fn pending_timer_cancels_when_user_starts_new_turn() {
        let mgr = test_mgr("cancel_on_new_turn");
        let g = mgr.begin_turn(42).await.unwrap();
        let post = mgr
            .finish_turn(
                42,
                g,
                TurnOutcome {
                    conversation_id: Some("conv-42".into()),
                    status: "SUCCESS",
                    input_chars: 10,
                    output_chars: 10,
                    usage: None,
                    usage_is_cumulative: false,
                    context_tokens: Some(180_000),
                    num_turns: Some(1),
                    saw_checkpoint: false,
                    system_prompt_sent: true,
                    injected_system_prompt_hash: Some(12345),
                    injected_voice_guide: false,
                    injected_widget_guide: false,
                    duration_seconds: Some(2.0),
                    detached: false,
                },
            )
            .await
            .expect("finish_turn returns snapshot");

        let cfg = Arc::new(Config {
            auto_compact_threshold_tokens: 160_000,
            auto_compact_idle_secs: 60,
            ..Config::default()
        });

        assert!(maybe_schedule_background_compact(
            mgr.clone(),
            cfg,
            42,
            &post,
            false,
            false,
            false,
        ));
        assert!(mgr.has_pending_bg_compact(42));

        // A real user turn arriving during the idle window immediately cancels the pending timer.
        let g_user = mgr.begin_turn(42).await.unwrap();
        assert!(!mgr.has_pending_bg_compact(42));
        mgr.release_turn(42, g_user).await;
    }

    #[test]
    fn no_drop_retry_policy_allows_first_retry_then_applies_backoff() {
        let chat_id = 77_001;
        let conv_id = "conv-no-drop-test";
        clear_no_drop_streak(chat_id, conv_id);

        assert!(
            !record_no_drop_should_backoff(chat_id, conv_id),
            "first no-drop miss must allow retry on next eligible idle window"
        );
        assert!(
            record_no_drop_should_backoff(chat_id, conv_id),
            "second consecutive no-drop miss must apply failure backoff"
        );
        // After backoff reset, a fresh cycle starts cleanly again.
        assert!(!record_no_drop_should_backoff(chat_id, conv_id));
        clear_no_drop_streak(chat_id, conv_id);
    }

    #[test]
    fn compact_plan_prefers_warm_persistent_only_when_slash_capable() {
        let mut profile = crate::executor::persistent::WorkerLaunchProfile {
            workspace: "/tmp".to_string(),
            extra_dirs: Vec::new(),
            model: "gemini-4-neon-high".to_string(),
            effort: "high".to_string(),
            mode: "accept-edits".to_string(),
            agent: String::new(),
            sandbox: false,
            project: String::new(),
            settings_json: None,
            remote_agent: false,
            disable_slash_commands: false,
            auto_compact_override_tokens: None,
        };
        assert!(compact_plan_uses_warm_persistent(true, Some(&profile)));
        assert!(!compact_plan_uses_warm_persistent(false, Some(&profile)));
        assert!(!compact_plan_uses_warm_persistent(true, None));

        profile.disable_slash_commands = true;
        assert!(
            !compact_plan_uses_warm_persistent(true, Some(&profile)),
            "warm worker launched with --disable-slash-commands cannot run /compact"
        );

        // Quota-sensitive Opus / XHigh warm workers fall back to low-cost Print /compact.
        profile.disable_slash_commands = false;
        profile.model = "gemini-4-neon-xhigh".to_string();
        assert!(
            !compact_plan_uses_warm_persistent(true, Some(&profile)),
            "xhigh warm worker must not spend xhigh quota on background /compact"
        );
        profile.model = "claude-opus-5-5-high".to_string();
        assert!(
            !compact_plan_uses_warm_persistent(true, Some(&profile)),
            "Opus warm worker must not spend Opus quota on background /compact"
        );
        profile.model = String::new();
        profile.effort = "xhigh".to_string();
        assert!(
            !compact_plan_uses_warm_persistent(true, Some(&profile)),
            "default model with xhigh effort must avoid warm background /compact"
        );
        profile.effort = "high".to_string();
        assert!(
            compact_plan_uses_warm_persistent(true, Some(&profile)),
            "default model with high effort and slash enabled reuses warm worker"
        );
    }
}
