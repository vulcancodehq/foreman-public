# feat(lanes): detect stalled lanes and select recovery rungs

## What changed

Watch and status share a configurable live-lane stall verdict. Resume reports and applies deterministic recovery rungs, with reasoned overrides and fixed continuation messages. Repeated causes refuse without spending an attempt. The coordinator retains correction and escalation judgement.

## Why

Timers, transport classification and recovery precedence belong in code so each reader and live action uses the same evidence.

## Decisions

The optional stall threshold defaults to 240 minutes and adds no conformance rule or contract version change. Existing budget and admission guards retain precedence. Notify keeps its required message when resume's message becomes optional.
