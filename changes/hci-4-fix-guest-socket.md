# fix(vps-observe): use founder control socket path inside prospector-foreman

## What changed

`vps-observe` now reaches `foremand` in the `prospector-foreman` guest through the founder control socket, `/home/foreman-founder/.local/state/foreman/control/foremand.sock`.

## Why

The helper set `FOREMAN_SOCKET` to `/run/foreman/foremand.sock`, where `foremand` does not listen. Every guest `foreman` verb failed with `source_failed` on the live host.
