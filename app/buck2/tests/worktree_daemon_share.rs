/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! CLI-level tests for worktree daemon sharing.
//!
//! Drives the shipped `buck2` binary (not a reimplementation): two git
//! worktrees of one project share a daemon while configs and source match,
//! fork when they diverge, and rejoin when they converge. An isolated
//! `--isolation-dir` run is the oracle for action result content.

use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Output;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

fn buck2_bin() -> &'static str {
    env!("CARGO_BIN_EXE_buck2")
}

fn unique_isolation(prefix: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("{prefix}{}{}", std::process::id(), nanos % 100_000)
}

fn run_git(dir: &Path, args: &[&str]) {
    // ast-grep-ignore: rust/buck2-no-command-new
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("spawn git");
    assert!(
        output.status.success(),
        "git {args:?} in {} failed: {}",
        dir.display(),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn nano_prelude_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/e2e_util/nano_prelude")
        .canonicalize()
        .expect("nano_prelude")
}

fn write_tiny_project(dir: &Path) {
    std::fs::write(
        dir.join(".buckconfig"),
        "[cells]\n\
         root = .\n\
         nano_prelude = nano_prelude\n\
         \n\
         [cell_aliases]\n\
         prelude = nano_prelude\n\
         \n\
         [external_cells]\n\
         nano_prelude = bundled\n",
    )
    .unwrap();
    std::fs::write(dir.join("BUCK"), "trivial_build(name = \"hello\")\n").unwrap();
}

fn init_repo(dir: &Path) {
    run_git(dir, &["init"]);
    run_git(
        dir,
        &["config", "user.email", "buck2-worktree-share@example.com"],
    );
    run_git(dir, &["config", "user.name", "Buck2 Worktree Share"]);
    run_git(dir, &["config", "commit.gpgsign", "false"]);
    write_tiny_project(dir);
    run_git(dir, &["add", "."]);
    run_git(dir, &["commit", "-m", "init"]);
}

fn buck2(dir: &Path, isolation: &str, args: &[&str]) -> Output {
    let mut cmd_args = vec!["--isolation-dir", isolation];
    cmd_args.extend_from_slice(args);
    // ast-grep-ignore: rust/buck2-no-command-new
    Command::new(buck2_bin())
        .args(&cmd_args)
        .env("NANO_PRELUDE", nano_prelude_dir())
        .current_dir(dir)
        .output()
        .expect("spawn buck2")
}

fn buck2_ok(dir: &Path, isolation: &str, args: &[&str]) -> String {
    let output = buck2(dir, isolation, args);
    assert!(
        output.status.success(),
        "buck2 {args:?} in {} isolation {isolation} failed\nstdout:\n{}\nstderr:\n{}",
        dir.display(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn status_pid(dir: &Path, isolation: &str) -> i64 {
    let stdout = buck2_ok(dir, isolation, &["status"]);
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("status json");
    v["process_info"]["pid"].as_i64().expect("process_info.pid")
}

fn kill_daemon(dir: &Path, isolation: &str) {
    let _ = buck2(dir, isolation, &["kill"]);
}

#[test]
fn worktrees_share_fork_rejoin_and_match_isolated_oracle() {
    let tmp = tempfile::tempdir().unwrap();
    let main = tmp.path().join("main");
    std::fs::create_dir(&main).unwrap();
    init_repo(&main);
    let wt = tmp.path().join("wt");
    run_git(&main, &["worktree", "add", wt.to_str().unwrap()]);

    let share_iso = unique_isolation("wts");
    let oracle_iso = unique_isolation("wto");

    let _guard = IsolationGuard {
        dirs: vec![main.clone(), wt.clone()],
        isolations: vec![share_iso.clone(), oracle_iso.clone()],
    };

    // (a) identical configs → one daemon
    let targets_a = buck2_ok(&main, &share_iso, &["targets", "//:hello"]);
    let pid_a = status_pid(&main, &share_iso);
    let targets_b = buck2_ok(&wt, &share_iso, &["targets", "//:hello"]);
    let pid_b = status_pid(&wt, &share_iso);
    assert_eq!(
        pid_a, pid_b,
        "identical worktrees must attach to one daemon, got {pid_a} vs {pid_b}"
    );
    assert_eq!(
        targets_a.trim(),
        targets_b.trim(),
        "shared-daemon targets output must match across worktrees"
    );
    assert!(
        !targets_a.trim().is_empty(),
        "targets output must be non-empty"
    );

    // (b) config divergence → new daemon
    let original_cfg = std::fs::read_to_string(wt.join(".buckconfig")).unwrap();
    std::fs::write(
        wt.join(".buckconfig"),
        original_cfg.clone() + "\n[build]\nworktree_share_probe = 1\n",
    )
    .unwrap();
    let _ = buck2_ok(&wt, &share_iso, &["targets", "//:hello"]);
    let pid_diverged = status_pid(&wt, &share_iso);
    let pid_main_still = status_pid(&main, &share_iso);
    assert_ne!(
        pid_diverged, pid_main_still,
        "diverged config must start a new daemon, still {pid_main_still}"
    );

    // (c) reconverge → reuse the compatible existing daemon
    std::fs::write(wt.join(".buckconfig"), original_cfg).unwrap();
    let _ = buck2_ok(&wt, &share_iso, &["targets", "//:hello"]);
    let pid_rejoined = status_pid(&wt, &share_iso);
    let pid_main_after = status_pid(&main, &share_iso);
    assert_eq!(
        pid_rejoined, pid_main_after,
        "reconverged worktree must reuse a live compatible daemon"
    );

    // Oracle: same action via a dedicated isolation dir (one-daemon-per-isolation).
    let oracle_out = buck2_ok(&main, &oracle_iso, &["targets", "//:hello"]);
    let shared_out = buck2_ok(&main, &share_iso, &["targets", "//:hello"]);
    assert_eq!(
        shared_out.trim(),
        oracle_out.trim(),
        "shared-daemon result must match isolated-daemon oracle"
    );
    let oracle_pid = status_pid(&main, &oracle_iso);
    assert_ne!(
        oracle_pid, pid_main_after,
        "--isolation-dir must still isolate daemons"
    );

    // Repeat the oracle comparison; consistent match is required.
    let oracle_out2 = buck2_ok(&main, &oracle_iso, &["targets", "//:hello"]);
    let shared_out2 = buck2_ok(&main, &share_iso, &["targets", "//:hello"]);
    assert_eq!(shared_out2.trim(), oracle_out2.trim());
}

struct IsolationGuard {
    dirs: Vec<std::path::PathBuf>,
    isolations: Vec<String>,
}

impl Drop for IsolationGuard {
    fn drop(&mut self) {
        for dir in &self.dirs {
            for iso in &self.isolations {
                kill_daemon(dir, iso);
            }
        }
    }
}
