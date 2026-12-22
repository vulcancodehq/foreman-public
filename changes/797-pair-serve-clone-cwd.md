# fix(pair): start served requests in the reviewer home

## What changed

Pair `serve` enters the serving account’s home before authenticating or cloning. Broker, git and subsequent commands run from that home or its repository checkout, including the first review for a repository.

## Why

A forwarded lane directory may be unreadable to the reviewer account. Inheriting it prevented git from completing the first clone and stopped the delegated review before it started.
