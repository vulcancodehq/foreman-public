## Safe git reads

Read GitHub and local daemon state. Use the checkout for git reads: `git show <sha>:<path>`, `git show <sha>:<dir>`, `git show <sha>:`, `git grep -F <pattern> <sha> -- <paths>` with fixed strings or simple words, and exactly `git log --oneline -n 20`. Pass directory paths rather than shell globs. Do not use regular expressions with quantifiers, braces, or parentheses. Never run `git ls-tree`. Fetch with `git -C <checkout> fetch origin` when a named playbook needs remote evidence.
