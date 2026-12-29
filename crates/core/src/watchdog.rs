//! Deterministic turn health from execution and guard telemetry only.
use crate::TurnStatus;
use openharness_protocol::{TurnStopReason, WatchdogAssessment};
use openharness_session::WatchdogTurnSummary;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct WatchdogConfig {
    pub enabled: bool,
    pub window_size: usize,
    pub health_threshold: f64,
    pub window_turn_warn_threshold: f64,
    pub min_tool_calls_for_failure_rate: u64,
    pub tool_failure_rate_threshold: f64,
    pub repeat_block_threshold: u64,
    pub custom_tool_consecutive_fail_limit: u64,
}

impl Default for WatchdogConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            window_size: 3,
            health_threshold: 0.45,
            window_turn_warn_threshold: 0.65,
            min_tool_calls_for_failure_rate: 2,
            tool_failure_rate_threshold: 0.75,
            repeat_block_threshold: 2,
            custom_tool_consecutive_fail_limit: 2,
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct WatchdogTurnTelemetry {
    pub turn_id: String,
    pub active_bundle_sha256: Option<String>,
    pub parent_sha256: Option<String>,
    pub domain_scope: Option<String>,
    pub status: TurnStatus,
    pub stop_reason: TurnStopReason,
    pub steps: u64,
    pub max_steps: u64,
    pub budget_exhausted: bool,
    pub closeout_missing: bool,
    pub repeat_blocks: u64,
    pub inspection_loop_warnings: u64,
    pub bash_calls: u64,
    pub bash_failures: u64,
    pub custom_tool_invoke_calls: u64,
    pub custom_tool_invoke_failures: u64,
    pub max_custom_tool_consecutive_failures: u64,
}

#[derive(Default)]
pub struct RollbackWatchdog {
    pub config: WatchdogConfig,
}

impl RollbackWatchdog {
    pub fn new(config: WatchdogConfig) -> Self {
        Self { config }
    }

    /// The current turn occupies one slot. Replaying a turn replaces its sample.
    pub fn assess(
        &self,
        t: &WatchdogTurnTelemetry,
        window: &mut Vec<WatchdogTurnSummary>,
    ) -> WatchdogAssessment {
        let c = &self.config;
        let mut score: f64 = 1.0;
        let mut reasons = Vec::new();
        if t.status == TurnStatus::Failed {
            score -= 0.60;
            reasons.push("turn_failed".into());
        }
        if t.budget_exhausted || t.stop_reason == TurnStopReason::StepBudgetExhausted {
            score -= 0.45;
            reasons.push("step_budget_exhausted".into());
        }
        if t.closeout_missing || t.stop_reason == TurnStopReason::CloseoutArtifactsMissing {
            score -= 0.40;
            reasons.push("closeout_artifacts_missing".into());
        }
        if t.repeat_blocks >= c.repeat_block_threshold {
            score -= 0.35;
            reasons.push("repeat_loop_blocked_surge".into());
        } else if t.repeat_blocks == 1 {
            score -= 0.10;
        }
        score -= 0.15 * t.inspection_loop_warnings.min(2) as f64;
        let calls = t.bash_calls.saturating_add(t.custom_tool_invoke_calls);
        let failures = t
            .bash_failures
            .saturating_add(t.custom_tool_invoke_failures);
        if calls >= c.min_tool_calls_for_failure_rate
            && calls > 0
            && failures as f64 / calls as f64 >= c.tool_failure_rate_threshold
        {
            score -= 0.35;
            reasons.push("tool_failure_rate_spike".into());
        }
        if t.max_custom_tool_consecutive_failures >= c.custom_tool_consecutive_fail_limit {
            score -= 0.40;
            reasons.push("custom_tool_repeated_failure".into());
        }
        let health_score = score.clamp(0.0, 1.0);
        window
            .retain(|s| s.active_bundle_sha256 == t.active_bundle_sha256 && s.turn_id != t.turn_id);
        window.drain(..window.len().saturating_sub(c.window_size.saturating_sub(1)));
        if health_score < c.window_turn_warn_threshold
            && window
                .iter()
                .any(|s| s.health_score < c.window_turn_warn_threshold)
        {
            reasons.push("window_degradation_streak".into());
        }
        window.push(WatchdogTurnSummary {
            turn_id: t.turn_id.clone(),
            active_bundle_sha256: t.active_bundle_sha256.clone(),
            health_score,
            reasons: reasons.clone(),
        });
        let degradation_detected =
            c.enabled && (!reasons.is_empty() || health_score < c.health_threshold);
        WatchdogAssessment {
            health_score,
            degradation_detected,
            reasons,
            recommended_rollback_sha256: if degradation_detected {
                t.parent_sha256.clone()
            } else {
                None
            },
            window_turns_evaluated: window.len(),
            evaluated_at_step: t.steps,
        }
    }
}
