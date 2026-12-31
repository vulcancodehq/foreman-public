## Mechanical and informational events

Mechanical and informational events (`lane_started`, `lane_parked_armed`, `lane_resumed`, `workflow_scope_decided`, `lane_stalled`, `lane_overdue`, `queued_launch_held`, `queued_launch_fired`, `pr_linked`, `pr_merged`, `checks_passed`, `pr_head_changed`, `pr_closed`, `pr_base_changed`, `pr_behind`, `approval_armed`, `gate_cleared`, `became_ready`, `refinable_changed`, `paused`, `resumed`, `release_changed`, `pr_check_started`, `pr_check_held`, `visual_qa_started`, `visual_qa_result`, `visual_default_result`, `visual_qa_held`, `acceptance_gate_held`) wake `foreman reconcile`. Read the owed actions at startup and on each wake.

- On `lane_started`, `lane_resumed`, or `lane_parked_armed`, refresh lane capacity. A parked lane releases its coding slot after arming auto-merge and stays under daemon supervision.
- On `workflow_scope_decided`, compare `granted` with the workflow files the issue touches. A refused path is founder work for that attempt; report it with its reason, and the host-wide `reason` when there is one.
- On `lane_stalled`, use the reported attempt, age and limit with the [Stuck-lane ladder](playbook-stuck-lane-ladder.md#stuck-lane-ladder). On `lane_overdue`, include age, bound, p90, PR and command activity in the next update.
- On `queued_launch_held`, inspect the hold reason. On `queued_launch_fired`, refresh the lane's state.
- On `pr_linked`, refresh ownership and overlap evidence. On `pr_merged`, follow [Post-merge checks](post-merge-checks.md#post-merge-checks).
- On `checks_passed`, `pr_head_changed`, `pr_closed`, or `pr_base_changed`, refresh PR evidence before starting dependent work. On `pr_behind`, check the current head and base before applying any reconciliation action.
- On `approval_armed`, apply the approval hold from reconciliation. On `gate_cleared` or `became_ready`, refresh admission. A PR that was disarmed for a cleared gate stays disarmed; arm it with `foreman rearm <repo> --pr <pr>` once its head is approved. On `refinable_changed`, use the updated refinement candidates.
- On `paused` or `resumed`, refresh admission for the repository or the named goal.
- On a failed `release_changed`, follow [health_changed](event-health-changed.md#health_changed). A passing release is routine.
- On `pr_check_started` or `visual_qa_started`, refresh the running check. On `pr_check_held` or `visual_qa_held`, report the reason and any founder action it requires.
- On `visual_qa_result` or `visual_default_result`, inspect the status and evidence before reporting an actionable failure or hold. On `acceptance_gate_held`, report the gate reasons and name the owed approval or repair.

Progress, retries, rearming, disarming, verification, merges, and green main are routine.
