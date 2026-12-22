# fix(refine): accept longer usage sketch closing fences

## What changed

Architecture Usage sketches accept closing fences with at least as many matching
backticks or tildes as the opener. Shorter fences, different markers and trailing
text still leave a sketch unclosed.

## Why

A valid sketch closed by a longer fence was incorrectly reported as an
`architecture-usage` structural gap during refine apply and its dry run.
