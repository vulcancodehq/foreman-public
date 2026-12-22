# refactor(coordinator): load event and playbook references on demand

## What changed

Keep the coordinator core below a fifth of its original size and index event and playbook references by named anchors. Preserve the moved wording and verify links and content in the phrase suite. Include reference files in scenario provenance.

## Why

Every coordinator wake loaded guidance for events and playbooks it did not need.

## Decisions

Retain startup, shared grant policy and AFK rules in the core. Move the remaining guidance into the five declared reference files without changing the CLI playbook names.
