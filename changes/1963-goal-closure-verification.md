# fix(contract): align goal closure verification rules with epic gate

## What changed

Goal closure reviews accept a `production:` link to a verification Task that carries the `foreman-verification` marker, with or without `needs: human`. They refuse a link to an issue closed as not planned, whichever form it uses, and the reason names the item.

## Why

A finished goal stayed owed until someone added `needs: human` to its verification Task by hand, and an abandoned verification issue counted as verified.

## Decisions

Goal and Epic closure reviews share one check. The Epic rules are the reference. An issue with neither the marker nor the label stays refused in both.
