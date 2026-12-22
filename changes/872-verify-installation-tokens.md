# fix(broker): verify installation tokens before returning credentials

## What changed

Lane and reviewer token requests verify repository readability with the minted token before answering. Only HTTP 404 is retried, with three bounded reads and short pauses. Usage reasons distinguish retry success and readiness exhaustion. The documented Git helper reports a failed broker call once to stderr without emitting a credential.

## Why

Freshly minted tokens may briefly fail repository reads. Withholding them until a successful read prevents an unready token from reaching a lane or reviewer. This synthetic evidence does not establish the cause of earlier Git failures. Installing the updated helper remains a founder step.
