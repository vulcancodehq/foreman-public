# fix(lanes): recognize Linux Node 26 lane processes

## What changed

Resolve Linux `node-MainThread` command names through the existing process executable fallback, alongside Node 24's `MainThread`. Node-launched lanes can be verified for notify and stop again. Other command names and failure handling stay unchanged.

## Why

Node 26 changed its Linux main thread name, causing the exact-name check to leave a running lane's identity uncertain.
