# fix(upgrade): run service commands through /usr/bin/sudo

## What changed

`foreman upgrade` runs its elevated service commands through `/usr/bin/sudo` instead of the first `sudo` on `PATH`.

## Why

A `sudo` earlier on `PATH` could intercept the administrator's credentials. The other elevated commands already use the absolute path.
