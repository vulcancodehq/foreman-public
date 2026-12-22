# docs(ci): narrow checks before the first lane push

## What changed

Apply the same local check rule before every PR push: format, lint, typecheck and covering test files, including any earlier failures. Keep the full check for shared foundations, exported signature changes and rebases that bring in changes to the same files.

## Why

Full local suites delay lanes under load without catching the failures seen on main. The main check remains the health backstop and release gate.
