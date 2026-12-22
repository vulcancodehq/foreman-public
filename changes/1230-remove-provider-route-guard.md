# feat(lanes): restore provider implementer fallbacks

## What changed

Remove the temporary provider-route guard from capacity, plan, launch, resume and notify. Provider routes use normal credit checks and the existing routed-account identity refusal. Document the required repository-pin and routed-account rollout before upgrading.

## Why

The repository binding and separate routed account now provide the credential boundary needed to restore implementer fallbacks when primary capacity is exhausted.
