# refactor(tests): fold repeated supervision and status cases into tables

## What changed

Consolidate status alerts, handover CI variants and watch release outcomes into named tables. Keep documented human output, exact disarm payloads and legacy state loading coverage.

## Why

Repeated setup and assertions made supervision changes expensive to maintain. Each folded case retains coverage through a shared assertion, with mutation samples checking that the retained tests still detect removed behaviour.

## Decisions

Keep the handover main-health configuration test separate because it exercises `readHandover`, while the CI table exercises `deriveHandover`. Keep actual legacy baseline loading through watch startup; fold the old in-memory legacy suppression assertion into the legacy table rather than declaring it vacuous.
