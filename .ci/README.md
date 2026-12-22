# Pinned validation hosts

Development-only Codex 0.160.0 and Claude Code 2.1.287. Version and integrity changes require review. These dependencies never enter distributions.

```sh
npm ci --ignore-scripts --prefix .ci
PATH="$PWD/.ci/bin:$PWD/.ci/node_modules/.bin:$PATH" pnpm test:hosts
```

Lifecycle scripts stay disabled. `bin/claude` invokes the package cli-wrapper.cjs fallback; Codex selects its locked optional native package. Host tests install only into disposable homes and use a loopback session fixture with a fake key. They are run locally, outside the required CI gate.
