# fix(pair): wait for shadow Visual QA before landing UI PRs

## What changed

Merge planning disarms already-armed auto-merge or defers arming while a UI head's Visual QA check is missing or pending, even when GitHub does not require it. Landing polls within its existing timeout and reports QA outstanding when the wait expires. Pair lifecycle guidance and host references describe this bounded shadow wait.

## Why

Arming auto-merge before shadow QA finished could merge a UI PR before assessment and repair produced a verdict. Non-UI heads and repositories without a QA role retain their existing lifecycle. GitHub-required gates remain a separate founder setup step.
