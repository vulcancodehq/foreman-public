# docs(setup): point diagd mirror_root and base_trees_root at parent state dir

## What changed

The diagnostic identity setup examples point `mirror_root` and `base_trees_root` to the diagnostic account's parent state directory on macOS and Linux.

## Why

`foreman-diagd` appends `mirrors/` and `bases/` under their respective roots. Setting the parent directory avoids doubled paths.
