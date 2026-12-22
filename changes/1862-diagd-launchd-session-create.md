# fix(diagd): enable SessionCreate in launchd plist for macOS Chromium

## What changed

The bundled `foreman-diagd` LaunchDaemon plist and `foreman-diagd --render-launchd` set `SessionCreate` to start the daemon in its own audit session.

## Why

On macOS 15, headless Chromium fails its Mach port rendezvous in the default system session after the daemon drops privileges to `foreman-diagnostic`.
