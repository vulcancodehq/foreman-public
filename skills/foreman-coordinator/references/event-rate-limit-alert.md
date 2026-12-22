### `rate_limit_alert`

Report `resource`, `remaining`, and `reset_unix` once. Keep the `foreman events` stream and active lanes running, and do not start another heavy snapshot, reconcile, plan, or refinement pass on quiet wakes before `reset_unix`.

On `rate_limit_alert`, retain `resource`, `remaining`, and `reset_unix`, keep the event stream and active lanes running, and defer heavy tracker reads until `reset_unix`. Never signal or stop running lanes because GitHub reads deferred.
