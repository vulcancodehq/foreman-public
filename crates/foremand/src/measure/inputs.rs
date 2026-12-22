use crate::error::{ForemandError, ForemandResult};
use foreman_contract::body::PerformanceObligation;
use foreman_contract::config::{ForemanConfig, PerformanceWorkload, WorkloadBudget};
use foreman_contract::sha256::sha256_hex;

pub(crate) fn declaration_identity(config_yaml: &str) -> String {
    sha256_hex(config_yaml.replace("\r\n", "\n").as_bytes())
}

pub(super) fn workload_digest(
    workload: &str,
    input_class: &str,
    declaration: &str,
    output: &str,
) -> String {
    declaration_identity(&format!(
        "foreman-workload-v1\n{workload}\n{input_class}\n{declaration}\n{output}"
    ))
}

pub(crate) fn spec_digest(fence: &str) -> String {
    declaration_identity(fence)
}

pub(super) fn find_workload<'a>(
    config: &'a ForemanConfig,
    obligation: &PerformanceObligation,
) -> Option<&'a PerformanceWorkload> {
    let mut matching = config
        .performance
        .as_ref()?
        .workloads
        .iter()
        .filter(|w| w.id == obligation.workload);
    let workload = matching.next()?;
    (matching.next().is_none() && workload.input_classes.contains(&obligation.input_class))
        .then_some(workload)
}

pub(super) fn effective_budget(
    workload: &PerformanceWorkload,
    obligation: &PerformanceObligation,
) -> Option<WorkloadBudget> {
    let mut budget = workload.budgets.get(&obligation.input_class)?.clone();
    if let Some(ceiling) = obligation.budget {
        budget.ceiling = ceiling;
    }
    Some(budget)
}

pub(super) fn require_finite_number(value: f64, field: &str) -> ForemandResult<()> {
    serde_json::Number::from_f64(value)
        .map(|_| ())
        .ok_or_else(|| ForemandError::Plan(format!("non-finite performance number in {field}")))
}

#[cfg(test)]
mod tests {
    use super::require_finite_number;

    #[test]
    fn performance_numbers_refuse_non_finite_values() {
        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(require_finite_number(value, "ceiling").is_err());
        }
        assert!(require_finite_number(f64::MAX, "ceiling").is_ok());
    }
}
