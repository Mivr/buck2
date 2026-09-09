# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

# pyre-strict

"""Share / fork / rejoin buckd across git worktrees of the same project.

Drives the shipped CLI. Isolated `--isolation-dir` is the oracle for action
result content (not buck-out paths).
"""

import json
import subprocess
from pathlib import Path

from buck2.tests.e2e_util.api.buck import Buck
from buck2.tests.e2e_util.buck_workspace import buck_test


def _git(cwd: Path, *args: str) -> None:
    subprocess.run(["git", *args], cwd=cwd, check=True, capture_output=True)


def _init_git(cwd: Path) -> None:
    _git(cwd, "init")
    _git(cwd, "config", "user.email", "buck2-worktree-share@example.com")
    _git(cwd, "config", "user.name", "Buck2 Worktree Share")
    _git(cwd, "config", "commit.gpgsign", "false")
    _git(cwd, "add", ".")
    _git(cwd, "commit", "-m", "init")


async def _pid(buck: Buck) -> int:
    status = await buck.status()
    return int(json.loads(status.stdout)["process_info"]["pid"])


@buck_test()
async def test_worktrees_share_fork_and_rejoin(buck: Buck) -> None:
    root = Path(buck.cwd)
    _init_git(root)
    wt = root.parent / "worktree-share-b"
    _git(root, "worktree", "add", str(wt))

    await buck.targets("//:hello")
    pid_a = await _pid(buck)

    buck_b = Buck(
        buck.path_to_executable,
        buck.encoding,
        dict(buck._env),
        cwd=wt,
        isolation_prefix=buck.isolation_prefix,
    )
    await buck_b.targets("//:hello")
    pid_b = await _pid(buck_b)
    assert pid_a == pid_b

    cfg = (wt / ".buckconfig").read_text()
    (wt / ".buckconfig").write_text(cfg + "\n[build]\nworktree_share_probe = 1\n")
    await buck_b.targets("//:hello")
    pid_diverged = await _pid(buck_b)
    assert pid_diverged != pid_a

    (wt / ".buckconfig").write_text(cfg)
    await buck_b.targets("//:hello")
    pid_rejoined = await _pid(buck_b)
    pid_a_after = await _pid(buck)
    assert pid_rejoined == pid_a_after
