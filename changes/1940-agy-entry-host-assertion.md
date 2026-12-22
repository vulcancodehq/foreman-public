# fix(test): match Antigravity entry host guidance

## What changed

The installed Antigravity entry test checks for `agy` as the `<host>` value alongside `write_file`.

## Why

#1898 shortened the Antigravity entry instructions and removed the literal `--host agy` flag.
