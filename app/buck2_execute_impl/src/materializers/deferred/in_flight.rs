/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! Outputs of local actions that have been invalidated and not yet declared.
//!
//! Clean-stale deletes buck-out paths the materializer is not tracking. A local
//! action invalidates its declared outputs before it runs and only declares them
//! again after the process exits, so the directory rustc is writing looks like
//! garbage for the whole compile. This set is the exception list.

use std::collections::HashMap;

use buck2_core::fs::project_rel_path::ProjectRelativePath;
use buck2_core::fs::project_rel_path::ProjectRelativePathBuf;
use parking_lot::Mutex;

/// How `path` relates to the outputs currently being written by local actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InFlightRelation {
    /// No in-flight output is this path, inside it, or under it.
    None,
    /// `path` is an in-flight output, or lies inside one.
    Protected,
    /// An in-flight output lies strictly under `path`.
    Ancestor,
}

#[derive(Debug, Default)]
pub(crate) struct InFlightOutputSet {
    paths: Mutex<HashMap<ProjectRelativePathBuf, u32>>,
}

impl InFlightOutputSet {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn begin(&self, paths: &[ProjectRelativePathBuf]) {
        let mut guard = self.paths.lock();
        for path in paths {
            // `starts_with("")` is true for every path. Never record that.
            if path.iter().next().is_none() {
                continue;
            }
            *guard.entry(path.clone()).or_insert(0) += 1;
        }
    }

    pub(crate) fn end(&self, paths: &[ProjectRelativePathBuf]) {
        let mut guard = self.paths.lock();
        for path in paths {
            let Some(count) = guard.get_mut(path) else {
                continue;
            };
            *count = count.saturating_sub(1);
            if *count == 0 {
                guard.remove(path);
            }
        }
    }

    pub(crate) fn relation(&self, path: &ProjectRelativePath) -> InFlightRelation {
        let guard = self.paths.lock();
        relation_locked(&guard, path)
    }

    /// Delete `path` only when it is not protected.
    ///
    /// The lock is held across `tracked` and `delete`. `begin` blocks until both
    /// have returned, so the action cannot start writing until a delete that
    /// already observed "not in flight" has finished. `tracked` may block on the
    /// materializer command thread; that thread must not take this lock.
    pub(crate) fn clean_untracked_path<T, D>(
        &self,
        path: &ProjectRelativePath,
        tracked: T,
        delete: D,
    ) -> buck2_error::Result<bool>
    where
        T: FnOnce() -> bool,
        D: FnOnce() -> buck2_error::Result<()>,
    {
        let guard = self.paths.lock();
        if relation_locked(&guard, path) != InFlightRelation::None {
            return Ok(false);
        }
        if tracked() {
            return Ok(false);
        }
        delete()?;
        Ok(true)
    }
}

fn relation_locked(
    paths: &HashMap<ProjectRelativePathBuf, u32>,
    path: &ProjectRelativePath,
) -> InFlightRelation {
    let mut ancestor = false;
    for inflight in paths.keys() {
        if path.starts_with(inflight.as_ref()) {
            return InFlightRelation::Protected;
        }
        if inflight.as_ref() != path && inflight.starts_with(path) {
            ancestor = true;
        }
    }
    if ancestor {
        InFlightRelation::Ancestor
    } else {
        InFlightRelation::None
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    use super::*;

    fn path(s: &str) -> ProjectRelativePathBuf {
        ProjectRelativePathBuf::unchecked_new(s.to_owned())
    }

    #[test]
    fn clean_deletes_untracked_path_until_begin_and_not_after() {
        let set = InFlightOutputSet::new();
        let output = path("buck-out/v2/gen/cfg/LPPR/extras/libcrate");
        let mut deleted = false;
        let ran = set
            .clean_untracked_path(
                output.as_ref(),
                || false,
                || {
                    deleted = true;
                    Ok(())
                },
            )
            .unwrap();
        assert!(ran);
        assert!(deleted);

        deleted = false;
        set.begin(std::slice::from_ref(&output));
        assert_eq!(set.relation(output.as_ref()), InFlightRelation::Protected);

        let child = path("buck-out/v2/gen/cfg/LPPR/extras/libcrate/rmetaABC");
        assert_eq!(set.relation(child.as_ref()), InFlightRelation::Protected);
        let ran = set
            .clean_untracked_path(child.as_ref(), || false, || {
                deleted = true;
                Ok(())
            })
            .unwrap();
        assert!(!ran);
        assert!(!deleted);

        let parent = path("buck-out/v2/gen/cfg/LPPR/extras");
        assert_eq!(set.relation(parent.as_ref()), InFlightRelation::Ancestor);
        let ran = set
            .clean_untracked_path(parent.as_ref(), || false, || {
                deleted = true;
                Ok(())
            })
            .unwrap();
        assert!(!ran);

        let sibling = path("buck-out/v2/gen/cfg/LPPR/extras/libother");
        assert_eq!(set.relation(sibling.as_ref()), InFlightRelation::None);
        // Component-wise: `libcrate` must not protect `libcrate2`.
        let prefix_sibling = path("buck-out/v2/gen/cfg/LPPR/extras/libcrate2");
        assert_eq!(
            set.relation(prefix_sibling.as_ref()),
            InFlightRelation::None
        );
        let ran = set
            .clean_untracked_path(sibling.as_ref(), || false, || {
                deleted = true;
                Ok(())
            })
            .unwrap();
        assert!(ran);
        assert!(deleted);

        // A second begin keeps the output protected across one matching end.
        deleted = false;
        set.begin(std::slice::from_ref(&output));
        set.end(std::slice::from_ref(&output));
        assert_eq!(set.relation(output.as_ref()), InFlightRelation::Protected);
        set.end(std::slice::from_ref(&output));
        assert_eq!(set.relation(output.as_ref()), InFlightRelation::None);

        // Declared into the tree: the probe says covered, so do not delete.
        let ran = set
            .clean_untracked_path(output.as_ref(), || true, || {
                deleted = true;
                Ok(())
            })
            .unwrap();
        assert!(!ran);
        assert!(!deleted);

        let ran = set
            .clean_untracked_path(output.as_ref(), || false, || {
                deleted = true;
                Ok(())
            })
            .unwrap();
        assert!(ran);
        assert!(deleted);
    }

    #[test]
    fn begin_blocks_until_an_in_progress_delete_finishes() {
        let set = Arc::new(InFlightOutputSet::new());
        let output = path("buck-out/v2/gen/cfg/LPPR/extras/libcrate");
        let entered = Arc::new(std::sync::Barrier::new(2));
        let release = Arc::new(std::sync::Barrier::new(2));
        let order = Arc::new(std::sync::Mutex::new(Vec::new()));
        let begun = Arc::new(AtomicBool::new(false));

        let set_delete = set.clone();
        let entered_delete = entered.clone();
        let release_delete = release.clone();
        let order_delete = order.clone();
        let output_delete = output.clone();
        let deleter = std::thread::spawn(move || {
            set_delete
                .clean_untracked_path(
                    output_delete.as_ref(),
                    || {
                        entered_delete.wait();
                        release_delete.wait();
                        false
                    },
                    || {
                        order_delete.lock().unwrap().push("deleted");
                        Ok(())
                    },
                )
                .unwrap();
        });

        entered.wait();
        let set_begin = set.clone();
        let order_begin = order.clone();
        let begun_flag = begun.clone();
        let output_begin = output.clone();
        let beginner = std::thread::spawn(move || {
            set_begin.begin(std::slice::from_ref(&output_begin));
            order_begin.lock().unwrap().push("begun");
            begun_flag.store(true, Ordering::SeqCst);
        });

        // The delete holds the lock inside `tracked`. begin cannot finish yet.
        assert!(
            !begun.load(Ordering::SeqCst),
            "begin returned while clean_untracked_path still held the lock"
        );
        release.wait();
        deleter.join().unwrap();
        beginner.join().unwrap();
        assert!(begun.load(Ordering::SeqCst));
        assert_eq!(order.lock().unwrap().as_slice(), ["deleted", "begun"]);
        assert_eq!(set.relation(output.as_ref()), InFlightRelation::Protected);

        // The delete that loses the race, after begin, does not remove the output.
        let deleted = AtomicUsize::new(0);
        let ran = set
            .clean_untracked_path(output.as_ref(), || false, || {
                deleted.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
            .unwrap();
        assert!(!ran);
        assert_eq!(deleted.load(Ordering::SeqCst), 0);
    }
}
