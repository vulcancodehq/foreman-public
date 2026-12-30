# fix(ci): start tracker lint without foreman service accounts

## What changed

The scheduled `Tracker` workflow starts its temporary `foremand` with a private broker socket path and a `drop_uid_gid` lane identity. It no longer needs the `foreman-broker` or `foreman-lane` OS accounts.

## Why

GitHub Actions runners have neither account, so `foremand` exited before the workflow could lint the tracker.

## Decisions

- Use the existing `--broker-socket` and `--config` flags. `foremand` still refuses to start without the accounts when it uses the system broker socket or the default lane identity.
