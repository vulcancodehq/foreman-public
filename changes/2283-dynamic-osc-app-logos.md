# feat(pane-bridge): show harness and DeepSeek logos in hc panes

## What changed

- `hc` panes of `foreman-pane-bridge` report `claude`, `codex`, `antigravity` or `deepseek` as their app, and `foreman` if none of these is known. Herdr Desktop shows the matching logo, and the logo changes in place when the agent changes.
- `docs/unattended.md` describes the logos and the Herdr Desktop entry for a DeepSeek icon.

## Why

Every mirrored pane showed the same generic icon, whatever ran in it.

## Decisions

- A DeepSeek model decides before the harness, and a known harness before a native route. Gemini models on `agy` keep the Antigravity logo.
- The app is a closed set, so a status frame stays within its 512 bytes. A state update without an app counts as `foreman`.
- The bridge does not write the Herdr Desktop configuration.
