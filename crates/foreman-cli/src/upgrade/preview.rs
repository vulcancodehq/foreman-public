use serde::Serialize;

use super::UpgradeStep;

/// A step that asks for a `sudo` password, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct SudoPrompt {
    pub(super) step: String,
    pub(super) reason: String,
}

#[derive(Default)]
pub(super) struct Preview {
    pub(super) steps: Vec<UpgradeStep>,
    pub(super) sudo_prompts: Vec<SudoPrompt>,
}

impl Preview {
    pub(super) fn step(
        &mut self,
        step: impl Into<String>,
        status: &'static str,
        detail: impl Into<String>,
    ) {
        self.steps.push(UpgradeStep::new(step, status, detail));
    }

    pub(super) fn sudo(&mut self, step: impl Into<String>, reason: impl Into<String>) {
        self.sudo_prompts.push(SudoPrompt {
            step: step.into(),
            reason: reason.into(),
        });
    }
}

pub(super) fn format_sudo_prompts(
    prompts: &[SudoPrompt],
    target_assets_inspected: Option<bool>,
) -> Vec<String> {
    let none = if prompts.is_empty() { " none" } else { "" };
    let mut lines = vec![format!("  sudo prompts:{none}")];
    lines.extend(
        prompts
            .iter()
            .map(|prompt| format!("    {}: {}", prompt.step, prompt.reason)),
    );
    if target_assets_inspected == Some(false) {
        lines.push("  The target release's plist templates and helper digests are only checked after download, and a change to either adds a prompt".to_owned());
    }
    lines
}
