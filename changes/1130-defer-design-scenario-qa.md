# feat(visual): defer design scenario QA for open product issues

## What changed

Default-branch Visual QA defers newly certifiable design scenarios while their local product issue is open. Deferrals name the scenario and issue in the commit log and in the result reason when every candidate is deferred. Existing held attempts finish successfully with no scenarios so watch stops retrying them.

## Why

Designs describe planned UI. Assessing them before implementation sends findings about work that is already planned. Closed or missing product issues keep normal assessment, and implementing merges retain the existing parent-certification behavior.
