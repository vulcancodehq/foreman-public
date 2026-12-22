# fix(lanes): preserve departing port leases across restart

## What changed

`foremand` records departing processes when their lanes park and restores their port reservations before admitting new lanes after a restart. It stops the recovered processes in the background and releases each port block after exit.

## Why

A parked lane's process can survive a daemon restart. Its port block needs to stay reserved even when a resumed generation has acquired a different block for the same attempt.
