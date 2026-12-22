# fix(doctor): report missing check publication permission

## What changed

Doctor reports a required `checks-write` identity check for repositories whose default-branch configuration declares `visual_qa` or `pr_check`. It reuses the existing installation read, reports missing and uncertain permissions, and points to setup step 4.

## Why

A read-only Foreman App could pass doctor while visual attestation remained held because the App could not publish checks.
