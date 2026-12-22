# fix(tests): keep activity and readiness fixtures current

## What changed

Activity report and authority readiness fixtures use the current time, with matching report filenames and proposal ids. Activity timestamps align with the report filename’s second precision for interval boundary assertions.

## Why

CLI children read the real clock. Fixed fixture dates eventually put activity outside the report window and expire authority grants, causing otherwise healthy checks to fail.
