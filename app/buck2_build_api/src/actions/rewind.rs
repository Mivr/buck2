/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Mutex;

use allocative::Allocative;
use buck2_artifact::actions::key::ActionKey;
use buck2_directory::directory::entry::DirectoryEntry;
use buck2_error::buck2_error;
use buck2_execute::artifact_value::ArtifactValue;
use buck2_execute::directory::ActionDirectoryMember;
use buck2_execute::directory::ActionSharedDirectory;
use buck2_hash::BuckIndexMap;
use dice::DiceComputations;
use dice::UserComputationData;
use dice_futures::cancellation::CancellationContext;
use dupe::Dupe;

use crate::actions::calculation::ActionCalculation;
use crate::actions::execute::action_executor::ActionOutputs;
use crate::artifact_groups::ArtifactGroup;
use crate::artifact_groups::ArtifactGroupValues;

pub const MAX_ACTION_REWIND_ATTEMPTS: usize = 3;

#[derive(Default)]
struct CoordinatorState {
    /// Number of times a downstream action has retried to recover from lost inputs.
    retry_counts: HashMap<ActionKey, usize>,
    /// Number of times an upstream action has been regenerated / rewound.
    rewind_counts: HashMap<ActionKey, usize>,
    /// Set of actions currently being rewound (to bypass action cache read).
    rewinding_actions: HashSet<ActionKey>,
    /// Cache of freshly produced outputs from rewound actions.
    rewound_outputs: HashMap<ActionKey, Arc<ActionOutputs>>,
    /// Tracks which downstream action triggered the rewind of an upstream action.
    rewound_by: HashMap<ActionKey, ActionKey>,
    /// Cache of rewind errors for actions that failed during rewind.
    rewind_errors: HashMap<ActionKey, buck2_error::Error>,
    /// Synchronization for in-flight rewinds to avoid duplicate concurrent re-execution.
    in_flight: HashMap<
        ActionKey,
        tokio::sync::watch::Receiver<Option<Result<Arc<ActionOutputs>, buck2_error::Error>>>,
    >,
}

/// ActionRewindCoordinator coordinates action rewinding (re-executing upstream actions)
/// when remote execution or local materialization fails due to lost CAS inputs.
#[derive(Allocative, Default)]
pub struct ActionRewindCoordinator {
    #[allocative(skip)]
    state: Mutex<CoordinatorState>,
}

impl ActionRewindCoordinator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Reset all coordinator internal state across all tracking maps.
    pub fn reset(&self) {
        let mut state = self.state.lock().unwrap();
        state.retry_counts.clear();
        state.rewind_counts.clear();
        state.rewinding_actions.clear();
        state.rewound_outputs.clear();
        state.rewound_by.clear();
        state.rewind_errors.clear();
        state.in_flight.clear();
    }

    /// Check if the downstream action can retry without exceeding the maximum attempts limit.
    pub fn can_retry(&self, action_key: &ActionKey, max_attempts: usize) -> bool {
        let state = self.state.lock().unwrap();
        state.retry_counts.get(action_key).copied().unwrap_or(0) < max_attempts
    }

    /// Check if the action can be rewound without exceeding the maximum attempts limit.
    pub fn can_rewind(&self, action_key: &ActionKey, max_attempts: usize) -> bool {
        let state = self.state.lock().unwrap();
        state.rewind_counts.get(action_key).copied().unwrap_or(0) < max_attempts
    }

    /// Record a retry attempt for the given downstream action key and return the new count.
    pub fn record_retry(&self, action_key: &ActionKey) -> usize {
        let mut state = self.state.lock().unwrap();
        let count = state.retry_counts.entry(action_key.clone()).or_insert(0);
        *count += 1;
        *count
    }

    /// Record a rewind attempt for the given action key and return the new count.
    pub fn record_rewind(&self, action_key: &ActionKey) -> usize {
        let mut state = self.state.lock().unwrap();
        let count = state.rewind_counts.entry(action_key.clone()).or_insert(0);
        *count += 1;
        *count
    }

    /// Get current retry count for a downstream action.
    pub fn get_retry_count(&self, action_key: &ActionKey) -> usize {
        let state = self.state.lock().unwrap();
        state.retry_counts.get(action_key).copied().unwrap_or(0)
    }

    /// Get current rewind count for an upstream action.
    pub fn get_rewind_count(&self, action_key: &ActionKey) -> usize {
        let state = self.state.lock().unwrap();
        state.rewind_counts.get(action_key).copied().unwrap_or(0)
    }

    /// Check whether an action is currently undergoing a rewind (used to skip action cache read).
    pub fn is_action_rewinding(&self, action_key: &ActionKey) -> bool {
        let state = self.state.lock().unwrap();
        state.rewinding_actions.contains(action_key)
    }

    /// Mark an action as currently rewinding.
    pub fn mark_action_rewinding(&self, action_key: &ActionKey) {
        let mut state = self.state.lock().unwrap();
        state.rewinding_actions.insert(action_key.clone());
    }

    /// Unmark an action as rewinding.
    pub fn unmark_action_rewinding(&self, action_key: &ActionKey) {
        let mut state = self.state.lock().unwrap();
        state.rewinding_actions.remove(action_key);
    }

    /// Get rewound outputs for an action if previously produced during a rewind.
    pub fn get_rewound_outputs(&self, action_key: &ActionKey) -> Option<Arc<ActionOutputs>> {
        let state = self.state.lock().unwrap();
        state.rewound_outputs.get(action_key).cloned()
    }

    /// Store newly produced outputs from a rewound action.
    pub fn record_rewound_outputs(&self, action_key: &ActionKey, outputs: ActionOutputs) {
        let mut state = self.state.lock().unwrap();
        state
            .rewound_outputs
            .insert(action_key.clone(), Arc::new(outputs));
    }

    /// Invalidate existing rewound outputs and cached errors for given action keys so they will re-execute.
    pub fn invalidate_rewound_outputs(&self, action_keys: &[ActionKey]) {
        let mut state = self.state.lock().unwrap();
        for action_key in action_keys {
            state.rewound_outputs.remove(action_key);
            state.rewind_errors.remove(action_key);
            state.rewound_by.remove(action_key);
        }
    }

    /// Check if any of the given upstream actions were previously rewound by a different downstream action.
    pub fn is_rewound_by_other(
        &self,
        downstream_key: &ActionKey,
        upstream_keys: &[ActionKey],
    ) -> bool {
        let state = self.state.lock().unwrap();
        upstream_keys.iter().any(|k| {
            state.rewound_outputs.contains_key(k)
                && state.rewound_by.get(k).is_some_and(|by| by != downstream_key)
        })
    }

    fn matches_digest(candidate: &str, target: &str) -> bool {
        if candidate.eq_ignore_ascii_case(target) || target.eq_ignore_ascii_case(candidate) {
            return true;
        }
        let target_hash = target.split('/').next().unwrap_or(target);
        let cand_hash = candidate.split('/').next().unwrap_or(candidate);
        cand_hash.eq_ignore_ascii_case(target_hash)
    }

    fn directory_contains_digest(dir: &ActionSharedDirectory, target: &str) -> bool {
        let mut stack = vec![dir];
        while let Some(current) = stack.pop() {
            let dir_digest = current.fingerprint().data().raw_digest().to_string();
            if Self::matches_digest(&dir_digest, target) {
                return true;
            }
            for (_name, entry) in current.entries() {
                match entry {
                    DirectoryEntry::Dir(child_dir) => {
                        stack.push(child_dir);
                    }
                    DirectoryEntry::Leaf(ActionDirectoryMember::File(f)) => {
                        let file_digest = f.digest.data().raw_digest().to_string();
                        if Self::matches_digest(&file_digest, target) {
                            return true;
                        }
                    }
                    DirectoryEntry::Leaf(ActionDirectoryMember::Symlink(_)) => {}
                    DirectoryEntry::Leaf(ActionDirectoryMember::ExternalSymlink(_)) => {}
                }
            }
        }
        false
    }

    fn artifact_value_contains_digest(value: &ArtifactValue, target: &str) -> bool {
        if let Some(digest) = value.digest() {
            let digest_str = digest.raw_digest().to_string();
            if Self::matches_digest(&digest_str, target) {
                return true;
            }
        }
        if let DirectoryEntry::Dir(dir) = value.entry() {
            if Self::directory_contains_digest(dir, target) {
                return true;
            }
        }
        if let Some(deps) = value.deps() {
            if Self::directory_contains_digest(deps, target) {
                return true;
            }
        }
        false
    }

    /// Find upstream producing action(s) for missing inputs from ensured_inputs.
    /// If target_digest is given, matches artifacts with that CAS digest (including
    /// deeply inspecting nested files inside directory artifacts);
    /// otherwise falls back to all upstream producing actions of build artifacts.
    pub fn find_producing_actions(
        &self,
        ensured_inputs: &BuckIndexMap<ArtifactGroup, ArtifactGroupValues>,
        target_digest: Option<&str>,
    ) -> Vec<ActionKey> {
        let mut matched_actions = Vec::new();
        let mut all_upstream_actions = Vec::new();

        for (artifact, value) in ArtifactGroupValues::iter_many(ensured_inputs.values()) {
            if let Some(action_key) = artifact.action_key() {
                let key = action_key.clone();
                if !all_upstream_actions.contains(&key) {
                    all_upstream_actions.push(key.clone());
                }

                if let Some(target) = target_digest {
                    if Self::artifact_value_contains_digest(value, target) {
                        if !matched_actions.contains(&key) {
                            matched_actions.push(key);
                        }
                    }
                }
            }
        }

        if !matched_actions.is_empty() {
            matched_actions
        } else {
            all_upstream_actions
        }
    }

    /// Rewind and re-execute a set of upstream actions on behalf of a specific downstream action.
    pub async fn rewind_and_reexecute_actions_for_downstream(
        &self,
        ctx: &mut DiceComputations<'_>,
        cancellation: &CancellationContext,
        downstream_key: &ActionKey,
        action_keys: &[ActionKey],
    ) -> buck2_error::Result<()> {
        for action_key in action_keys {
            self.rewind_action(ctx, cancellation, action_key, Some(downstream_key))
                .await?;
        }
        Ok(())
    }

    /// Rewind and re-execute a set of upstream actions.
    pub async fn rewind_and_reexecute_actions(
        &self,
        ctx: &mut DiceComputations<'_>,
        cancellation: &CancellationContext,
        action_keys: &[ActionKey],
    ) -> buck2_error::Result<()> {
        for action_key in action_keys {
            self.rewind_action(ctx, cancellation, action_key, None)
                .await?;
        }
        Ok(())
    }

    async fn rewind_action(
        &self,
        ctx: &mut DiceComputations<'_>,
        cancellation: &CancellationContext,
        action_key: &ActionKey,
        downstream_key: Option<&ActionKey>,
    ) -> buck2_error::Result<()> {
        loop {
            enum RewindStatus {
                Success,
                Wait(
                    tokio::sync::watch::Receiver<
                        Option<Result<Arc<ActionOutputs>, buck2_error::Error>>,
                    >,
                ),
                Execute(
                    tokio::sync::watch::Sender<
                        Option<Result<Arc<ActionOutputs>, buck2_error::Error>>,
                    >,
                ),
            }

            let status = {
                let mut state = self.state.lock().unwrap();
                if state.rewound_outputs.contains_key(action_key) {
                    RewindStatus::Success
                } else if let Some(rx) = state.in_flight.get(action_key) {
                    RewindStatus::Wait(rx.clone())
                } else {
                    let count = state.rewind_counts.get(action_key).copied().unwrap_or(0);
                    if count >= MAX_ACTION_REWIND_ATTEMPTS {
                        if let Some(err) = state.rewind_errors.get(action_key) {
                            return Err(err.dupe());
                        }
                        return Err(buck2_error!(
                            buck2_error::ErrorTag::Tier0,
                            "Action rewind limit of {} exceeded for upstream action {}",
                            MAX_ACTION_REWIND_ATTEMPTS,
                            action_key
                        ));
                    }
                    state.rewind_errors.remove(action_key);
                    *state.rewind_counts.entry(action_key.clone()).or_insert(0) += 1;
                    let (tx, rx) = tokio::sync::watch::channel(None);
                    state.in_flight.insert(action_key.clone(), rx);
                    state.rewinding_actions.insert(action_key.clone());
                    RewindStatus::Execute(tx)
                }
            };

            match status {
                RewindStatus::Success => return Ok(()),
                RewindStatus::Wait(mut rx) => match rx.changed().await {
                    Ok(()) => {
                        let val = rx.borrow().clone();
                        if let Some(res) = val {
                            match res {
                                Ok(_outputs) => return Ok(()),
                                Err(e) => return Err(e),
                            }
                        }
                        continue;
                    }
                    Err(_) => {
                        // In-flight task was cancelled/dropped.
                        // Waiters wake up and loop back to take over execution.
                        continue;
                    }
                },
                RewindStatus::Execute(tx) => {
                    struct RewindDropGuard<'a> {
                        coordinator: &'a ActionRewindCoordinator,
                        action_key: &'a ActionKey,
                        downstream_key: Option<ActionKey>,
                        real_action_key: Option<ActionKey>,
                        tx: Option<
                            tokio::sync::watch::Sender<
                                Option<Result<Arc<ActionOutputs>, buck2_error::Error>>,
                            >,
                        >,
                        completed: bool,
                    }

                    impl<'a> Drop for RewindDropGuard<'a> {
                        fn drop(&mut self) {
                            if !self.completed {
                                let mut state = self.coordinator.state.lock().unwrap();
                                state.in_flight.remove(self.action_key);
                                state.rewinding_actions.remove(self.action_key);
                                if let Some(ref real_key) = self.real_action_key {
                                    state.in_flight.remove(real_key);
                                    state.rewinding_actions.remove(real_key);
                                }
                                if let Some(count) = state.rewind_counts.get_mut(self.action_key) {
                                    if *count > 0 {
                                        *count -= 1;
                                    }
                                }
                                if let Some(ref downstream) = self.downstream_key {
                                    if let Some(count) = state.retry_counts.get_mut(downstream) {
                                        if *count > 0 {
                                            *count -= 1;
                                        }
                                    }
                                }
                                drop(self.tx.take());
                            }
                        }
                    }

                    let mut guard = RewindDropGuard {
                        coordinator: self,
                        action_key,
                        downstream_key: downstream_key.cloned(),
                        real_action_key: None,
                        tx: Some(tx),
                        completed: false,
                    };

                    let action_res = ActionCalculation::get_action(ctx, action_key).await;
                    let (res, real_action_key) = match action_res {
                        Ok(action) => {
                            let key = action.key().dupe();
                            if key != *action_key {
                                let mut state = self.state.lock().unwrap();
                                state.rewinding_actions.insert(key.clone());
                                if let Some(ref tx) = guard.tx {
                                    state.in_flight.insert(key.clone(), tx.subscribe());
                                }
                            }
                            guard.real_action_key = Some(key.clone());
                            let build_res = crate::actions::calculation::build_action_no_redirect(
                                ctx,
                                cancellation,
                                action,
                            )
                            .await;
                            (build_res, Some(key))
                        }
                        Err(e) => (Err(e), None),
                    };

                    guard.completed = true;
                    let tx = guard.tx.take().unwrap();

                    let mut state = self.state.lock().unwrap();
                    state.rewinding_actions.remove(action_key);
                    state.in_flight.remove(action_key);
                    if let Some(ref real_key) = real_action_key {
                        if real_key != action_key {
                            state.rewinding_actions.remove(real_key);
                            state.in_flight.remove(real_key);
                        }
                    }

                    match res {
                        Ok(outputs) => {
                            let arc_outputs = Arc::new(outputs);
                            state
                                .rewound_outputs
                                .insert(action_key.clone(), arc_outputs.dupe());
                            if let Some(downstream) = downstream_key {
                                state.rewound_by.insert(action_key.clone(), downstream.clone());
                            }
                            if let Some(ref real_key) = real_action_key {
                                if real_key != action_key {
                                    state
                                        .rewound_outputs
                                        .insert(real_key.clone(), arc_outputs.dupe());
                                    let count = *state.rewind_counts.get(action_key).unwrap_or(&1);
                                    state.rewind_counts.insert(real_key.clone(), count);
                                    if let Some(downstream) = downstream_key {
                                        state.rewound_by.insert(real_key.clone(), downstream.clone());
                                    }
                                }
                            }
                            let _ = tx.send(Some(Ok(arc_outputs)));
                            return Ok(());
                        }
                        Err(e) => {
                            state.rewind_errors.insert(action_key.clone(), e.dupe());
                            if let Some(ref real_key) = real_action_key {
                                if real_key != action_key {
                                    state.rewind_errors.insert(real_key.clone(), e.dupe());
                                    let count = *state.rewind_counts.get(action_key).unwrap_or(&1);
                                    state.rewind_counts.insert(real_key.clone(), count);
                                }
                            }
                            let _ = tx.send(Some(Err(e.dupe())));
                            return Err(e);
                        }
                    }
                }
            }
        }
    }
}

pub trait HasActionRewindCoordinator {
    fn get_action_rewind_coordinator(&self) -> Option<Arc<ActionRewindCoordinator>>;
}

pub trait SetActionRewindCoordinator {
    fn set_action_rewind_coordinator(&mut self, coordinator: Arc<ActionRewindCoordinator>);
}

impl HasActionRewindCoordinator for UserComputationData {
    fn get_action_rewind_coordinator(&self) -> Option<Arc<ActionRewindCoordinator>> {
        self.data.get::<Arc<ActionRewindCoordinator>>().ok().cloned()
    }
}

impl SetActionRewindCoordinator for UserComputationData {
    fn set_action_rewind_coordinator(&mut self, coordinator: Arc<ActionRewindCoordinator>) {
        self.data.set(coordinator);
    }
}

impl HasActionRewindCoordinator for DiceComputations<'_> {
    fn get_action_rewind_coordinator(&self) -> Option<Arc<ActionRewindCoordinator>> {
        self.per_transaction_data().get_action_rewind_coordinator()
    }
}

#[cfg(test)]
mod tests {
    use buck2_artifact::actions::key::ActionIndex;
    use buck2_artifact::actions::key::ActionKey;
    use buck2_core::configuration::data::ConfigurationData;
    use buck2_core::deferred::base_deferred_key::BaseDeferredKey;
    use buck2_core::deferred::key::DeferredHolderKey;
    use buck2_core::target::label::label::TargetLabel;

    use super::*;

    fn make_test_action_key(name: &str, id: u32) -> ActionKey {
        let label = TargetLabel::testing_parse(&format!("cell//pkg:{}", name))
            .configure(ConfigurationData::testing_new());
        let holder = DeferredHolderKey::Base(BaseDeferredKey::TargetLabel(label));
        ActionKey::new(holder, ActionIndex::new(id))
    }

    #[test]
    fn test_rewind_limits_and_counts() {
        let coordinator = ActionRewindCoordinator::new();
        let key = make_test_action_key("foo", 0);

        assert_eq!(coordinator.get_rewind_count(&key), 0);
        assert_eq!(coordinator.get_retry_count(&key), 0);
        assert!(coordinator.can_rewind(&key, 3));
        assert!(coordinator.can_retry(&key, 3));

        assert_eq!(coordinator.record_rewind(&key), 1);
        assert_eq!(coordinator.get_rewind_count(&key), 1);
        assert!(coordinator.can_rewind(&key, 3));

        assert_eq!(coordinator.record_rewind(&key), 2);
        assert_eq!(coordinator.get_rewind_count(&key), 2);
        assert!(coordinator.can_rewind(&key, 3));

        assert_eq!(coordinator.record_rewind(&key), 3);
        assert_eq!(coordinator.get_rewind_count(&key), 3);
        assert!(!coordinator.can_rewind(&key, 3));

        // Test retry counts separately
        assert_eq!(coordinator.record_retry(&key), 1);
        assert_eq!(coordinator.get_retry_count(&key), 1);
        assert!(coordinator.can_retry(&key, 3));

        // Test reset
        coordinator.reset();
        assert_eq!(coordinator.get_rewind_count(&key), 0);
        assert_eq!(coordinator.get_retry_count(&key), 0);
        assert!(coordinator.can_rewind(&key, 3));
        assert!(coordinator.can_retry(&key, 3));
    }

    #[test]
    fn test_rewinding_status_tracking() {
        let coordinator = ActionRewindCoordinator::new();
        let key = make_test_action_key("bar", 0);

        assert!(!coordinator.is_action_rewinding(&key));
        coordinator.mark_action_rewinding(&key);
        assert!(coordinator.is_action_rewinding(&key));
        coordinator.unmark_action_rewinding(&key);
        assert!(!coordinator.is_action_rewinding(&key));
    }
}
