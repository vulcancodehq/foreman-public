### Running-lane notices

**Running-lane notices.** Inspect active lanes with `foreman lanes <repo> --json` (`state` of `running`, `parked_armed`, or `resuming`). Record structured coordinator notices with `foreman notify <repo> --kind <info|warning|action_required|stall|health|release|rate_limit> --message '<notice>' --issue <issue> [--pr <pr>] --json`. When a dependency merges (`pr_merged`) and a `parked_armed` or `exited` lane hits a conflict (`pr_conflict_detected`), resume it with `foreman resume <repo> <issue> --reason conflict --json`.

After a design PR merges, for a product with an active lane or open PR, run `foreman refine <repo> <product> --refresh --json` to declare the merged design scenarios, then notify or resume the lane with the updated requirement.
