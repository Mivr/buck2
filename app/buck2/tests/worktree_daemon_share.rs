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
    std::fs::write(
        dir.join("defs.bzl"),
        concat!(
            "def _echo_impl(ctx):\n",
            "    out = ctx.actions.write(\"out.txt\", ctx.attrs.text, has_content_based_path = False)\n",
            "    return [DefaultInfo(default_output = out)]\n",
            "\n",
            "echo = rule(impl = _echo_impl, attrs = {\"text\": attrs.string()})\n",
        ),
    )
    .unwrap();
    std::fs::write(
        dir.join("BUCK"),
        "load(\":defs.bzl\", \"echo\")\n\
         trivial_build(name = \"hello\")\n\
         echo(name = \"slot\", text = \"base\")\n",
    )
    .unwrap();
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
    buck2_with_env(dir, isolation, &[], args)
}

fn buck2_with_env(
    dir: &Path,
    isolation: &str,
    extra_env: &[(&str, &str)],
    args: &[&str],
) -> Output {
    let mut cmd_args = vec!["--isolation-dir", isolation];
    cmd_args.extend_from_slice(args);
    // ast-grep-ignore: rust/buck2-no-command-new
    let mut cmd = Command::new(buck2_bin());
    cmd.args(&cmd_args)
        .env("NANO_PRELUDE", nano_prelude_dir())
        .current_dir(dir);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.output().expect("spawn buck2")
}

fn home_daemon_pid(project_root: &Path, isolation: &str) -> i64 {
    let home = std::env::var("HOME").expect("HOME");
    let abs = project_root.canonicalize().unwrap();
    let rel = abs.strip_prefix("/").unwrap();
    let info = Path::new(&home)
        .join(".buck/buckd")
        .join(rel)
        .join(isolation)
        .join("buckd.info");
    let text =
        std::fs::read_to_string(&info).unwrap_or_else(|e| panic!("read {}: {e}", info.display()));
    let v: serde_json::Value = serde_json::from_str(&text).expect("buckd.info json");
    v["pid"].as_i64().expect("pid")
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

#[test]
fn rejected_guest_attach_keeps_guest_cwd_on_own_daemon() {
    let tmp = tempfile::tempdir().unwrap();
    let main = tmp.path().join("main");
    std::fs::create_dir(&main).unwrap();
    init_repo(&main);
    let wt = tmp.path().join("wt");
    run_git(&main, &["worktree", "add", wt.to_str().unwrap()]);

    let share_iso = unique_isolation("wtr");
    let _guard = IsolationGuard {
        dirs: vec![main.clone(), wt.clone()],
        isolations: vec![share_iso.clone()],
    };

    let _ = buck2_ok(&main, &share_iso, &["targets", "//:hello"]);
    let owner_pid = home_daemon_pid(&main, &share_iso);

    // Identities still match (disk configs unchanged). SANDCASTLE_ID changes
    // client daemon constraints so guest attach is rejected and we fail-closed
    // to this worktree's own daemon. The command must keep the guest cwd.
    let sandcastle = format!("worktree-share-reject-{}", std::process::id());
    let output = buck2_with_env(
        &wt,
        &share_iso,
        &[("SANDCASTLE_ID", sandcastle.as_str())],
        &["targets", "//:hello"],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "rejected guest attach must still succeed on the own daemon\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        !stderr.to_lowercase().contains("invalid working directory"),
        "own daemon must accept the guest cwd, stderr:\n{stderr}"
    );
    assert!(
        stdout.contains("root//:hello"),
        "expected targets output, got {stdout}"
    );
    let guest_home_pid = home_daemon_pid(&wt, &share_iso);
    assert_ne!(
        guest_home_pid, owner_pid,
        "constraint mismatch must fail-closed to a new home daemon"
    );
    assert_eq!(
        home_daemon_pid(&main, &share_iso),
        owner_pid,
        "rejected guest attach must not kill the owner daemon"
    );
}

fn set_slot_text(dir: &Path, text: &str) {
    std::fs::write(
        dir.join("BUCK"),
        format!(
            "load(\":defs.bzl\", \"echo\")\n\
             trivial_build(name = \"hello\")\n\
             echo(name = \"slot\", text = \"{text}\")\n"
        ),
    )
    .unwrap();
}

fn build_slot_bytes(dir: &Path, isolation: &str) -> Vec<u8> {
    let stdout = buck2_ok(dir, isolation, &["build", "//:slot", "--show-output"]);
    let line = stdout
        .lines()
        .rev()
        .find(|l| l.contains("//:slot"))
        .unwrap_or_else(|| panic!("no //:slot line in:\n{stdout}"));
    let rel = line.split_whitespace().last().expect("output path");
    std::fs::read(dir.join(rel))
        .unwrap_or_else(|e| panic!("read {} from {}: {e}", rel, dir.display()))
}

#[test]
fn divergent_worktrees_share_daemon_and_keep_own_outputs() {
    let tmp = tempfile::tempdir().unwrap();
    let main = tmp.path().join("main");
    std::fs::create_dir(&main).unwrap();
    init_repo(&main);
    let wt = tmp.path().join("wt");
    run_git(&main, &["worktree", "add", wt.to_str().unwrap()]);

    let share_iso = unique_isolation("wtd");
    let oracle_iso = unique_isolation("wtdo");
    let _guard = IsolationGuard {
        dirs: vec![main.clone(), wt.clone()],
        isolations: vec![share_iso.clone(), oracle_iso.clone()],
    };

    set_slot_text(&main, "from-main");
    set_slot_text(&wt, "from-wt");

    let _ = buck2_ok(&main, &share_iso, &["targets", "//:slot"]);
    let pid_main = status_pid(&main, &share_iso);
    let bytes_main = build_slot_bytes(&main, &share_iso);
    let bytes_wt = build_slot_bytes(&wt, &share_iso);
    let pid_wt = status_pid(&wt, &share_iso);
    assert_eq!(
        pid_main, pid_wt,
        "divergent source must still share a daemon"
    );
    assert_eq!(bytes_main, b"from-main");
    assert_eq!(bytes_wt, b"from-wt");

    let oracle_main = build_slot_bytes(&main, &oracle_iso);
    let oracle_wt = {
        // Isolated oracle for the wt tree uses a distinct isolation dir on that root.
        build_slot_bytes(&wt, &oracle_iso)
    };
    assert_eq!(bytes_main, oracle_main);
    assert_eq!(bytes_wt, oracle_wt);
}

#[test]
fn twenty_divergent_worktrees_share_one_daemon() {
    let tmp = tempfile::tempdir().unwrap();
    let main = tmp.path().join("main");
    std::fs::create_dir(&main).unwrap();
    init_repo(&main);

    let share_iso = unique_isolation("wt20");
    let mut dirs = vec![main.clone()];
    let mut worktrees = Vec::new();
    for i in 0..20 {
        let wt = tmp.path().join(format!("w{i:02}"));
        run_git(&main, &["worktree", "add", wt.to_str().unwrap()]);
        set_slot_text(&wt, &format!("slot-{i:02}"));
        dirs.push(wt.clone());
        worktrees.push(wt);
    }
    let _guard = IsolationGuard {
        dirs,
        isolations: vec![share_iso.clone()],
    };

    let _ = buck2_ok(&main, &share_iso, &["targets", "//:slot"]);
    let mut pids = Vec::new();
    for (i, wt) in worktrees.iter().enumerate() {
        let bytes = build_slot_bytes(wt, &share_iso);
        assert_eq!(
            bytes,
            format!("slot-{i:02}").as_bytes(),
            "worktree {i} must keep its own source"
        );
        pids.push(status_pid(wt, &share_iso));
    }
    pids.sort();
    pids.dedup();
    assert_eq!(
        pids.len(),
        1,
        "20 divergent worktrees must share one daemon, got {pids:?}"
    );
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
