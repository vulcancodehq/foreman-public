# docs(workflow): list issue-reclassification in delegation references

## What changed

Added issue-reclassification to planning and publication delegation lists and regenerated embedded stage references. A package-local test checks all ten references against both publisher validators, including reserved actions and detection of a missing class.

## Why

The references omitted an action already accepted by the publisher. Specification delegation remains distinct from trusted runtime grants.
