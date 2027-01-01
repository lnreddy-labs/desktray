use crate::config::PolicyConfig;
use crate::models::{ActionKind, ActionRequest, ActionRiskLevel, SafetyMode};

/// Decision returned by DeskTray's hard local safety policy before any actuation executes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyDecision {
    Allow,
    RequireApproval { reason: String },
    Deny { reason: String },
}

/// Evaluates desktop/browser actions against local `Observe` / `Confirm` / `Execute` rules.
#[derive(Debug, Clone)]
pub struct PolicyEngine {
    cfg: PolicyConfig,
}

impl PolicyEngine {
    pub fn new(cfg: PolicyConfig) -> Self {
        Self { cfg }
    }

    pub fn mode(&self) -> SafetyMode {
        self.cfg.mode
    }

    pub fn set_mode(&mut self, mode: SafetyMode) {
        self.cfg.mode = mode;
    }

    pub fn approval_ttl_secs(&self) -> u64 {
        self.cfg.approval_ttl_secs
    }

    pub fn config(&self) -> &PolicyConfig {
        &self.cfg
    }

    /// Classify the intrinsic risk level of an action for diagnostics and batch pre-validation.
    pub fn classify_risk(&self, req: &ActionRequest, target_label: Option<&str>) -> ActionRiskLevel {
        if !req.action.is_mutating() {
            return ActionRiskLevel::ReadOnly;
        }
        if matches!(req.action, ActionKind::OpenApp | ActionKind::EnsureAppOpen) {
            if let Some(app) = req.app.as_deref() {
                let norm = normalize_app_name(app);
                if self
                    .cfg
                    .blocked_apps
                    .iter()
                    .any(|b| normalize_app_name(b) == norm)
                {
                    return ActionRiskLevel::Blocked;
                }
            }
        }
        if matches!(
            req.action,
            ActionKind::OpenUrl | ActionKind::BrowserNavigate | ActionKind::BrowserNewTab
        ) {
            if let Some(url) = req.url.as_deref() {
                let lower = url.trim().to_ascii_lowercase();
                if lower.starts_with("javascript:")
                    || lower.starts_with("file:")
                    || lower.starts_with("vbscript:")
                {
                    return ActionRiskLevel::Blocked;
                }
            }
        }
        if matches!(
            req.action,
            ActionKind::CloseWindow | ActionKind::BrowserCloseOtherTabs
        ) {
            return ActionRiskLevel::High;
        }
        if let Some(label) = target_label {
            let lower = label.to_ascii_lowercase();
            if self
                .cfg
                .risky_labels
                .iter()
                .any(|kw| lower.contains(&kw.to_ascii_lowercase()))
            {
                return ActionRiskLevel::High;
            }
        }
        if req.action == ActionKind::PressKeys {
            if let Some(keys) = req.text.as_deref() {
                let lower = keys.to_ascii_lowercase();
                if lower.contains("alt+f4")
                    || lower.contains("win+r")
                    || lower.contains("ctrl+shift+del")
                {
                    return ActionRiskLevel::High;
                }
            }
            return ActionRiskLevel::Medium;
        }
        if req.action.is_potentially_destructive() {
            return ActionRiskLevel::Medium;
        }
        ActionRiskLevel::Low
    }

    /// Evaluate a requested action. `target_label` should be the resolved UIA/CDP element name when known.
    pub fn evaluate(&self, req: &ActionRequest, target_label: Option<&str>) -> PolicyDecision {
        // 1. Hard-blocked executables are always denied in every mode (both open_app and ensure_app_open).
        if matches!(req.action, ActionKind::OpenApp | ActionKind::EnsureAppOpen) {
            if let Some(app) = req.app.as_deref() {
                let norm = normalize_app_name(app);
                if self
                    .cfg
                    .blocked_apps
                    .iter()
                    .any(|b| normalize_app_name(b) == norm)
                {
                    return PolicyDecision::Deny {
                        reason: format!("app '{app}' is on the hard-blocked list"),
                    };
                }
                if !self.cfg.allowed_apps.is_empty()
                    && !self
                        .cfg
                        .allowed_apps
                        .iter()
                        .any(|a| normalize_app_name(a) == norm)
                {
                    return match self.cfg.mode {
                        SafetyMode::Observe => PolicyDecision::Deny {
                            reason: format!("observe mode blocks launching '{app}'"),
                        },
                        SafetyMode::Confirm | SafetyMode::Execute => {
                            if req.approved_id.is_some() {
                                PolicyDecision::Allow
                            } else {
                                PolicyDecision::RequireApproval {
                                    reason: format!("app '{app}' is not in policy.allowed_apps"),
                                }
                            }
                        }
                    };
                }
            }
        }

        // 2. Reject obviously dangerous URL schemes.
        if matches!(
            req.action,
            ActionKind::OpenUrl | ActionKind::BrowserNavigate | ActionKind::BrowserNewTab
        ) {
            if let Some(url) = req.url.as_deref() {
                let lower = url.trim().to_ascii_lowercase();
                if lower.starts_with("javascript:")
                    || lower.starts_with("file:")
                    || lower.starts_with("vbscript:")
                {
                    return PolicyDecision::Deny {
                        reason: format!("URL scheme is blocked for safety: '{url}'"),
                    };
                }
            }
        }

        // 3. Raw input flag.
        if matches!(req.action, ActionKind::ClickPoint | ActionKind::PressKeys)
            && !self.cfg.allow_raw_input
        {
            return PolicyDecision::Deny {
                reason: "raw pointer/keyboard input is disabled in policy.allow_raw_input"
                    .to_string(),
            };
        }

        // 4. Observe mode blocks all mutating actions, while allowing read-only inspection steps.
        if self.cfg.mode == SafetyMode::Observe && req.action.is_mutating() {
            return PolicyDecision::Deny {
                reason: format!(
                    "safety mode is 'observe' (read-only); '{}' blocked",
                    req.action.as_str()
                ),
            };
        }

        // Read-only actions are always allowed.
        if !req.action.is_mutating() {
            return PolicyDecision::Allow;
        }

        // 5. Already approved by a human (via tray, MCP client, or voice confirm).
        if req.approved_id.is_some() {
            return PolicyDecision::Allow;
        }

        // 6. Execute mode allows non-blocked actions immediately.
        if self.cfg.mode == SafetyMode::Execute {
            return PolicyDecision::Allow;
        }

        // 7. Confirm mode: check risky actions and risky element labels.
        if req.action == ActionKind::CloseWindow {
            return PolicyDecision::RequireApproval {
                reason: "closing windows may discard unsaved work".to_string(),
            };
        }
        if req.action == ActionKind::BrowserCloseOtherTabs {
            return PolicyDecision::RequireApproval {
                reason: "closing multiple browser tabs may discard unsaved page state".to_string(),
            };
        }

        if let Some(label) = target_label {
            let lower = label.to_ascii_lowercase();
            if let Some(hit) = self
                .cfg
                .risky_labels
                .iter()
                .find(|kw| lower.contains(&kw.to_ascii_lowercase()))
            {
                return PolicyDecision::RequireApproval {
                    reason: format!("target label '{label}' matched risky keyword '{hit}'"),
                };
            }
        }

        // Pressing dangerous hotkeys (Ctrl+Alt+Del, Alt+F4, Win+R) requires approval in confirm mode.
        if req.action == ActionKind::PressKeys {
            if let Some(keys) = req.text.as_deref() {
                let lower = keys.to_ascii_lowercase();
                if lower.contains("alt+f4")
                    || lower.contains("win+r")
                    || lower.contains("ctrl+shift+del")
                {
                    return PolicyDecision::RequireApproval {
                        reason: format!("key combo '{keys}' requires confirmation"),
                    };
                }
            }
        }

        PolicyDecision::Allow
    }
}

pub(crate) fn normalize_app_name(raw: &str) -> String {
    let trimmed = raw.trim().trim_matches('"');
    let base = trimmed
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(trimmed)
        .to_ascii_lowercase();
    base.strip_suffix(".exe").unwrap_or(&base).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(action: ActionKind) -> ActionRequest {
        ActionRequest::simple(action)
    }

    #[test]
    fn blocks_hard_denied_apps_even_in_execute_mode() {
        let mut policy = PolicyEngine::new(PolicyConfig::default());
        policy.set_mode(SafetyMode::Execute);
        let mut r = req(ActionKind::OpenApp);
        r.app = Some("C:\\Windows\\regedit.exe".into());
        assert!(matches!(policy.evaluate(&r, None), PolicyDecision::Deny { .. }));
    }

    #[test]
    fn requires_approval_for_risky_button_in_confirm_mode() {
        let policy = PolicyEngine::new(PolicyConfig::default());
        let r = req(ActionKind::Click);
        assert!(matches!(
            policy.evaluate(&r, Some("Send Email")),
            PolicyDecision::RequireApproval { .. }
        ));
    }

    #[test]
    fn allows_approved_risky_action() {
        let policy = PolicyEngine::new(PolicyConfig::default());
        let mut r = req(ActionKind::Click);
        r.approved_id = Some("appr-1".into());
        assert_eq!(policy.evaluate(&r, Some("Send Email")), PolicyDecision::Allow);
    }

    #[test]
    fn observe_blocks_mutations() {
        let mut policy = PolicyEngine::new(PolicyConfig::default());
        policy.set_mode(SafetyMode::Observe);
        let r = req(ActionKind::Click);
        assert!(matches!(policy.evaluate(&r, Some("Next")), PolicyDecision::Deny { .. }));
    }

    #[test]
    fn blocks_javascript_urls() {
        let policy = PolicyEngine::new(PolicyConfig::default());
        let mut r = req(ActionKind::BrowserNavigate);
        r.url = Some("javascript:alert(1)".into());
        assert!(matches!(policy.evaluate(&r, None), PolicyDecision::Deny { .. }));
    }
}
