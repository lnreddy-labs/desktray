//! Generic Multi-Action Execution Plan schema, DAG validation, variable interpolation,
//! conditional branching, and structured diagnostic reporting.

use anyhow::{anyhow, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

use crate::models::{
    ActionKind, ActionRequest, ActionRiskLevel, ActionStatus, ElementSelector, StrategyRecord,
    VisualPolicy,
};
use crate::verify::{Postcondition, VerificationReport};

/// Policy for handling a step failure within a multi-action plan.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepFailurePolicy {
    /// Inherit the plan-level `stop_on_failure` setting.
    #[default]
    Inherit,
    /// Stop executing subsequent steps immediately.
    Stop,
    /// Record the failure and continue executing non-dependent steps.
    Continue,
    /// Attempt deterministic checkpoint recovery (refocus/reacquire) and continue if possible.
    RecoverCheckpoint,
}

/// Optional deterministic retry policy for a plan step.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetryPolicy {
    #[serde(default = "default_retry_attempts")]
    pub max_attempts: u32,
    #[serde(default = "default_retry_delay_ms")]
    pub delay_ms: u64,
    /// Must be explicitly `true` to retry non-idempotent actions (e.g. `type_text`, `click`).
    #[serde(default)]
    pub allow_non_idempotent: bool,
}

fn default_retry_attempts() -> u32 {
    2
}

fn default_retry_delay_ms() -> u64 {
    120
}

/// Conditional execution predicate for a step inside a plan.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StepCondition {
    Always,
    IfStepSucceeded { step_id: String },
    IfStepFailed { step_id: String },
    IfVarEquals { var: String, value: String },
    IfVarContains { var: String, substring: String },
    IfVarTruthy { var: String },
    IfCheck { check: Postcondition },
}

/// Single step inside a multi-action `ExecutionPlan`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanStep {
    pub id: String,
    #[serde(alias = "type")]
    pub action: ActionKind,
    #[serde(default)]
    pub target_ref: Option<String>,
    #[serde(default)]
    pub selector: Option<ElementSelector>,
    #[serde(default)]
    pub window_id: Option<String>,
    #[serde(default)]
    pub tab_id: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub app: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub x: Option<i32>,
    #[serde(default)]
    pub y: Option<i32>,
    #[serde(default)]
    pub delta_y: Option<i32>,
    #[serde(default)]
    pub reason: Option<String>,
    /// Upstream step IDs that must succeed before this step executes.
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// Optional condition evaluated locally before executing this step.
    #[serde(default)]
    pub condition: Option<StepCondition>,
    /// Local preconditions that must pass before executing this step.
    #[serde(default)]
    pub preconditions: Vec<Postcondition>,
    /// Local postconditions verified after executing this step (zero LLM calls).
    #[serde(default)]
    pub postconditions: Vec<Postcondition>,
    /// Optional retry policy for transient failures.
    #[serde(default)]
    pub retry: Option<RetryPolicy>,
    /// Optional per-step timeout in milliseconds.
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub on_failure: StepFailurePolicy,
    /// Mark this step as an explicit visual verification checkpoint.
    #[serde(default)]
    pub visual_checkpoint: bool,
    /// Capture a deterministic recovery checkpoint before running this step.
    #[serde(default)]
    pub checkpoint: bool,
    /// Store step output (text or JSON) under this variable name for downstream `{{var}}` interpolation.
    #[serde(default)]
    pub save_output_as: Option<String>,
}

impl PlanStep {
    pub fn simple(id: impl Into<String>, action: ActionKind) -> Self {
        Self {
            id: id.into(),
            action,
            target_ref: None,
            selector: None,
            window_id: None,
            tab_id: None,
            text: None,
            app: None,
            url: None,
            args: vec![],
            x: None,
            y: None,
            delta_y: None,
            reason: None,
            depends_on: vec![],
            condition: None,
            preconditions: vec![],
            postconditions: vec![],
            retry: None,
            timeout_ms: None,
            on_failure: StepFailurePolicy::Inherit,
            visual_checkpoint: false,
            checkpoint: false,
            save_output_as: None,
        }
    }

    /// Materialize an `ActionRequest` for this step with execution context defaults & `{{var}}` interpolation.
    #[allow(clippy::too_many_arguments)]
    pub fn to_action_request(
        &self,
        session_id: &str,
        default_app: Option<&str>,
        active_window_id: Option<&str>,
        active_tab_id: Option<&str>,
        vars: &HashMap<String, String>,
        dry_run: bool,
        approved_id: Option<&str>,
    ) -> ActionRequest {
        let app = self
            .app
            .as_deref()
            .map(|s| interpolate(s, vars))
            .or_else(|| {
                if matches!(self.action, ActionKind::OpenApp | ActionKind::EnsureAppOpen) {
                    default_app.map(|s| interpolate(s, vars))
                } else {
                    None
                }
            });
        ActionRequest {
            action: self.action,
            target_ref: self.target_ref.as_deref().map(|s| interpolate(s, vars)),
            window_id: self
                .window_id
                .as_deref()
                .map(|s| interpolate(s, vars))
                .or_else(|| active_window_id.map(String::from)),
            tab_id: self
                .tab_id
                .as_deref()
                .map(|s| interpolate(s, vars))
                .or_else(|| active_tab_id.map(String::from)),
            text: self.text.as_deref().map(|s| interpolate(s, vars)),
            app,
            url: self.url.as_deref().map(|s| interpolate(s, vars)),
            args: self.args.iter().map(|a| interpolate(a, vars)).collect(),
            x: self.x,
            y: self.y,
            delta_y: self.delta_y,
            dry_run,
            reason: self
                .reason
                .clone()
                .or_else(|| Some(format!("plan_step:{}", self.id))),
            skip_verify: true, // Plan executor owns structured postcondition verification.
            approved_id: approved_id.map(String::from),
            session_id: Some(session_id.to_string()),
            selector: self.selector.clone(),
            timeout_ms: self.timeout_ms,
            expected_app: default_app.map(String::from),
        }
    }
}

/// Multi-action execution plan submitted in a single MCP/REST invocation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecutionPlan {
    #[serde(default)]
    pub plan_id: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub application: Option<String>,
    #[serde(default)]
    pub window_id: Option<String>,
    #[serde(default)]
    pub tab_id: Option<String>,
    #[serde(alias = "steps")]
    pub actions: Vec<PlanStep>,
    #[serde(default = "default_true")]
    pub stop_on_failure: bool,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub visual_policy: Option<VisualPolicy>,
    #[serde(default)]
    pub guard_foreground: Option<bool>,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub approved_id: Option<String>,
    #[serde(default)]
    pub initial_vars: HashMap<String, String>,
}

fn default_true() -> bool {
    true
}

/// Terminal or intermediate status of an `ExecutionPlan`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanStatus {
    Completed,
    PartialSuccess,
    Failed,
    WaitingApproval,
    Denied,
    Cancelled,
    TimedOut,
    DryRun,
}

/// Structured outcome of one step inside an `ExecutionPlan`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepExecutionResult {
    pub step_id: String,
    pub action: String,
    pub status: ActionStatus,
    pub skipped: bool,
    pub execution_ok: bool,
    pub verification_ok: Option<bool>,
    pub message: String,
    pub attempts: u32,
    pub risk_level: ActionRiskLevel,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recovery_actions: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strategy: Option<StrategyRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<VerificationReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visual_frame_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    pub duration_ms: u64,
}

/// Diagnostic trace entry recorded during plan execution.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceEntry {
    pub at: DateTime<Utc>,
    pub step_id: Option<String>,
    pub phase: String,
    pub detail: String,
}

/// Concise, machine-readable execution report returned after a batch plan completes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanExecutionReport {
    pub execution_id: String,
    pub plan_id: String,
    pub session_id: String,
    pub status: PlanStatus,
    pub summary: String,
    pub total_steps: usize,
    pub succeeded_steps: usize,
    pub failed_steps: usize,
    pub skipped_steps: usize,
    pub recovery_attempts: u32,
    pub screenshot_count: usize,
    pub uia_calls: u64,
    pub duration_ms: u64,
    pub needs_agent_reasoning: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub escalation_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub approval_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub outputs: HashMap<String, Value>,
    pub steps: Vec<StepExecutionResult>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trace: Vec<TraceEntry>,
}

/// Validate plan structure, step bounds, duplicate IDs, and acyclic dependency ordering.
pub fn validate_plan(plan: &ExecutionPlan, max_steps: usize) -> Result<()> {
    if plan.actions.is_empty() {
        return Err(anyhow!("execution plan must contain at least one action"));
    }
    if plan.actions.len() > max_steps {
        return Err(anyhow!(
            "execution plan has {} steps, exceeding limit of {}",
            plan.actions.len(),
            max_steps
        ));
    }

    let mut seen: HashSet<&str> = HashSet::with_capacity(plan.actions.len());
    for step in &plan.actions {
        if step.id.trim().is_empty() {
            return Err(anyhow!("every plan step must have a non-empty 'id'"));
        }
        if !seen.insert(step.id.as_str()) {
            return Err(anyhow!("duplicate step id '{}' in execution plan", step.id));
        }
        for dep in &step.depends_on {
            if dep == &step.id {
                return Err(anyhow!("step '{}' cannot depend on itself", step.id));
            }
            if !seen.contains(dep.as_str()) {
                return Err(anyhow!(
                    "step '{}' depends on '{}' which is not defined earlier in the plan",
                    step.id,
                    dep
                ));
            }
        }
    }
    Ok(())
}

/// Replace `{{var_name}}` placeholders with values captured during execution.
pub fn interpolate(input: &str, vars: &HashMap<String, String>) -> String {
    if !input.contains("{{") || vars.is_empty() {
        return input.to_string();
    }
    let mut out = input.to_string();
    for (k, v) in vars {
        let token = format!("{{{{{k}}}}}");
        if out.contains(&token) {
            out = out.replace(&token, v);
        }
    }
    out
}

/// Interpolate variables inside postcondition string fields.
pub fn interpolate_postcondition(
    p: &Postcondition,
    vars: &HashMap<String, String>,
) -> Postcondition {
    match p {
        Postcondition::WindowExists {
            app_or_title,
            window_id,
        } => Postcondition::WindowExists {
            app_or_title: app_or_title.as_deref().map(|s| interpolate(s, vars)),
            window_id: window_id.as_deref().map(|s| interpolate(s, vars)),
        },
        Postcondition::WindowClosed {
            window_id,
            app_or_title,
        } => Postcondition::WindowClosed {
            window_id: window_id.as_deref().map(|s| interpolate(s, vars)),
            app_or_title: app_or_title.as_deref().map(|s| interpolate(s, vars)),
        },
        Postcondition::WindowFocused {
            app_or_title,
            window_id,
        } => Postcondition::WindowFocused {
            app_or_title: app_or_title.as_deref().map(|s| interpolate(s, vars)),
            window_id: window_id.as_deref().map(|s| interpolate(s, vars)),
        },
        Postcondition::ControlValueEquals {
            selector,
            expected,
            window_id,
        } => Postcondition::ControlValueEquals {
            selector: selector.clone(),
            expected: interpolate(expected, vars),
            window_id: window_id.as_deref().map(|s| interpolate(s, vars)),
        },
        Postcondition::ControlValueContains {
            selector,
            substring,
            window_id,
        } => Postcondition::ControlValueContains {
            selector: selector.clone(),
            substring: interpolate(substring, vars),
            window_id: window_id.as_deref().map(|s| interpolate(s, vars)),
        },
        Postcondition::DocumentContains {
            expected,
            window_id,
        } => Postcondition::DocumentContains {
            expected: interpolate(expected, vars),
            window_id: window_id.as_deref().map(|s| interpolate(s, vars)),
        },
        Postcondition::DocumentEquals {
            expected,
            window_id,
        } => Postcondition::DocumentEquals {
            expected: interpolate(expected, vars),
            window_id: window_id.as_deref().map(|s| interpolate(s, vars)),
        },
        Postcondition::BrowserUrlContains { substring, tab_id } => {
            Postcondition::BrowserUrlContains {
                substring: interpolate(substring, vars),
                tab_id: tab_id.as_deref().map(|s| interpolate(s, vars)),
            }
        }
        Postcondition::BrowserUrlEquals { expected, tab_id } => Postcondition::BrowserUrlEquals {
            expected: interpolate(expected, vars),
            tab_id: tab_id.as_deref().map(|s| interpolate(s, vars)),
        },
        Postcondition::FileExists { path, min_bytes } => Postcondition::FileExists {
            path: interpolate(path, vars),
            min_bytes: *min_bytes,
        },
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_dag_and_rejects_cycles_or_missing_deps() {
        let mut s1 = PlanStep::simple("s1", ActionKind::EnsureAppOpen);
        s1.app = Some("notepad".into());
        let mut s2 = PlanStep::simple("s2", ActionKind::ReadContent);
        s2.depends_on = vec!["s1".into()];

        let plan = ExecutionPlan {
            plan_id: None,
            session_id: Some("sess-1".into()),
            application: Some("notepad".into()),
            window_id: None,
            tab_id: None,
            actions: vec![s1, s2],
            stop_on_failure: true,
            timeout_ms: None,
            visual_policy: None,
            guard_foreground: None,
            dry_run: false,
            approved_id: None,
            initial_vars: HashMap::new(),
        };
        assert!(validate_plan(&plan, 50).is_ok());

        let mut bad = plan.clone();
        bad.actions[0].depends_on = vec!["s2".into()];
        assert!(validate_plan(&bad, 50).is_err());
    }

    #[test]
    fn interpolates_context_variables() {
        let mut vars = HashMap::new();
        vars.insert("greeting".into(), "Hello Jarvis".into());
        assert_eq!(interpolate("Say: {{greeting}}!", &vars), "Say: Hello Jarvis!");
    }
}
