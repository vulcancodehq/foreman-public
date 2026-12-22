# fix(visual-qa): run isolated recipe-backed replay

## What changed

Visual QA preserves the ordered steps of a reviewed capture, including named regions, interactions, request rules and measurements. Foreman makes the assessed commit, its base and pinned recipe revisions available to the diagnostic daemon before submitting the assessment.

The diagnostic daemon starts the recipe on a job-specific loopback port, checks readiness, drives the selected state, captures evidence and tears down the application. The capture shim can use an operator-installed Playwright package and browser bundle.

## Why

A region screenshot before the viewport screenshot could silently drop the screen from classification. Even when a screen reached the diagnostic daemon, isolated replay depended on an existing server and a Playwright package beside the installed shim.

## Decisions

`launch`, `doctor`, `drive` and `cleanup` run from the assessed checkout. Foreman reads `checks.json` and route `body_file` contents at the pinned `recipe_revision`.

The daemon releases the reserved loopback port just before launch. The application can lose the port to another process before it binds.
