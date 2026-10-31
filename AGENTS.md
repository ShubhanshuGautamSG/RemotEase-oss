# AGENTS.md

## Worktree workflow

- When working in a Git worktree, periodically commit the task's completed changes and push the worktree branch to its remote so progress is backed up and reviewable. Do not include unrelated or user-owned changes in those commits.
- When the work in a local worktree is complete, ensure its changes are committed and pushed, then remove that local worktree with `git worktree remove`. Check its status first and preserve any uncommitted user changes; never discard them just to remove the worktree.

## Cargo/Rust build artifact cleanup

Disk fills up fast from `target/` dirs across the repo root, worktrees, and `desktop/`. `cargo-clean-all` is installed at `~/.cargo/bin/cargo-clean-all` for this.

Rules for any agent doing cleanup here:

- Never bare `cargo clean` or `cargo-clean-all` an active worktree. Always pass `--keep-days N` so anything touched recently is skipped automatically:
  ```
  cargo clean-all ~/Projects --keep-days 3 -y
  ```
  This is safe to run anytime (including mid-session) — it only removes `target/` dirs whose newest file is older than N days, so in-progress branches are untouched.

- When a feature's work is actually done — PR merged and its worktree is about to be removed (`git worktree remove`) — clean that worktree's `target/` first (`cargo clean` inside it, or let it get swept by the command above once it goes stale).

- If disk is critically low and the full `target/` dirs in play are all recent/active (so the `--keep-days` sweep above won't touch them), it's still safe to delete just `target/debug/incremental/` inside any target dir, active or not. That's purely the compiler's incremental-rebuild cache — deleting it never touches source or committed work, it just makes the *next* build in that dir slower (full recompile of touched crates instead of incremental). Do this before resorting to a full `cargo clean` on an active target.

- Before any of the above, run `df -h /` to confirm there's actually a problem, and check `git worktree list` / `git status --short` in each target dir's project so you know which ones are active vs. abandoned.
