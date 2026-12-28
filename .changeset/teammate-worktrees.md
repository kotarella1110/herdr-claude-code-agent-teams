---
default: minor
---

# Give teammates their own worktrees, and tell the lead when a teammate fails

- `route <teammate-name> --worktree <repository> [--branch <name>] [--base <ref>]` creates a git worktree with `herdr worktree create` and runs the teammate in that workspace. The workspace is labeled after the lead's.
- When the lead stops the teammate, the worktree is removed unless it holds uncommitted or unpushed work or an open pull request. The branch is kept.
- A teammate that exits with an error triggers a herdr notification, and the lead hears of it on your next message.
- The sidebar gets a `$branch` token for teammates in a worktree.
