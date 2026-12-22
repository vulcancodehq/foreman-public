# fix(lanes): report an unusable founder Node in the execution guard

## What changed

The execution guard and doctor's lane boundary probe name the founder's Node executable when the lane user cannot execute it. Missing or unspawnable sudo and unexplained probe failures have distinct reasons; a probe reporting a writable path retains the lane-writable warning. Every non-zero guard result still refuses execution.

Setup guidance now requires every Foreman shell to resolve the shared Node installation, including shells opened before an install change.

## Why

A shell still using Node inside a private founder home produced a misleading lane-writable warning instead of identifying the inaccessible executable.
