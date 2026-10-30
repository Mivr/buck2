# Mivr/buck2: fork of facebook/buck2

This fork carries a small set of changes on top of upstream Buck2, used by
[ai-code-rigor](https://github.com/Mivr/ai-code-rigor). Branch `rigor/main` is
upstream `0a3873118` (2026-09-09) plus the commits below. Everything else is
unmodified upstream.

| Change | What it does | Tests |
|---|---|---|
| Shared daemon across git worktrees | Compatible worktrees of one project reuse a single `buckd`, so several agents or worktrees don't each pay daemon start-up and a separate DICE graph. Divergent worktrees are served as extra repo states in the same daemon. | `app/buck2/tests/worktree_daemon_share.rs`, `buck2_common::worktree_share` |
| Action rewinding / lost-input recovery | When remote execution reports inputs that are missing from the CAS, the action and its producers are re-run instead of the build failing. | `buck2_build_api` `rewind` tests |
| Clean-stale vs in-flight actions | `clean-stale` no longer deletes outputs of local actions that are still running, including the tree-cover probe and deferred-materializer paths. | `buck2_execute_impl` `materializers::deferred` tests |

The branch was built and tested on Linux x86_64 with the nightly pinned in
`rust-toolchain.toml`. Run the materializer tests as a non-root user: the
"unreadable directory" cases can't fail for root.

License: unchanged from upstream (MIT OR Apache-2.0).
