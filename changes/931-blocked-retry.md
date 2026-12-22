# fix(pair): retry infrastructure-blocked repair rounds without another round charge

## What changed

Allow one explicit retry of a repair round blocked by infrastructure, preserving its commit and evidence. Charge retry actions and elapsed time without spending another round. Keep interrupted retry charges and refusal boundaries unchanged.

## Why

An unavailable verifier could previously spend a repair round and then refuse an explicit retry, forcing operators to restart the loop.
