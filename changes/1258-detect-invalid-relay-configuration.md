# fix(lanes): detect invalid relay configuration before charging attempts

## What changed

Launch preflights relay configuration before reserving an attempt. Relay configuration exits before harness startup are recorded as uncharged boundary failures within the shared host failure cap. Upgrade checks compatibility first in phase two, and doctor names invalid relay configuration with its setup fix.

## Why

A broken relay environment must not consume implementation attempts or remain silent across an upgrade. Older binaries refuse the new persisted `relay_config` failure kind; already charged attempts are not refunded.
