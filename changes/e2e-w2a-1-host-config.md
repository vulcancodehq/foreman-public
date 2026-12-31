# test(macos-e2e): cover provider routing, resume policy, and backend-only doctor

## What changed

- The loopback lifecycle scenario exhausts `claude` and checks the refusal of `--route primary`, the failover to a route of a provider from `/etc/foreman/providers.json`, and the return after `capacity-clear`. It also checks that `resume_thread_policy: fresh_on_clean_checkpoint` starts a new conversation for a lane resumed after a failed check.
- The isolation scenario checks which `model-env.json` files `lane-exec` refuses as `foreman-routed`. The provisioning scenario checks that `foreman doctor --strict` passes with `disable_visual_qa: true`.

## Why

These behaviors depend on root-owned files, separate accounts and a restarted daemon, which the Rust tests replace with fakes.

## Decisions

- Every changed file is restored on its own, also after an interruption, and a failed restoration is reported beside the failure that came before it.
- While `disable_visual_qa` is set, the suite waits with `foreman ping`, because `v2-status` does not declare that setting.
