# feat(coordinator): add the scheduled observation check loop

## What changed

`foreman-coordinatord` runs the checks that the founder signs with `foreman check schedule`. It polls the repository's `observations_issue`, evaluates each check in its window against GitHub or one telemetry endpoint, and posts one result through `foremand`. A new `checks` block in `coordinatord.yml` turns it on.

Alerts have new `check_*` statuses, and `inspect` and `health.json` have a `checks` section.

## Why

Some changes can only be judged days after they merge. Until now the founder had to remember to look.

## Decisions

- Assertions decide. A judge sees only checks that passed and can only confirm or downgrade them. Its wakes have their own daily cap and also count in `max_daily_wakes`.
- If the observations issue cannot be read in full, every check is suspended with one alert.
- The result is always posted before the summary on the target issue. A result whose answer was lost is posted again only after a full read shows that it is missing. Such a summary is never repeated.
- A failed check only raises an alert. `allow_issue_filing` accepts only `false`.
