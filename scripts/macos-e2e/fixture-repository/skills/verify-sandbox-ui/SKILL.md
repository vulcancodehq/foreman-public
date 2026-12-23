---
name: verify-sandbox-ui
description: Launch the isolated fixture app and verify its dashboard and settings screens.
---

# Verify the fixture app

Run each command from the repository root. The app binds only to loopback and needs no credentials. Set `QA_DATA_DIR` to an absolute, empty directory.

```sh
node skills/verify-sandbox-ui/launch.mjs
node skills/verify-sandbox-ui/doctor.mjs
node skills/verify-sandbox-ui/drive.mjs dashboard
node skills/verify-sandbox-ui/drive.mjs settings
node skills/verify-sandbox-ui/cleanup.mjs
```

The [feature map](features/README.md) lists both screens.
