# fix(lanes): keep retire and verify off lanes with an unresolved start

## What changed

`retire` refuses a stopped lane whose attempt reservation is still unresolved, and verify's abandon pass leaves such a lane unchanged with a notice naming the reservation.

## Why

An uncertain start saves the lane as stopped while its process may still be running, so either command could abandon a working lane.
