/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! Share one buckd across git worktrees of the same project when that is safe.
//!
//! Stock buck2 keys a daemon by absolute project root, so each worktree gets its
//! own `buckd`. That is correct when the trees differ: DICE keys
//! `ProjectRelativePath` to one current content, and the file watcher is bound
//! to a single root. It is wasteful when several worktrees are still compatible
//! (same git repository, same `--isolation-dir`, same config files, same source
//! tree identity).
//!
//! Compatibility:
//! * **Config files** are every `.buckconfig` and `.buckconfig.local` under the
//!   project root, excluding `.git/` and `buck-out/`.
//! * **Source tree** is `HEAD` plus the contents of dirty and untracked files
//!   reported by git (again excluding `buck-out/`).
//! * **Isolation dir** never shares: `--isolation-dir` remains a hard split.
//! * A checkout that is not a git repo, or whose git identity cannot be
//!   computed, is `Unshared` and never joins another daemon.
//!
//! When trees diverge, the CLI starts a new daemon for the incompatible
//! worktree. When they converge again, `select_daemon` picks a deterministic
//! already-running compatible daemon (lexicographically smallest daemon dir)
//! so the live daemon count falls back to the number of distinct incompatible
//! states.
//!
//! Guest attach never kills the owner's daemon on constraint mismatch; the
//! client fails closed to its own daemon dir instead.

use std::path::Path;
use std::path::PathBuf;

use buck2_core::fs::project_rel_path::ProjectRelativePath;
use buck2_fs::fs_util;
use buck2_fs::paths::abs_norm_path::AbsNormPath;
use buck2_fs::paths::abs_norm_path::AbsNormPathBuf;
use buck2_fs::paths::file_name::FileNameBuf;
use buck2_wrapper_common::kill::process_exists;
use buck2_wrapper_common::pid::Pid;
use digest::Digest;
use serde::Deserialize;
use sha2::Sha256;

use crate::daemon_dir::DaemonDir;
use crate::invocation_paths::InvocationPaths;

/// Identity used to decide whether two worktrees can share a daemon.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct WorktreeShareIdentity {
    pub repo_id: RepoId,
    pub isolation: String,
    pub config_digest: String,
    pub tree_digest: String,
}

/// Git repository identity, or a non-shareable checkout.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub enum RepoId {
    /// Canonical git common dir (the shared `.git` of a worktree set).
    Git { common_dir: String },
    /// Not a git repo, or git identity could not be computed. Never shared.
    Unshared { project_root: String },
}

impl WorktreeShareIdentity {
    /// Two identities can share a daemon iff they are git worktrees of the same
    /// repo, with the same isolation dir, config digest, and tree digest.
    pub fn can_share_with(&self, other: &Self) -> bool {
        match (&self.repo_id, &other.repo_id) {
            (RepoId::Git { common_dir: a }, RepoId::Git { common_dir: b }) => {
                a == b
                    && self.isolation == other.isolation
                    && self.config_digest == other.config_digest
                    && self.tree_digest == other.tree_digest
            }
            _ => false,
        }
    }
}

/// A running daemon that might be a share target.
#[derive(Clone, Debug)]
pub struct RunningDaemonCandidate {
    pub daemon_dir: DaemonDir,
    pub identity: WorktreeShareIdentity,
}

/// Result of daemon selection for one invocation.
#[derive(Clone, Debug)]
pub enum DaemonSelection {
    /// Use this worktree's own daemon dir (connect or start).
    Own,
    /// Attach to an already-running compatible daemon. Do not start or kill it
    /// as a guest.
    Shared { daemon_dir: DaemonDir },
}

impl PartialEq for DaemonSelection {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Own, Self::Own) => true,
            (Self::Shared { daemon_dir: a }, Self::Shared { daemon_dir: b }) => a.path == b.path,
            _ => false,
        }
    }
}

impl Eq for DaemonSelection {}

/// Pure selection: pick a compatible running daemon or stay on our own dir.
///
/// Among compatible candidates, the lexicographically smallest daemon-dir path
/// wins so concurrent clients reconverge onto the same process.
pub fn select_daemon(
    self_identity: &WorktreeShareIdentity,
    self_daemon_dir: &DaemonDir,
    candidates: &[RunningDaemonCandidate],
) -> DaemonSelection {
    let mut matches: Vec<&RunningDaemonCandidate> = candidates
        .iter()
        .filter(|c| self_identity.can_share_with(&c.identity))
        .collect();
    if matches.is_empty() {
        return DaemonSelection::Own;
    }
    matches.sort_by(|a, b| a.daemon_dir.path.cmp(&b.daemon_dir.path));
    let chosen = matches[0];
    if chosen.daemon_dir.path == self_daemon_dir.path {
        DaemonSelection::Own
    } else {
        DaemonSelection::Shared {
            daemon_dir: chosen.daemon_dir.clone(),
        }
    }
}

/// Compute the share identity of a project root. Falls back to `Unshared` when
/// git is missing or the checkout is not a repo.
pub fn compute_identity(project_root: &AbsNormPath, isolation: &str) -> WorktreeShareIdentity {
    let config_digest = config_digest(project_root);
    match git_identity(project_root) {
        Some((common_dir, tree_digest)) => WorktreeShareIdentity {
            repo_id: RepoId::Git { common_dir },
            isolation: isolation.to_owned(),
            config_digest,
            tree_digest,
        },
        None => WorktreeShareIdentity {
            repo_id: RepoId::Unshared {
                project_root: project_root.to_string(),
            },
            isolation: isolation.to_owned(),
            config_digest,
            tree_digest: String::new(),
        },
    }
}

/// Resolve the daemon dir this invocation should connect to.
///
/// Returns a shared dir only when a live compatible daemon already exists.
/// Starting a new daemon always uses `paths.daemon_dir()` (this worktree).
pub fn resolve_connect_daemon_dir(paths: &InvocationPaths) -> buck2_error::Result<DaemonDir> {
    let own = paths.daemon_dir()?;
    let identity = compute_identity(paths.project_root().root(), paths.isolation.as_str());
    if matches!(identity.repo_id, RepoId::Unshared { .. }) {
        return Ok(own);
    }
    let common = paths.roots.common_buckd_dir()?;
    let candidates = discover_running_candidates(&common, &identity);
    match select_daemon(&identity, &own, &candidates) {
        DaemonSelection::Own => Ok(own),
        DaemonSelection::Shared { daemon_dir } => Ok(daemon_dir),
    }
}

/// True when `selected` is another worktree's daemon dir, so a constraint
/// mismatch must not kill it.
pub fn is_guest_attach(own: &DaemonDir, selected: &DaemonDir) -> bool {
    own.path != selected.path
}

/// Working directory to send to the daemon that this invocation actually
/// connected to.
///
/// Remap only on a successful guest attach. If identities match but guest
/// attach was rejected (constraint mismatch) and we fail-closed to our own
/// daemon, `connected_daemon_dir` is that home dir and the client's absolute
/// cwd must be sent unchanged — otherwise the own daemon rejects
/// `InvalidWorkingDirectory`.
pub fn working_dir_for_daemon(
    paths: &InvocationPaths,
    client_abs_cwd: &AbsNormPath,
    connected_daemon_dir: &DaemonDir,
) -> buck2_error::Result<AbsNormPathBuf> {
    let own = paths.daemon_dir()?;
    if !is_guest_attach(&own, connected_daemon_dir) {
        return Ok(client_abs_cwd.to_buf());
    }
    let common = paths.roots.common_buckd_dir()?;
    let Some((daemon_root, _)) =
        project_root_and_isolation_from_daemon_dir(&common, &connected_daemon_dir.path)
    else {
        return Ok(client_abs_cwd.to_buf());
    };
    Ok(remap_cwd_onto_daemon_root(&daemon_root, &paths.roots.cwd))
}

/// Map a project-relative cwd onto another worktree's absolute root.
pub fn remap_cwd_onto_daemon_root(
    daemon_project_root: &AbsNormPath,
    client_rel_cwd: &ProjectRelativePath,
) -> AbsNormPathBuf {
    daemon_project_root.join(client_rel_cwd)
}

/// Walk `~/.buck/buckd` for live daemons whose identity can share with `self_identity`.
pub fn discover_running_candidates(
    common_buckd_dir: &AbsNormPath,
    self_identity: &WorktreeShareIdentity,
) -> Vec<RunningDaemonCandidate> {
    let mut dirs = Vec::new();
    collect_daemon_dirs(common_buckd_dir, &mut dirs);
    let mut out = Vec::new();
    for daemon_dir in dirs {
        if !daemon_dir.buckd_info().as_path().exists() {
            continue;
        }
        if !daemon_process_is_alive(&daemon_dir) {
            continue;
        }
        let Some((project_root, isolation)) =
            project_root_and_isolation_from_daemon_dir(common_buckd_dir, &daemon_dir.path)
        else {
            continue;
        };
        if isolation.as_str() != self_identity.isolation {
            continue;
        }
        let identity = compute_identity(&project_root, isolation.as_str());
        if self_identity.can_share_with(&identity) {
            out.push(RunningDaemonCandidate {
                daemon_dir,
                identity,
            });
        }
    }
    out
}

/// Invert `InvocationPaths::daemon_dir`: `{common}/{project_root_rel}/{isolation}`.
pub fn project_root_and_isolation_from_daemon_dir(
    common_buckd_dir: &AbsNormPath,
    daemon_dir: &AbsNormPath,
) -> Option<(AbsNormPathBuf, FileNameBuf)> {
    let rel = daemon_dir
        .as_path()
        .strip_prefix(common_buckd_dir.as_path())
        .ok()?;
    let isolation = rel.file_name()?.to_str()?;
    if isolation.is_empty() {
        return None;
    }
    let root_rel = rel.parent()?;
    if root_rel.as_os_str().is_empty() {
        return None;
    }
    let project_root = reconstruct_project_root(root_rel)?;
    let isolation = FileNameBuf::unchecked_new(isolation);
    Some((project_root, isolation))
}

#[cfg(unix)]
fn reconstruct_project_root(root_rel: &Path) -> Option<AbsNormPathBuf> {
    let mut abs = PathBuf::from("/");
    abs.push(root_rel);
    AbsNormPathBuf::try_from(abs).ok()
}

#[cfg(windows)]
fn reconstruct_project_root(root_rel: &Path) -> Option<AbsNormPathBuf> {
    let mut comps = root_rel.components();
    let drive = comps.next()?.as_os_str().to_str()?;
    let mut abs = PathBuf::from(format!("{drive}:\\"));
    for c in comps {
        abs.push(c);
    }
    AbsNormPathBuf::try_from(abs).ok()
}

fn collect_daemon_dirs(dir: &AbsNormPath, out: &mut Vec<DaemonDir>) {
    let Ok(Some(read)) = fs_util::read_dir_if_exists(dir) else {
        return;
    };
    for entry in read.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let daemon_dir = DaemonDir { path: path.clone() };
        if daemon_dir.buckd_info().as_path().exists() {
            out.push(daemon_dir);
        } else {
            collect_daemon_dirs(&path, out);
        }
    }
}

#[derive(Deserialize)]
struct BuckdInfoPid {
    pid: i64,
}

fn daemon_process_is_alive(daemon_dir: &DaemonDir) -> bool {
    let Ok(bytes) = fs_util::read(daemon_dir.buckd_info().as_abs_path()) else {
        return false;
    };
    let Ok(info) = serde_json::from_slice::<BuckdInfoPid>(&bytes) else {
        return false;
    };
    let Ok(pid) = Pid::from_i64(info.pid) else {
        return false;
    };
    process_exists(pid).unwrap_or(false)
}

fn git_identity(project_root: &AbsNormPath) -> Option<(String, String)> {
    let common = git_stdout(project_root, &["rev-parse", "--git-common-dir"])?;
    let common_dir = canonicalize_git_path(project_root, &common)?;
    let head = git_stdout(project_root, &["rev-parse", "HEAD"])?;
    let dirty = git_stdout(project_root, &["diff", "--name-only", "HEAD"]).unwrap_or_default();
    let untracked = git_stdout(
        project_root,
        &["ls-files", "--others", "--exclude-standard"],
    )
    .unwrap_or_default();

    let mut hasher = Sha256::new();
    put_chunk(&mut hasher, b"head");
    put_chunk(&mut hasher, head.as_bytes());

    let mut extra: Vec<String> = Vec::new();
    for line in dirty.lines().chain(untracked.lines()) {
        let line = line.trim();
        if line.is_empty() || line == "buck-out" || line.starts_with("buck-out/") {
            continue;
        }
        extra.push(line.replace('\\', "/"));
    }
    extra.sort();
    extra.dedup();
    for rel in extra {
        put_chunk(&mut hasher, b"file");
        put_chunk(&mut hasher, rel.as_bytes());
        let path = project_root.as_path().join(&rel);
        match std::fs::read(&path) {
            Ok(bytes) => {
                put_chunk(&mut hasher, b"content");
                put_chunk(&mut hasher, &bytes);
            }
            Err(_) => put_chunk(&mut hasher, b"missing"),
        }
    }
    Some((common_dir, hex::encode(hasher.finalize())))
}

fn canonicalize_git_path(project_root: &AbsNormPath, git_path: &str) -> Option<String> {
    let path = Path::new(git_path);
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        project_root.as_path().join(path)
    };
    let canon = std::fs::canonicalize(&abs).unwrap_or(abs);
    Some(canon.to_string_lossy().replace('\\', "/"))
}

fn git_stdout(project_root: &AbsNormPath, args: &[&str]) -> Option<String> {
    let output = buck2_util::process::background_command("git")
        .args(args)
        .current_dir(project_root.as_path())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let s = String::from_utf8(output.stdout).ok()?;
    Some(s.trim_end_matches(['\n', '\r']).to_owned())
}

fn config_digest(project_root: &AbsNormPath) -> String {
    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    let _ = collect_config_files(project_root, project_root, &mut files);
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let mut hasher = Sha256::new();
    for (rel, bytes) in files {
        put_chunk(&mut hasher, rel.as_bytes());
        put_chunk(&mut hasher, &bytes);
    }
    hex::encode(hasher.finalize())
}

fn collect_config_files(
    root: &AbsNormPath,
    dir: &AbsNormPath,
    out: &mut Vec<(String, Vec<u8>)>,
) -> buck2_error::Result<()> {
    let Some(read) = fs_util::read_dir_if_exists(dir)? else {
        return Ok(());
    };
    for entry in read {
        let entry = entry?;
        let path = entry.path();
        let name = path
            .as_path()
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("");
        if name == ".git" || name == "buck-out" {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            collect_config_files(root, &path, out)?;
            continue;
        }
        if name == ".buckconfig" || name == ".buckconfig.local" {
            if let Ok(bytes) = fs_util::read(path.as_abs_path()) {
                let rel = path
                    .as_path()
                    .strip_prefix(root.as_path())
                    .map(|p| p.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_else(|_| name.to_owned());
                out.push((rel, bytes));
            }
        }
    }
    Ok(())
}

fn put_chunk(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn daemon_dir(path: &str) -> DaemonDir {
        DaemonDir {
            path: AbsNormPathBuf::try_from(path.to_owned()).unwrap(),
        }
    }

    fn git_id(common: &str, isolation: &str, config: &str, tree: &str) -> WorktreeShareIdentity {
        WorktreeShareIdentity {
            repo_id: RepoId::Git {
                common_dir: common.to_owned(),
            },
            isolation: isolation.to_owned(),
            config_digest: config.to_owned(),
            tree_digest: tree.to_owned(),
        }
    }

    fn unshared(root: &str, isolation: &str) -> WorktreeShareIdentity {
        WorktreeShareIdentity {
            repo_id: RepoId::Unshared {
                project_root: root.to_owned(),
            },
            isolation: isolation.to_owned(),
            config_digest: "cfg".to_owned(),
            tree_digest: String::new(),
        }
    }

    fn candidate(path: &str, identity: WorktreeShareIdentity) -> RunningDaemonCandidate {
        RunningDaemonCandidate {
            daemon_dir: daemon_dir(path),
            identity,
        }
    }

    #[test]
    fn unshared_never_shares() {
        let a = unshared("/wt-a", "v2");
        let b = unshared("/wt-a", "v2");
        assert!(!a.can_share_with(&b));
        let git = git_id("/repo/.git", "v2", "c", "t");
        assert!(!a.can_share_with(&git));
    }

    #[test]
    fn identical_git_worktrees_share() {
        let a = git_id("/repo/.git", "v2", "cfg", "tree");
        let b = git_id("/repo/.git", "v2", "cfg", "tree");
        assert!(a.can_share_with(&b));
    }

    #[test]
    fn different_isolation_does_not_share() {
        let a = git_id("/repo/.git", "v2", "cfg", "tree");
        let b = git_id("/repo/.git", "oracle", "cfg", "tree");
        assert!(!a.can_share_with(&b));
    }

    #[test]
    fn different_config_does_not_share() {
        let a = git_id("/repo/.git", "v2", "cfg-a", "tree");
        let b = git_id("/repo/.git", "v2", "cfg-b", "tree");
        assert!(!a.can_share_with(&b));
    }

    #[test]
    fn different_tree_does_not_share() {
        let a = git_id("/repo/.git", "v2", "cfg", "tree-a");
        let b = git_id("/repo/.git", "v2", "cfg", "tree-b");
        assert!(!a.can_share_with(&b));
    }

    #[test]
    fn different_repo_does_not_share() {
        let a = git_id("/repo-a/.git", "v2", "cfg", "tree");
        let b = git_id("/repo-b/.git", "v2", "cfg", "tree");
        assert!(!a.can_share_with(&b));
    }

    #[test]
    fn select_own_when_no_candidates() {
        let id = git_id("/repo/.git", "v2", "c", "t");
        let own = daemon_dir("/buckd/wt-b/v2");
        assert_eq!(select_daemon(&id, &own, &[]), DaemonSelection::Own);
    }

    #[test]
    fn select_own_when_only_self_matches() {
        let id = git_id("/repo/.git", "v2", "c", "t");
        let own = daemon_dir("/buckd/wt-b/v2");
        let candidates = vec![candidate("/buckd/wt-b/v2", id.clone())];
        assert_eq!(select_daemon(&id, &own, &candidates), DaemonSelection::Own);
    }

    #[test]
    fn select_shared_when_other_worktree_matches() {
        let id = git_id("/repo/.git", "v2", "c", "t");
        let own = daemon_dir("/buckd/wt-b/v2");
        let candidates = vec![candidate("/buckd/wt-a/v2", id.clone())];
        assert_eq!(
            select_daemon(&id, &own, &candidates),
            DaemonSelection::Shared {
                daemon_dir: daemon_dir("/buckd/wt-a/v2"),
            }
        );
    }

    #[test]
    fn reconverge_picks_lexicographically_smallest_daemon_dir() {
        let id = git_id("/repo/.git", "v2", "c", "t");
        let own = daemon_dir("/buckd/wt-b/v2");
        let candidates = vec![
            candidate("/buckd/wt-b/v2", id.clone()),
            candidate("/buckd/wt-a/v2", id.clone()),
            candidate("/buckd/wt-c/v2", id.clone()),
        ];
        assert_eq!(
            select_daemon(&id, &own, &candidates),
            DaemonSelection::Shared {
                daemon_dir: daemon_dir("/buckd/wt-a/v2"),
            }
        );
    }

    #[test]
    fn fork_when_candidate_config_diverged() {
        let self_id = git_id("/repo/.git", "v2", "cfg-b", "t");
        let other_id = git_id("/repo/.git", "v2", "cfg-a", "t");
        let own = daemon_dir("/buckd/wt-b/v2");
        let candidates = vec![candidate("/buckd/wt-a/v2", other_id)];
        assert_eq!(
            select_daemon(&self_id, &own, &candidates),
            DaemonSelection::Own
        );
    }

    #[test]
    fn is_guest_attach_detects_other_dir() {
        assert!(is_guest_attach(
            &daemon_dir("/buckd/wt-b/v2"),
            &daemon_dir("/buckd/wt-a/v2")
        ));
        assert!(!is_guest_attach(
            &daemon_dir("/buckd/wt-a/v2"),
            &daemon_dir("/buckd/wt-a/v2")
        ));
    }

    #[cfg(unix)]
    #[test]
    fn working_dir_uses_connected_daemon_not_identity_resolution() {
        use buck2_core::fs::project::ProjectRoot;
        use buck2_core::fs::project_rel_path::ProjectRelativePath;

        use crate::invocation_roots::InvocationRoots;

        let guest_root = AbsNormPathBuf::try_from("/wt-b".to_owned()).unwrap();
        let guest_paths = InvocationPaths {
            roots: InvocationRoots {
                project_root: ProjectRoot::new_unchecked(guest_root.clone()),
                cwd: ProjectRelativePath::empty().to_buf(),
            },
            isolation: FileNameBuf::unchecked_new("v2"),
        };
        let own = guest_paths.daemon_dir().unwrap();
        let client_cwd = AbsNormPath::new("/wt-b").unwrap();

        let local = working_dir_for_daemon(&guest_paths, client_cwd, &own).unwrap();
        assert_eq!(
            local.as_path(),
            Path::new("/wt-b"),
            "fail-closed to own daemon must keep the guest cwd"
        );

        let owner_paths = InvocationPaths {
            roots: InvocationRoots {
                project_root: ProjectRoot::new_unchecked(
                    AbsNormPathBuf::try_from("/wt-a".to_owned()).unwrap(),
                ),
                cwd: ProjectRelativePath::empty().to_buf(),
            },
            isolation: FileNameBuf::unchecked_new("v2"),
        };
        let owner_dir = owner_paths.daemon_dir().unwrap();
        let remapped = working_dir_for_daemon(&guest_paths, client_cwd, &owner_dir).unwrap();
        assert_eq!(
            remapped.as_path(),
            Path::new("/wt-a"),
            "successful guest attach remaps onto the owner root"
        );
    }

    #[cfg(unix)]
    #[test]
    fn remap_guest_cwd_onto_owner_root() {
        use buck2_core::fs::project_rel_path::ProjectRelativePath;
        let owner = AbsNormPath::new("/tmp/owner").unwrap();
        let rel = ProjectRelativePath::unchecked_new("pkg/sub");
        assert_eq!(
            remap_cwd_onto_daemon_root(owner, rel).as_path(),
            Path::new("/tmp/owner/pkg/sub")
        );
        let empty = ProjectRelativePath::empty();
        assert_eq!(
            remap_cwd_onto_daemon_root(owner, empty).as_path(),
            Path::new("/tmp/owner")
        );
    }

    #[cfg(unix)]
    #[test]
    fn parse_daemon_dir_unix() {
        let common = AbsNormPath::new("/home/u/.buck/buckd").unwrap();
        let daemon = AbsNormPath::new("/home/u/.buck/buckd/home/u/proj/v2").unwrap();
        let (root, iso) = project_root_and_isolation_from_daemon_dir(common, daemon).unwrap();
        assert_eq!(root.as_path(), Path::new("/home/u/proj"));
        assert_eq!(iso.as_str(), "v2");
    }

    #[cfg(unix)]
    #[test]
    fn parse_daemon_dir_rejects_isolation_only() {
        let common = AbsNormPath::new("/home/u/.buck/buckd").unwrap();
        let daemon = AbsNormPath::new("/home/u/.buck/buckd/v2").unwrap();
        assert!(project_root_and_isolation_from_daemon_dir(common, daemon).is_none());
    }

    fn run_git(dir: &Path, args: &[&str]) {
        let output = buck2_util::process::background_command("git")
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn init_repo(dir: &Path) {
        run_git(dir, &["init"]);
        run_git(
            dir,
            &["config", "user.email", "buck2-worktree-share@example.com"],
        );
        run_git(dir, &["config", "user.name", "Buck2 Worktree Share"]);
        run_git(dir, &["config", "commit.gpgsign", "false"]);
        std::fs::write(dir.join(".buckconfig"), "[cells]\nroot = .\nprelude = .\n").unwrap();
        std::fs::write(dir.join("src.txt"), "hello\n").unwrap();
        run_git(dir, &["add", "."]);
        run_git(dir, &["commit", "-m", "init"]);
    }

    #[test]
    fn compute_identity_matches_for_identical_worktrees() {
        let tmp = tempfile::tempdir().unwrap();
        let main = tmp.path().join("main");
        std::fs::create_dir(&main).unwrap();
        init_repo(&main);
        let wt = tmp.path().join("wt");
        run_git(&main, &["worktree", "add", wt.to_str().unwrap()]);

        let main_abs = AbsNormPathBuf::new(main.canonicalize().unwrap()).unwrap();
        let wt_abs = AbsNormPathBuf::new(wt.canonicalize().unwrap()).unwrap();
        let a = compute_identity(&main_abs, "v2");
        let b = compute_identity(&wt_abs, "v2");
        assert!(
            a.can_share_with(&b),
            "identical worktrees should share: {a:?} vs {b:?}"
        );
        assert_eq!(a.config_digest, b.config_digest);
        assert_eq!(a.tree_digest, b.tree_digest);
        match (&a.repo_id, &b.repo_id) {
            (RepoId::Git { common_dir: ca }, RepoId::Git { common_dir: cb }) => {
                assert_eq!(ca, cb);
            }
            other => panic!("expected git repo ids, got {other:?}"),
        }
    }

    #[test]
    fn compute_identity_forks_on_config_divergence_and_rejoins() {
        let tmp = tempfile::tempdir().unwrap();
        let main = tmp.path().join("main");
        std::fs::create_dir(&main).unwrap();
        init_repo(&main);
        let wt = tmp.path().join("wt");
        run_git(&main, &["worktree", "add", wt.to_str().unwrap()]);

        let main_abs = AbsNormPathBuf::new(main.canonicalize().unwrap()).unwrap();
        let wt_abs = AbsNormPathBuf::new(wt.canonicalize().unwrap()).unwrap();

        let original = std::fs::read_to_string(wt.join(".buckconfig")).unwrap();
        std::fs::write(
            wt.join(".buckconfig"),
            original.clone() + "\n[build]\nfoo = 1\n",
        )
        .unwrap();

        let a = compute_identity(&main_abs, "v2");
        let b = compute_identity(&wt_abs, "v2");
        assert!(
            !a.can_share_with(&b),
            "diverged config must not share: {a:?} vs {b:?}"
        );

        std::fs::write(wt.join(".buckconfig"), original).unwrap();
        let a2 = compute_identity(&main_abs, "v2");
        let b2 = compute_identity(&wt_abs, "v2");
        assert!(
            a2.can_share_with(&b2),
            "reconverged config must share again: {a2:?} vs {b2:?}"
        );
    }

    #[test]
    fn compute_identity_forks_on_source_divergence() {
        let tmp = tempfile::tempdir().unwrap();
        let main = tmp.path().join("main");
        std::fs::create_dir(&main).unwrap();
        init_repo(&main);
        let wt = tmp.path().join("wt");
        run_git(&main, &["worktree", "add", wt.to_str().unwrap()]);

        let main_abs = AbsNormPathBuf::new(main.canonicalize().unwrap()).unwrap();
        let wt_abs = AbsNormPathBuf::new(wt.canonicalize().unwrap()).unwrap();

        std::fs::write(wt.join("src.txt"), "changed\n").unwrap();
        let a = compute_identity(&main_abs, "v2");
        let b = compute_identity(&wt_abs, "v2");
        assert!(
            !a.can_share_with(&b),
            "dirty worktree must not share: {a:?} vs {b:?}"
        );
    }

    #[test]
    fn compute_identity_isolation_is_part_of_key() {
        let tmp = tempfile::tempdir().unwrap();
        let main = tmp.path().join("main");
        std::fs::create_dir(&main).unwrap();
        init_repo(&main);
        let root = AbsNormPathBuf::new(main.canonicalize().unwrap()).unwrap();
        let v2 = compute_identity(&root, "v2");
        let oracle = compute_identity(&root, "oracle");
        assert!(!v2.can_share_with(&oracle));
    }
}
