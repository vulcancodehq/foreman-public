# feat(github): use App tokens for unattended reads

## What changed

Watch and standalone Visual QA and PR-check runners read GitHub with the Foreman App installation token. Reads and writes share the in-process token cache and installation budget identity. Interactive commands and operator-only operations retain the login, including classic branch protection.

## Why

Background polling should spend the installation's shared budget instead of the founder's personal budget.

## Decisions

Read identity is an explicit, inherited context. Missing App configuration or an owner installation falls back with one notice per reason and owner. Configuration, mint and permission errors fail visibly. Tokens stay in each GitHub child's environment. Installation budgets are shared by repositories under the same owner and App.
