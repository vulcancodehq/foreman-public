# fix(brokerd): log expected inaccessible-repo qa_token 422s at debug level

## What changed

`foreman-brokerd` logs a failed `broker.qa_token` request at debug level when GitHub answers HTTP 422 because the QA App cannot access the repository. The RPC error code and message are unchanged. Every other token minting failure is still logged as an error.

## Why

`foreman-qad` asks for a QA token on repositories that do not use Visual QA and handles this refusal. The broker still logged `token minting failed` as an error each time.

## Decisions

- The match covers only the two messages that `foreman-qad` treats as an unconfigured QA App, so permission and validation failures stay visible.
- Failures are not cached, so installing the QA App takes effect on the next request.
