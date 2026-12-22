# feat(issues): file explicitly requested work before repository onboarding

## What changed

Add explicit unmanaged issue creation using existing repository capabilities, exact-match reconciliation for every create, and uncertain-outcome reporting. Personal repositories retain milestones when issue types are unavailable. Definite GraphQL rejections stop with their diagnostic; uncertain failures preserve it for reconciliation. Issue filing accepts a founder-named repository without a checkout and uses a direct filing request or scoped grant as authority after showing the payload and dry run.

## Why

Founders can record one issue before onboarding a tracker while planning and launch remain behind the existing configuration and contract gates. Retries check for a matching recent issue before creating again.
