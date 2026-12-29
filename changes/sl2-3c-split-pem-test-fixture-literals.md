# fix(tests): split unclosed PEM opener prefixes in test fixtures

## What changed

Test fixtures that open a PEM block without closing it on the same line now split the opener in source with `concat!`. Their runtime bytes are the same. A redaction test shows that a split source line stays visible while the evaluated fixture is still withheld.

## Why

A lane that read one of these test files printed a contiguous PEM opener. The transcript redactor then withheld the rest of the lane's output.
