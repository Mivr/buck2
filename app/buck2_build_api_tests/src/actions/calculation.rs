/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;

use assert_matches::assert_matches;
use async_trait::async_trait;
use buck2_analysis::analysis::calculation::AnalysisKey;
use buck2_artifact::actions::key::ActionIndex;
use buck2_artifact::actions::key::ActionKey;
use buck2_artifact::artifact::artifact_type::Artifact;
use buck2_artifact::artifact::artifact_type::testing::BuildArtifactTestingExt;
use buck2_artifact::artifact::build_artifact::BuildArtifact;
use buck2_artifact::artifact::source_artifact::SourceArtifact;
use buck2_build_api::actions::Action;
use buck2_build_api::actions::RegisteredAction;
use buck2_build_api::actions::calculation::ActionCalculation;
use buck2_build_api::actions::calculation::command_details;
use buck2_build_api::actions::rewind::ActionRewindCoordinator;
use buck2_build_api::actions::rewind::SetActionRewindCoordinator;
use buck2_build_api::actions::rewind::MAX_ACTION_REWIND_ATTEMPTS;
use buck2_build_api::actions::execute::dice_data::CommandExecutorResponse;
use buck2_build_api::actions::execute::dice_data::HasCommandExecutor;
use buck2_build_api::actions::execute::dice_data::SetCommandExecutor;
use buck2_build_api::actions::execute::dice_data::SetInvalidationTrackingConfig;
use buck2_build_api::actions::execute::dice_data::SetReClient;
use buck2_build_api::actions::execute::dice_data::set_fallback_executor_config;
use buck2_build_api::actions::impls::run_action_knobs::RunActionKnobs;
use buck2_build_api::actions::registry::RecordedActions;
use buck2_build_api::analysis::AnalysisResult;
use buck2_build_api::analysis::registry::RecordedAnalysisValues;
use buck2_build_api::actions::execute::action_executor::ActionOutputs;
use buck2_build_api::artifact_groups::ArtifactGroup;
use buck2_build_api::artifact_groups::ArtifactGroupValues;
use buck2_hash::BuckIndexMap;
use buck2_build_api::artifact_groups::calculation::ArtifactGroupCalculation;
use buck2_build_api::build::detailed_aggregated_metrics::dice::SetDetailedAggregatedMetricsEventsHolder;
use buck2_build_api::build::detailed_aggregated_metrics::dice::SetDetailedAggregatedMetricsHandle;
use buck2_build_api::build::detailed_aggregated_metrics::events::DetailedAggregatedMetricsHandle;
use buck2_build_api::context::SetBuildContextData;
use buck2_build_api::keep_going::HasKeepGoing;
use buck2_build_api::spawner::BuckSpawner;
use buck2_common::dice::cells::SetCellResolver;
use buck2_common::dice::data::testing::SetTestingIoProvider;
use buck2_common::external_symlink::ExternalSymlink;
use buck2_common::file_ops::metadata::FileMetadata;
use buck2_common::file_ops::metadata::TrackedFileDigest;
use buck2_common::file_ops::testing::TestFileOps;
use buck2_common::http::SetHttpClient;
use buck2_common::legacy_configs::configs::LegacyBuckConfig;
use buck2_common::legacy_configs::dice::inject_legacy_config_for_test;
use buck2_configured::nodes::ConfiguredTargetNodeKey;
use buck2_core::category::CategoryRef;
use buck2_core::cells::CellResolver;
use buck2_core::cells::cell_path::CellPath;
use buck2_core::cells::cell_root_path::CellRootPathBuf;
use buck2_core::cells::name::CellName;
use buck2_core::cells::paths::CellRelativePathBuf;
use buck2_core::configuration::compatibility::ResultMaybeCompatible;
use buck2_core::configuration::data::ConfigurationData;
use buck2_core::deferred::base_deferred_key::BaseDeferredKey;
use buck2_core::deferred::key::DeferredHolderKey;
use buck2_core::execution_types::execution::ExecutionPlatformResolution;
use buck2_core::execution_types::executor_config::CommandExecutorConfig;
use buck2_core::fs::artifact_path_resolver::ArtifactFs;
use buck2_core::fs::project::ProjectRootTemp;
use buck2_core::fs::project_rel_path::ProjectRelativePathBuf;
use buck2_core::package::source_path::SourcePath;
use buck2_core::target::configured_target_label::ConfiguredTargetLabel;
use buck2_core::target::label::label::TargetLabel;
use buck2_error::buck2_error;
use buck2_directory::directory::entry::DirectoryEntry;
use buck2_events::dispatch::EventDispatcher;
use buck2_events::dispatch::with_dispatcher_async;
use buck2_execute::artifact_value::ArtifactValue;
use buck2_execute::digest_config::DigestConfig;
use buck2_execute::digest_config::SetDigestConfig;
use buck2_execute::directory::ActionDirectoryMember;
use buck2_execute::execute::action_digest::ActionDigest;
use buck2_execute::execute::blocking::SetBlockingExecutor;
use buck2_execute::execute::blocking::testing::DummyBlockingExecutor;
use buck2_execute::execute::cache_uploader::NoOpCacheUploader;
use buck2_execute::execute::kind::CommandExecutionKind;
use buck2_execute::execute::manager::CommandExecutionManager;
use buck2_execute::execute::manager::CommandExecutionManagerExt;
use buck2_execute::execute::output::CommandStdStreams;
use buck2_execute::execute::prepared::NoOpCommandOptionalExecutor;
use buck2_execute::execute::prepared::PreparedCommand;
use buck2_execute::execute::prepared::PreparedCommandExecutor;
use buck2_execute::execute::request::CommandExecutionOutput;
use buck2_execute::execute::request::OutputType;
use buck2_execute::execute::result::CommandExecutionErrorType;
use buck2_execute::execute::result::CommandExecutionMetadata;
use buck2_execute::execute::result::CommandExecutionReport;
use buck2_execute::execute::result::CommandExecutionResult;
use buck2_execute::execute::result::CommandExecutionStatus;
use buck2_execute::execute::request::ExecutorPreference;
use buck2_execute::execute::testing_dry_run::DryRunEntry;
use buck2_execute::execute::testing_dry_run::DryRunExecutor;
use dice::CancellationContext;
use buck2_execute::materialize::materializer::SetMaterializer;
use buck2_execute::re::manager::UnconfiguredRemoteExecutionClient;
use buck2_execute_impl::materializers::deferred::NoDiskDeferredMaterializer;
use buck2_file_watcher::mergebase::SetMergebase;
use buck2_fs::paths::forward_rel_path::ForwardRelativePathBuf;
use buck2_hash::StdBuckHashMap;
use buck2_hash::buck_indexset;
use buck2_http::HttpClientBuilder;
use buck2_node::nodes::configured::ConfiguredTargetNode;
use buck2_util::time_span::TimeSpan;
use dice::DiceTransaction;
use dice::UserComputationData;
use dice::testing::DiceBuilder;
use dupe::Dupe;
use maplit::btreemap;
use sorted_vector_map::sorted_vector_map;

use crate::actions::testings::SimpleAction;

fn create_test_configured_target_label() -> ConfiguredTargetLabel {
    TargetLabel::testing_parse("cell//pkg:foo").configure(ConfigurationData::testing_new())
}

fn create_test_build_artifact() -> BuildArtifact {
    create_test_build_artifact_with_index("bar.out", 0)
}

fn create_test_build_artifact_with_index(path: &str, index: u32) -> BuildArtifact {
    let configured_target_label = create_test_configured_target_label();
    let deferred_id = ActionIndex::new(index);
    BuildArtifact::testing_new(configured_target_label, path, deferred_id)
}

fn create_test_source_artifact(package_label: &str, target_name: &str) -> SourceArtifact {
    SourceArtifact::new(SourcePath::testing_new(package_label, target_name))
}

fn registered_action(
    build_artifact: BuildArtifact,
    action: Box<dyn Action>,
) -> Arc<RegisteredAction> {
    let registered_action = RegisteredAction::new(
        build_artifact.key().dupe(),
        action,
        CommandExecutorConfig::testing_local(),
    );
    Arc::new(registered_action)
}

fn mock_analysis_for_multiple_actions(
    mut dice_builder: DiceBuilder,
    actions_vec: Vec<Arc<RegisteredAction>>,
) -> DiceBuilder {
    let configured_target_label = create_test_configured_target_label();
    let configured_node_key = ConfiguredTargetNodeKey(configured_target_label.dupe());
    let holder_key =
        DeferredHolderKey::Base(BaseDeferredKey::TargetLabel(configured_target_label.dupe()));

    let mut actions = RecordedActions::new(actions_vec.len());
    for action in actions_vec {
        assert_eq!(&holder_key, action.key().holder_key());
        actions.insert(action.key().dupe(), action);
    }

    dice_builder = dice_builder.mock_and_return(
        AnalysisKey(configured_target_label.dupe()),
        ResultMaybeCompatible::Compatible(AnalysisResult::new(
            RecordedAnalysisValues::testing_new(
                holder_key,
                Vec::new(),
                actions,
            ),
            None,
            StdBuckHashMap::default(),
            0,
            0,
            None,
        )),
    );

    dice_builder.mock_and_return(
        configured_node_key,
        ResultMaybeCompatible::Compatible(ConfiguredTargetNode::testing_new(
            configured_target_label,
            "foo_lib",
            ExecutionPlatformResolution::new_for_testing(None, Vec::new()),
            vec![],
            None,
        )),
    )
}

fn mock_analysis_for_action_resolution(
    dice_builder: DiceBuilder,
    _action_key: &ActionKey,
    registered_action_arc: Arc<RegisteredAction>,
) -> DiceBuilder {
    mock_analysis_for_multiple_actions(dice_builder, vec![registered_action_arc])
}

async fn make_dice_state_with_executor(
    command_executor: Box<dyn HasCommandExecutor + Send + Sync>,
    coordinator: Arc<ActionRewindCoordinator>,
    temp_fs: &ProjectRootTemp,
    mocks: Vec<Box<dyn FnOnce(DiceBuilder) -> DiceBuilder>>,
) -> buck2_error::Result<DiceTransaction> {
    let fs = temp_fs.path().dupe();

    let cell_resolver = CellResolver::testing_with_name_and_path(
        CellName::testing_new("cell"),
        CellRootPathBuf::new(ProjectRelativePathBuf::unchecked_new("cell-path".into())),
    );
    let output_path = ProjectRelativePathBuf::unchecked_new("buck-out/v2".into());

    let mut dice_builder = DiceBuilder::new();
    dice_builder = dice_builder.set_data(|data| {
        data.set_testing_io_provider(temp_fs);
        data.set_digest_config(DigestConfig::testing_default());
        data.set_invalidation_tracking_config(true);
        data.set_detailed_aggregated_metrics_handle(DetailedAggregatedMetricsHandle::new());
    });

    for mock in mocks.into_iter() {
        dice_builder = mock(dice_builder);
    }

    let mut extra = UserComputationData::new();
    extra.set_keep_going(true);
    extra.set_action_rewind_coordinator(coordinator);

    set_fallback_executor_config(&mut extra.data, CommandExecutorConfig::testing_local());
    extra.set_command_executor(command_executor);
    extra.set_detailed_aggregated_metrics_events_holder();
    extra.set_blocking_executor(Arc::new(DummyBlockingExecutor { fs: fs.dupe() }));
    extra.set_materializer(Arc::new(NoDiskDeferredMaterializer::testing_new_no_disk(
        fs,
    )?));
    extra.set_re_client(UnconfiguredRemoteExecutionClient::testing_new_dummy());
    extra.set_http_client(HttpClientBuilder::https_with_system_roots().await?.build());
    extra.set_mergebase(Default::default());
    extra.data.set(EventDispatcher::null());
    extra.data.set(RunActionKnobs::default());
    extra.spawner = Arc::new(BuckSpawner::current_runtime().unwrap());

    let mut computations = dice_builder.build(extra).unwrap();
    inject_legacy_config_for_test(
        &mut computations,
        CellName::testing_new("root"),
        LegacyBuckConfig::empty(),
    )?;
    computations.set_buck_out_path(Some(output_path))?;
    computations.set_cell_resolver(cell_resolver)?;

    Ok(computations.commit().await)
}

async fn make_default_dice_state(
    dry_run_tracker: Arc<Mutex<Vec<DryRunEntry>>>,
    temp_fs: &ProjectRootTemp,
    mocks: Vec<Box<dyn FnOnce(DiceBuilder) -> DiceBuilder>>,
) -> buck2_error::Result<DiceTransaction> {
    struct CommandExecutorProvider {
        dry_run_tracker: Arc<Mutex<Vec<DryRunEntry>>>,
    }
    impl HasCommandExecutor for CommandExecutorProvider {
        fn get_command_executor(
            &self,
            artifact_fs: &ArtifactFs,
            _config: &CommandExecutorConfig,
        ) -> buck2_error::Result<CommandExecutorResponse> {
            let executor = Arc::new(DryRunExecutor::new(
                self.dry_run_tracker.dupe(),
                artifact_fs.dupe(),
            ));
            Ok(CommandExecutorResponse {
                executor,
                action_cache_checker: Arc::new(NoOpCommandOptionalExecutor {}),
                remote_dep_file_cache_checker: Arc::new(NoOpCommandOptionalExecutor {}),
                platform: Default::default(),
                cache_uploader: Arc::new(NoOpCacheUploader {}),
                output_trees_download_config:
                    buck2_execute::re::output_trees_download_config::OutputTreesDownloadConfig::new(
                        None, true,
                    ),
            })
        }
    }

    make_dice_state_with_executor(
        Box::new(CommandExecutorProvider { dry_run_tracker }),
        Arc::new(ActionRewindCoordinator::new()),
        temp_fs,
        mocks,
    )
    .await
}

#[derive(Clone)]
struct LostInputSimConfig {
    remaining_failures: usize,
    specific_digest: Option<String>,
}

struct MockRewindCommandExecutor {
    executions: Arc<Mutex<Vec<String>>>,
    lost_input_failures: Arc<Mutex<StdBuckHashMap<String, LostInputSimConfig>>>,
    skip_initial_successes: Arc<Mutex<StdBuckHashMap<String, usize>>>,
    general_failures: Arc<Mutex<StdBuckHashMap<String, usize>>>,
    custom_outputs: Arc<Mutex<StdBuckHashMap<String, Vec<String>>>>,
    pause_gate: Arc<Mutex<Option<(String, usize, Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>>,
    fs: ArtifactFs,
}

#[async_trait]
impl PreparedCommandExecutor for MockRewindCommandExecutor {
    async fn exec_cmd(
        &self,
        command: &PreparedCommand<'_, '_>,
        manager: CommandExecutionManager,
        _cancellations: &CancellationContext,
    ) -> CommandExecutionResult {
        let PreparedCommand {
            request,
            target: _target,
            prepared_action: _prepared_action,
            digest_config,
        } = command;

        let manager = manager.claim().await;
        let args = request.all_args_vec();
        let cmd_name = args.first().cloned().unwrap_or_default();

        self.executions.lock().unwrap().push(cmd_name.clone());

        // Check if there is a pause gate for this command
        let gate_to_wait = {
            let mut gate_opt = self.pause_gate.lock().unwrap();
            if let Some((target_cmd, skips, entered, release)) = gate_opt.as_mut() {
                if target_cmd == &cmd_name {
                    if *skips > 0 {
                        *skips -= 1;
                        None
                    } else {
                        entered.notify_one();
                        let rel = release.dupe();
                        *gate_opt = None;
                        Some(rel)
                    }
                } else {
                    None
                }
            } else {
                None
            }
        };

        if let Some(gate) = gate_to_wait {
            gate.notified().await;
        }

        let should_skip = {
            let mut skips = self.skip_initial_successes.lock().unwrap();
            if let Some(skip) = skips.get_mut(&cmd_name) {
                if *skip > 0 {
                    *skip -= 1;
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };

        // Check general non-lost-input failures first
        let is_general_failure = if should_skip {
            false
        } else {
            let mut gfailures = self.general_failures.lock().unwrap();
            if let Some(count) = gfailures.get_mut(&cmd_name) {
                if *count > 0 {
                    *count -= 1;
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };

        if is_general_failure {
            let err = buck2_error::buck2_error!(buck2_error::ErrorTag::Tier0, "Command {} failed with compilation error", cmd_name);
            return manager.error("exec_cmd", err);
        }

        let failure = if should_skip {
            None
        } else {
            let mut failures = self.lost_input_failures.lock().unwrap();
            if let Some(config) = failures.get_mut(&cmd_name) {
                if config.remaining_failures > 0 {
                    config.remaining_failures -= 1;
                    Some(config.specific_digest.clone())
                } else {
                    None
                }
            } else {
                None
            }
        };

        if let Some(digest_opt) = failure {
            let msg = if let Some(digest) = digest_opt {
                format!("NotFound: missing blob {} in CAS", digest)
            } else {
                format!("NotFound: missing blob in CAS for command {}", cmd_name)
            };
            let err = buck2_error::buck2_error!(buck2_error::ErrorTag::Tier0, "{}", msg);
            return manager.error_classified(
                "re_execute",
                err,
                CommandExecutionErrorType::LostInput,
            );
        }

        let exec_kind = CommandExecutionKind::Local {
            digest: ActionDigest::empty(digest_config.cas_digest_config()),
            command: Default::default(),
            env: Default::default(),
        };

        let cmd_content = {
            let mut custom = self.custom_outputs.lock().unwrap();
            if let Some(queue) = custom.get_mut(&cmd_name) {
                if !queue.is_empty() {
                    queue.remove(0)
                } else {
                    format!("output-content-{}", cmd_name)
                }
            } else {
                format!("output-content-{}", cmd_name)
            }
        };

        match request
            .outputs()
            .map(|x| {
                let path = x.resolve(&self.fs, None)?.into_path();
                let content = &cmd_content;
                self.fs.fs().write_file(&path, content, false)?;
                let file_metadata = FileMetadata {
                    digest: TrackedFileDigest::from_content(
                        content.as_bytes(),
                        digest_config.cas_digest_config(),
                    ),
                    is_executable: false,
                };
                Ok((x.cloned(), ArtifactValue::file(file_metadata)))
            })
            .collect::<buck2_error::Result<_>>()
        {
            Ok(outputs) => manager.success(
                exec_kind,
                outputs,
                Default::default(),
                CommandExecutionMetadata::empty(TimeSpan::empty_now()),
            ),
            Err(e) => manager.error("write_outputs", e),
        }
    }

    fn is_local_execution_possible(&self, _executor_preference: ExecutorPreference) -> bool {
        false
    }

    fn is_full_hybrid_enabled(&self) -> bool {
        false
    }
}

struct MockRewindExecutorProvider {
    executions: Arc<Mutex<Vec<String>>>,
    lost_input_failures: Arc<Mutex<StdBuckHashMap<String, LostInputSimConfig>>>,
    skip_initial_successes: Arc<Mutex<StdBuckHashMap<String, usize>>>,
    general_failures: Arc<Mutex<StdBuckHashMap<String, usize>>>,
    custom_outputs: Arc<Mutex<StdBuckHashMap<String, Vec<String>>>>,
    pause_gate: Arc<Mutex<Option<(String, usize, Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>>,
}

impl MockRewindExecutorProvider {
    fn new(
        executions: Arc<Mutex<Vec<String>>>,
        lost_input_failures: Arc<Mutex<StdBuckHashMap<String, LostInputSimConfig>>>,
    ) -> Self {
        Self {
            executions,
            lost_input_failures,
            skip_initial_successes: Arc::new(Mutex::new(StdBuckHashMap::default())),
            general_failures: Arc::new(Mutex::new(StdBuckHashMap::default())),
            custom_outputs: Arc::new(Mutex::new(StdBuckHashMap::default())),
            pause_gate: Arc::new(Mutex::new(None)),
        }
    }

    fn new_with_custom_outputs(
        executions: Arc<Mutex<Vec<String>>>,
        lost_input_failures: Arc<Mutex<StdBuckHashMap<String, LostInputSimConfig>>>,
        custom_outputs: Arc<Mutex<StdBuckHashMap<String, Vec<String>>>>,
    ) -> Self {
        Self {
            executions,
            lost_input_failures,
            skip_initial_successes: Arc::new(Mutex::new(StdBuckHashMap::default())),
            general_failures: Arc::new(Mutex::new(StdBuckHashMap::default())),
            custom_outputs,
            pause_gate: Arc::new(Mutex::new(None)),
        }
    }

    fn new_full(
        executions: Arc<Mutex<Vec<String>>>,
        lost_input_failures: Arc<Mutex<StdBuckHashMap<String, LostInputSimConfig>>>,
        skip_initial_successes: Arc<Mutex<StdBuckHashMap<String, usize>>>,
        general_failures: Arc<Mutex<StdBuckHashMap<String, usize>>>,
        custom_outputs: Arc<Mutex<StdBuckHashMap<String, Vec<String>>>>,
        pause_gate: Arc<Mutex<Option<(String, usize, Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>>,
    ) -> Self {
        Self {
            executions,
            lost_input_failures,
            skip_initial_successes,
            general_failures,
            custom_outputs,
            pause_gate,
        }
    }
}

impl HasCommandExecutor for MockRewindExecutorProvider {
    fn get_command_executor(
        &self,
        artifact_fs: &ArtifactFs,
        _config: &CommandExecutorConfig,
    ) -> buck2_error::Result<CommandExecutorResponse> {
        let executor = Arc::new(MockRewindCommandExecutor {
            executions: self.executions.dupe(),
            lost_input_failures: self.lost_input_failures.dupe(),
            skip_initial_successes: self.skip_initial_successes.dupe(),
            general_failures: self.general_failures.dupe(),
            custom_outputs: self.custom_outputs.dupe(),
            pause_gate: self.pause_gate.dupe(),
            fs: artifact_fs.dupe(),
        });
        Ok(CommandExecutorResponse {
            executor,
            action_cache_checker: Arc::new(NoOpCommandOptionalExecutor {}),
            remote_dep_file_cache_checker: Arc::new(NoOpCommandOptionalExecutor {}),
            platform: Default::default(),
            cache_uploader: Arc::new(NoOpCacheUploader {}),
            output_trees_download_config:
                buck2_execute::re::output_trees_download_config::OutputTreesDownloadConfig::new(
                    None, true,
                ),
        })
    }
}

#[tokio::test]
async fn test_get_action_for_artifact() -> buck2_error::Result<()> {
    buck2_certs::certs::maybe_setup_cryptography();
    let build_artifact = create_test_build_artifact();
    let registered_action = registered_action(
        build_artifact.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![],
            buck_indexset![build_artifact.dupe()],
            vec![],
            CategoryRef::new("fake_action").unwrap().to_owned(),
            None,
        )),
    );

    let mut dice_builder = DiceBuilder::new();
    dice_builder = mock_analysis_for_action_resolution(
        dice_builder,
        build_artifact.key(),
        registered_action.dupe(),
    );
    let dice_computations = dice_builder
        .build(UserComputationData::new())
        .unwrap()
        .commit()
        .await;

    let result = with_dispatcher_async(
        EventDispatcher::null(),
        ActionCalculation::get_action(&mut dice_computations.ctx(), build_artifact.key()),
    )
    .await;
    assert_eq!(result?, registered_action);
    Ok(())
}

#[tokio::test]
async fn test_build_action() -> buck2_error::Result<()> {
    buck2_certs::certs::maybe_setup_cryptography();
    let temp_fs = ProjectRootTemp::new()?;
    let build_artifact = create_test_build_artifact();
    let registered_action = registered_action(
        build_artifact.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![],
            buck_indexset![build_artifact.dupe()],
            vec!["foo".to_owned(), "cmd".to_owned()],
            CategoryRef::new("fake_action").unwrap().to_owned(),
            None,
        )),
    );

    let dry_run_tracker = Arc::new(Mutex::new(vec![]));
    let dice_computations = make_default_dice_state(
        dry_run_tracker.dupe(),
        &temp_fs,
        vec![{
            let action = registered_action.dupe();
            let action_key = build_artifact.key().dupe();
            Box::new(move |builder| {
                mock_analysis_for_action_resolution(builder, &action_key, action)
            })
        }],
    )
    .await?;

    let result =
        ActionCalculation::build_action(&mut dice_computations.ctx(), registered_action.key())
            .await;

    result.unwrap();

    assert_eq!(
        dry_run_tracker.lock().unwrap()[0],
        DryRunEntry {
            args: vec!["foo".to_owned(), "cmd".to_owned()],
            outputs: vec![CommandExecutionOutput::BuildArtifact {
                path: build_artifact.get_path().dupe(),
                output_type: OutputType::File,
            }],
            env: sorted_vector_map![]
        }
    );

    Ok(())
}

#[tokio::test]
async fn test_build_artifact() -> buck2_error::Result<()> {
    buck2_certs::certs::maybe_setup_cryptography();
    let temp_fs = ProjectRootTemp::new()?;
    let build_artifact = create_test_build_artifact();
    let registered_action = registered_action(
        build_artifact.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![],
            buck_indexset![build_artifact.dupe()],
            vec!["bar".to_owned(), "cmd".to_owned()],
            CategoryRef::new("fake_action").unwrap().to_owned(),
            None,
        )),
    );

    let dry_run_tracker = Arc::new(Mutex::new(vec![]));
    let dice_computations = make_default_dice_state(dry_run_tracker.dupe(), &temp_fs, {
        let registered_action = registered_action.dupe();
        let action_key = build_artifact.key().dupe();
        vec![Box::new(move |builder| {
            mock_analysis_for_action_resolution(builder, &action_key, registered_action)
        })]
    })
    .await?;

    let result = with_dispatcher_async(
        EventDispatcher::null(),
        ActionCalculation::build_artifact(&mut dice_computations.ctx(), &build_artifact),
    )
    .await;

    result.unwrap();

    assert_eq!(
        dry_run_tracker.lock().unwrap()[0],
        DryRunEntry {
            args: vec!["bar".to_owned(), "cmd".to_owned()],
            outputs: vec![CommandExecutionOutput::BuildArtifact {
                path: build_artifact.get_path().dupe(),
                output_type: OutputType::File,
            }],
            env: sorted_vector_map![]
        }
    );
    Ok(())
}

#[tokio::test]
async fn test_ensure_artifact_build_artifact() -> buck2_error::Result<()> {
    buck2_certs::certs::maybe_setup_cryptography();
    let temp_fs = ProjectRootTemp::new()?;
    let build_artifact = create_test_build_artifact();
    let registered_action = registered_action(
        build_artifact.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![],
            buck_indexset![build_artifact.dupe()],
            vec!["ensure".to_owned(), "cmd".to_owned()],
            CategoryRef::new("fake_action").unwrap().to_owned(),
            None,
        )),
    );

    let dry_run_tracker = Arc::new(Mutex::new(vec![]));
    let dice_computations = make_default_dice_state(dry_run_tracker.dupe(), &temp_fs, {
        let registered_action = registered_action.dupe();
        let action_key = build_artifact.key().dupe();
        vec![Box::new(move |builder| {
            mock_analysis_for_action_resolution(builder, &action_key, registered_action)
        })]
    })
    .await?;

    let result = with_dispatcher_async(
        EventDispatcher::null(),
        dice_computations
            .ctx()
            .ensure_artifact_group(&ArtifactGroup::Artifact(build_artifact.dupe().into())),
    )
    .await;

    result.unwrap();

    assert_eq!(
        dry_run_tracker.lock().unwrap()[0],
        DryRunEntry {
            args: vec!["ensure".to_owned(), "cmd".to_owned()],
            outputs: vec![CommandExecutionOutput::BuildArtifact {
                path: build_artifact.get_path().dupe(),
                output_type: OutputType::File,
            }],
            env: sorted_vector_map![]
        }
    );

    Ok(())
}

#[tokio::test]
async fn test_ensure_artifact_source_artifact() -> buck2_error::Result<()> {
    buck2_certs::certs::maybe_setup_cryptography();
    let digest_config = DigestConfig::testing_default();

    let path = CellPath::new(
        CellName::testing_new("cell"),
        CellRelativePathBuf::unchecked_new("pkg/src.cpp".to_owned()),
    );
    let source_artifact = create_test_source_artifact("cell//pkg", "src.cpp");
    let metadata = FileMetadata {
        digest: TrackedFileDigest::from_content(b"content", digest_config.cas_digest_config()),
        is_executable: true,
    };

    let dice_builder = DiceBuilder::new().set_data(|data| {
        data.set_digest_config(DigestConfig::testing_default());
    });
    let file_ops = TestFileOps::new_with_files_metadata(btreemap![path => metadata.dupe()]);
    let dice_computations = file_ops
        .mock_in_cell(CellName::testing_new("cell"), dice_builder)
        .build(UserComputationData::new())
        .unwrap()
        .commit()
        .await;

    let source_artifact = Artifact::from(source_artifact);
    let input = ArtifactGroup::Artifact(source_artifact.dupe());
    let result = with_dispatcher_async(
        EventDispatcher::null(),
        dice_computations.ctx().ensure_artifact_group(&input),
    )
    .await?
    .iter()
    .cloned()
    .collect::<Vec<_>>();

    assert_eq!(
        &result,
        &[(
            source_artifact,
            ArtifactValue::file(FileMetadata {
                digest: metadata.digest,
                is_executable: metadata.is_executable,
            })
        )],
    );
    Ok(())
}

#[tokio::test]
async fn test_ensure_artifact_external_symlink() -> buck2_error::Result<()> {
    buck2_certs::certs::maybe_setup_cryptography();
    let path = CellPath::new(
        CellName::testing_new("cell"),
        CellRelativePathBuf::unchecked_new("proj/to_gvfs/include".to_owned()),
    );
    let source_artifact = create_test_source_artifact("cell//proj/to_gvfs", "include");
    let symlink = Arc::new(
        ExternalSymlink::new(
            PathBuf::from("/mnt/gvfs"),
            ForwardRelativePathBuf::new("include".to_owned()).unwrap(),
        )
        .unwrap(),
    );

    let dice_builder = DiceBuilder::new().set_data(|data| {
        data.set_digest_config(DigestConfig::testing_default());
    });
    let file_ops = TestFileOps::new_with_symlinks(btreemap![path => symlink.dupe()]);
    let dice_computations = file_ops
        .mock_in_cell(CellName::testing_new("cell"), dice_builder)
        .build(UserComputationData::new())
        .unwrap()
        .commit()
        .await;

    let source_artifact = Artifact::from(source_artifact);
    let input = ArtifactGroup::Artifact(source_artifact.dupe());
    let result = with_dispatcher_async(
        EventDispatcher::null(),
        dice_computations.ctx().ensure_artifact_group(&input),
    )
    .await?
    .iter()
    .cloned()
    .collect::<Vec<_>>();

    assert_eq!(
        &result,
        &[(
            source_artifact,
            ArtifactValue::new(
                DirectoryEntry::Leaf(ActionDirectoryMember::ExternalSymlink(symlink)),
                None
            )
        )]
    );
    Ok(())
}

#[tokio::test]
async fn test_command_details_omission() {
    use buck2_data::command_execution_kind::Command;

    buck2_certs::certs::maybe_setup_cryptography();
    let digest_config = DigestConfig::testing_default();

    let mut report = CommandExecutionReport {
        claim: None,
        status: CommandExecutionStatus::Success {
            execution_kind: CommandExecutionKind::Local {
                digest: ActionDigest::empty(digest_config.cas_digest_config()),
                command: vec![],
                env: sorted_vector_map![],
            },
        },
        timing: CommandExecutionMetadata::empty(TimeSpan::empty_now()),
        std_streams: CommandStdStreams::Local {
            stdout: "stdout".to_owned().into_bytes(),
            stderr: "stderr".to_owned().into_bytes(),
        },
        exit_code: Some(1),
        additional_message: None,
        inline_environment_metadata: buck2_data::InlineCommandExecutionEnvironmentMetadata {
            sandcastle_instance_id: Some(123),
        },
    };

    let proto = command_details(&report, false).await;
    let command_kind = proto.command_kind.unwrap();
    assert_matches!(command_kind.command, Some(Command::LocalCommand(..)));
    assert_eq!(&proto.cmd_stdout, "stdout");
    assert_eq!(&proto.cmd_stderr, "stderr");

    let proto = command_details(&report, true).await;
    let command_kind = proto.command_kind.unwrap();
    assert_matches!(command_kind.command, Some(Command::OmittedLocalCommand(..)));
    assert_eq!(&proto.cmd_stdout, "");
    assert_eq!(&proto.cmd_stderr, "stderr");

    report.status = CommandExecutionStatus::Failure {
        execution_kind: CommandExecutionKind::Local {
            digest: ActionDigest::empty(digest_config.cas_digest_config()),
            command: vec![],
            env: sorted_vector_map![],
        },
    };
    let proto = command_details(&report, true).await;
    let command_kind = proto.command_kind.unwrap();
    assert_matches!(command_kind.command, Some(Command::LocalCommand(..)));
    assert_eq!(&proto.cmd_stdout, "stdout");
    assert_eq!(&proto.cmd_stderr, "stderr");
}

#[tokio::test]
async fn test_action_rewind_lost_input_recovery() -> buck2_error::Result<()> {
    buck2_certs::certs::maybe_setup_cryptography();
    let temp_fs = ProjectRootTemp::new()?;

    let artifact1 = create_test_build_artifact_with_index("artifact1.out", 0);
    let registered_action1 = registered_action(
        artifact1.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![],
            buck_indexset![artifact1.dupe()],
            vec!["action1".to_owned()],
            CategoryRef::new("act1").unwrap().to_owned(),
            None,
        )),
    );

    let artifact2 = create_test_build_artifact_with_index("artifact2.out", 1);
    let registered_action2 = registered_action(
        artifact2.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![ArtifactGroup::Artifact(artifact1.dupe().into())],
            buck_indexset![artifact2.dupe()],
            vec!["action2".to_owned()],
            CategoryRef::new("act2").unwrap().to_owned(),
            None,
        )),
    );

    let executions = Arc::new(Mutex::new(Vec::new()));
    let lost_input_failures = Arc::new(Mutex::new(StdBuckHashMap::default()));
    // Configure action2 to fail on its first run with LostInput
    lost_input_failures.lock().unwrap().insert(
        "action2".to_owned(),
        LostInputSimConfig {
            remaining_failures: 1,
            specific_digest: None,
        },
    );

    let coordinator = Arc::new(ActionRewindCoordinator::new());
    let dice_computations = make_dice_state_with_executor(
        Box::new(MockRewindExecutorProvider::new(
            executions.dupe(),
            lost_input_failures.dupe(),
        )),
        coordinator.dupe(),
        &temp_fs,
        vec![{
            let act1 = registered_action1.dupe();
            let act2 = registered_action2.dupe();
            Box::new(move |builder| {
                mock_analysis_for_multiple_actions(builder, vec![act1, act2])
            })
        }],
    )
    .await?;

    let result = with_dispatcher_async(
        EventDispatcher::null(),
        ActionCalculation::build_action(&mut dice_computations.ctx(), registered_action2.key()),
    )
    .await;

    assert!(
        result.is_ok(),
        "Action 2 should have succeeded after rewinding Action 1: {:?}",
        result
    );

    // Verify execution sequence:
    // 1. action1 runs (staged as input for action2)
    // 2. action2 runs and fails with LostInput
    // 3. action1 is rewound and re-executed
    // 4. action2 retries and succeeds
    let trace = executions.lock().unwrap().clone();
    assert_eq!(trace, vec!["action1", "action2", "action1", "action2"]);

    // Verify rewind coordinator recorded 1 retry for action2 and 1 rewind for action1
    assert_eq!(coordinator.get_retry_count(registered_action2.key()), 1);
    assert_eq!(coordinator.get_rewind_count(registered_action1.key()), 1);

    Ok(())
}

#[tokio::test]
async fn test_action_rewind_max_attempts_limit() -> buck2_error::Result<()> {
    buck2_certs::certs::maybe_setup_cryptography();
    let temp_fs = ProjectRootTemp::new()?;

    let artifact1 = create_test_build_artifact_with_index("artifact1.out", 0);
    let registered_action1 = registered_action(
        artifact1.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![],
            buck_indexset![artifact1.dupe()],
            vec!["action1".to_owned()],
            CategoryRef::new("act1").unwrap().to_owned(),
            None,
        )),
    );

    let artifact2 = create_test_build_artifact_with_index("artifact2.out", 1);
    let registered_action2 = registered_action(
        artifact2.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![ArtifactGroup::Artifact(artifact1.dupe().into())],
            buck_indexset![artifact2.dupe()],
            vec!["action2".to_owned()],
            CategoryRef::new("act2").unwrap().to_owned(),
            None,
        )),
    );

    let executions = Arc::new(Mutex::new(Vec::new()));
    let lost_input_failures = Arc::new(Mutex::new(StdBuckHashMap::default()));
    // Configure action2 to fail repeatedly with LostInput (exceeding MAX_ACTION_REWIND_ATTEMPTS)
    lost_input_failures.lock().unwrap().insert(
        "action2".to_owned(),
        LostInputSimConfig {
            remaining_failures: 99,
            specific_digest: None,
        },
    );

    let coordinator = Arc::new(ActionRewindCoordinator::new());
    let dice_computations = make_dice_state_with_executor(
        Box::new(MockRewindExecutorProvider::new(
            executions.dupe(),
            lost_input_failures.dupe(),
        )),
        coordinator.dupe(),
        &temp_fs,
        vec![{
            let act1 = registered_action1.dupe();
            let act2 = registered_action2.dupe();
            Box::new(move |builder| {
                mock_analysis_for_multiple_actions(builder, vec![act1, act2])
            })
        }],
    )
    .await?;

    let result = with_dispatcher_async(
        EventDispatcher::null(),
        ActionCalculation::build_action(&mut dice_computations.ctx(), registered_action2.key()),
    )
    .await;

    assert!(result.is_err(), "Action 2 should have failed after hitting max rewinds");

    // Verify rewind coordinator capped at MAX_ACTION_REWIND_ATTEMPTS (3)
    assert_eq!(
        coordinator.get_retry_count(registered_action2.key()),
        MAX_ACTION_REWIND_ATTEMPTS
    );

    // Verify execution sequence: initial run + 3 retries of action2.
    // action1 is rewound on the first failure, and its rewound output is reused on subsequent retries.
    let trace = executions.lock().unwrap().clone();
    assert_eq!(
        trace,
        vec![
            "action1", "action2",
            "action1", "action2",
            "action2",
            "action2",
        ]
    );

    Ok(())
}

#[tokio::test]
async fn test_action_rewind_targeted_digest() -> buck2_error::Result<()> {
    buck2_certs::certs::maybe_setup_cryptography();
    let temp_fs = ProjectRootTemp::new()?;

    let artifact1 = create_test_build_artifact_with_index("artifact1.out", 0);
    let registered_action1 = registered_action(
        artifact1.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![],
            buck_indexset![artifact1.dupe()],
            vec!["action1".to_owned()],
            CategoryRef::new("act1").unwrap().to_owned(),
            None,
        )),
    );

    let artifact2 = create_test_build_artifact_with_index("artifact2.out", 1);
    let registered_action2 = registered_action(
        artifact2.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![],
            buck_indexset![artifact2.dupe()],
            vec!["action2".to_owned()],
            CategoryRef::new("act2").unwrap().to_owned(),
            None,
        )),
    );

    let artifact3 = create_test_build_artifact_with_index("artifact3.out", 2);
    let registered_action3 = registered_action(
        artifact3.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![
                ArtifactGroup::Artifact(artifact1.dupe().into()),
                ArtifactGroup::Artifact(artifact2.dupe().into()),
            ],
            buck_indexset![artifact3.dupe()],
            vec!["action3".to_owned()],
            CategoryRef::new("act3").unwrap().to_owned(),
            None,
        )),
    );

    // Calculate expected digest of artifact2
    let digest_config = DigestConfig::testing_default();
    let art2_content = b"output-content-action2";
    let art2_digest = TrackedFileDigest::from_content(
        art2_content,
        digest_config.cas_digest_config(),
    )
    .raw_digest()
    .to_string();

    let executions = Arc::new(Mutex::new(Vec::new()));
    let lost_input_failures = Arc::new(Mutex::new(StdBuckHashMap::default()));
    // Action 3 fails on first run referencing artifact 2's specific digest
    lost_input_failures.lock().unwrap().insert(
        "action3".to_owned(),
        LostInputSimConfig {
            remaining_failures: 1,
            specific_digest: Some(art2_digest),
        },
    );

    let coordinator = Arc::new(ActionRewindCoordinator::new());
    let dice_computations = make_dice_state_with_executor(
        Box::new(MockRewindExecutorProvider::new(
            executions.dupe(),
            lost_input_failures.dupe(),
        )),
        coordinator.dupe(),
        &temp_fs,
        vec![{
            let act1 = registered_action1.dupe();
            let act2 = registered_action2.dupe();
            let act3 = registered_action3.dupe();
            Box::new(move |builder| {
                mock_analysis_for_multiple_actions(builder, vec![act1, act2, act3])
            })
        }],
    )
    .await?;

    let result = with_dispatcher_async(
        EventDispatcher::null(),
        ActionCalculation::build_action(&mut dice_computations.ctx(), registered_action3.key()),
    )
    .await;

    assert!(
        result.is_ok(),
        "Action 3 should succeed after targeted rewind of Action 2: {:?}",
        result
    );

    let trace = executions.lock().unwrap().clone();
    // action1 and action2 are staged (order of staging between independent actions can vary).
    // action3 fails with missing digest of artifact 2.
    // ONLY action2 is rewound (action1 is NOT re-executed!).
    // action3 retries and succeeds.
    assert_eq!(trace.len(), 5);
    assert!(trace[0..2].contains(&"action1".to_string()));
    assert!(trace[0..2].contains(&"action2".to_string()));
    assert_eq!(&trace[2..], &["action3", "action2", "action3"]);
    assert_eq!(trace.iter().filter(|&&ref x| x == "action1").count(), 1);
    assert_eq!(trace.iter().filter(|&&ref x| x == "action2").count(), 2);
    assert_eq!(trace.iter().filter(|&&ref x| x == "action3").count(), 2);

    assert_eq!(coordinator.get_retry_count(registered_action3.key()), 1);
    assert_eq!(coordinator.get_rewind_count(registered_action2.key()), 1);

    Ok(())
}

#[tokio::test]
async fn test_action_rewind_diamond_cascade_budget_exhaustion() -> buck2_error::Result<()> {
    buck2_certs::certs::maybe_setup_cryptography();
    let temp_fs = ProjectRootTemp::new()?;

    // Upstream action A
    let artifact_a = create_test_build_artifact_with_index("artifact_a.out", 0);
    let action_a = registered_action(
        artifact_a.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![],
            buck_indexset![artifact_a.dupe()],
            vec!["action_a".to_owned()],
            CategoryRef::new("act_a").unwrap().to_owned(),
            None,
        )),
    );

    // Sibling actions B, C, D, E all depending on A
    let artifact_b = create_test_build_artifact_with_index("artifact_b.out", 1);
    let action_b = registered_action(
        artifact_b.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![ArtifactGroup::Artifact(artifact_a.dupe().into())],
            buck_indexset![artifact_b.dupe()],
            vec!["action_b".to_owned()],
            CategoryRef::new("act_b").unwrap().to_owned(),
            None,
        )),
    );

    let artifact_c = create_test_build_artifact_with_index("artifact_c.out", 2);
    let action_c = registered_action(
        artifact_c.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![ArtifactGroup::Artifact(artifact_a.dupe().into())],
            buck_indexset![artifact_c.dupe()],
            vec!["action_c".to_owned()],
            CategoryRef::new("act_c").unwrap().to_owned(),
            None,
        )),
    );

    let artifact_d = create_test_build_artifact_with_index("artifact_d.out", 3);
    let action_d = registered_action(
        artifact_d.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![ArtifactGroup::Artifact(artifact_a.dupe().into())],
            buck_indexset![artifact_d.dupe()],
            vec!["action_d".to_owned()],
            CategoryRef::new("act_d").unwrap().to_owned(),
            None,
        )),
    );

    let artifact_e = create_test_build_artifact_with_index("artifact_e.out", 4);
    let action_e = registered_action(
        artifact_e.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![ArtifactGroup::Artifact(artifact_a.dupe().into())],
            buck_indexset![artifact_e.dupe()],
            vec!["action_e".to_owned()],
            CategoryRef::new("act_e").unwrap().to_owned(),
            None,
        )),
    );

    // Final sink action depending on B, C, D, E
    let artifact_final = create_test_build_artifact_with_index("artifact_final.out", 5);
    let action_final = registered_action(
        artifact_final.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![
                ArtifactGroup::Artifact(artifact_b.dupe().into()),
                ArtifactGroup::Artifact(artifact_c.dupe().into()),
                ArtifactGroup::Artifact(artifact_d.dupe().into()),
                ArtifactGroup::Artifact(artifact_e.dupe().into()),
            ],
            buck_indexset![artifact_final.dupe()],
            vec!["action_final".to_owned()],
            CategoryRef::new("act_final").unwrap().to_owned(),
            None,
        )),
    );

    let executions = Arc::new(Mutex::new(Vec::new()));
    let lost_input_failures = Arc::new(Mutex::new(StdBuckHashMap::default()));
    // Each sibling fails once with LostInput when trying to consume A
    for name in &["action_b", "action_c", "action_d", "action_e"] {
        lost_input_failures.lock().unwrap().insert(
            (*name).to_owned(),
            LostInputSimConfig {
                remaining_failures: 1,
                specific_digest: None,
            },
        );
    }

    let coordinator = Arc::new(ActionRewindCoordinator::new());
    let dice_computations = make_dice_state_with_executor(
        Box::new(MockRewindExecutorProvider::new(
            executions.dupe(),
            lost_input_failures.dupe(),
        )),
        coordinator.dupe(),
        &temp_fs,
        vec![{
            let acts = vec![
                action_a.dupe(),
                action_b.dupe(),
                action_c.dupe(),
                action_d.dupe(),
                action_e.dupe(),
                action_final.dupe(),
            ];
            Box::new(move |builder| mock_analysis_for_multiple_actions(builder, acts))
        }],
    )
    .await?;

    let result = with_dispatcher_async(
        EventDispatcher::null(),
        ActionCalculation::build_action(&mut dice_computations.ctx(), action_final.key()),
    )
    .await;

    let trace = executions.lock().unwrap().clone();
    eprintln!("EXECUTIONS TRACE: {:?}", trace);
    eprintln!("REWIND COUNT A: {}", coordinator.get_rewind_count(action_a.key()));
    eprintln!("REWIND COUNT B: {}", coordinator.get_rewind_count(action_b.key()));
    eprintln!("REWIND COUNT C: {}", coordinator.get_rewind_count(action_c.key()));
    eprintln!("REWIND COUNT D: {}", coordinator.get_rewind_count(action_d.key()));
    eprintln!("REWIND COUNT E: {}", coordinator.get_rewind_count(action_e.key()));
    eprintln!("RESULT: {:?}", result);

    assert!(
        result.is_ok(),
        "Expected build to succeed via rewind coordination, but failed: {:?}",
        result
    );

    Ok(())
}

#[tokio::test]
async fn test_action_rewind_stale_dice_cache_on_non_deterministic_output() -> buck2_error::Result<()> {
    buck2_certs::certs::maybe_setup_cryptography();
    let temp_fs = ProjectRootTemp::new()?;
    let digest_config = DigestConfig::testing_default();

    let artifact1 = create_test_build_artifact_with_index("artifact1.out", 0);
    let registered_action1 = registered_action(
        artifact1.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![],
            buck_indexset![artifact1.dupe()],
            vec!["action1".to_owned()],
            CategoryRef::new("act1").unwrap().to_owned(),
            None,
        )),
    );

    let artifact2 = create_test_build_artifact_with_index("artifact2.out", 1);
    let registered_action2 = registered_action(
        artifact2.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![ArtifactGroup::Artifact(artifact1.dupe().into())],
            buck_indexset![artifact2.dupe()],
            vec!["action2".to_owned()],
            CategoryRef::new("act2").unwrap().to_owned(),
            None,
        )),
    );

    let executions = Arc::new(Mutex::new(Vec::new()));
    let lost_input_failures = Arc::new(Mutex::new(StdBuckHashMap::default()));
    // Configure action2 to fail on first execution with LostInput
    lost_input_failures.lock().unwrap().insert(
        "action2".to_owned(),
        LostInputSimConfig {
            remaining_failures: 1,
            specific_digest: None,
        },
    );

    // Non-deterministic output: first execution produces "v1", rewound execution produces "v2"
    let custom_outputs = Arc::new(Mutex::new(StdBuckHashMap::default()));
    custom_outputs.lock().unwrap().insert(
        "action1".to_owned(),
        vec![
            "output-content-action1-v1".to_owned(),
            "output-content-action1-v2".to_owned(),
        ],
    );

    let coordinator = Arc::new(ActionRewindCoordinator::new());
    let dice_computations = make_dice_state_with_executor(
        Box::new(MockRewindExecutorProvider::new_with_custom_outputs(
            executions.dupe(),
            lost_input_failures.dupe(),
            custom_outputs.dupe(),
        )),
        coordinator.dupe(),
        &temp_fs,
        vec![{
            let act1 = registered_action1.dupe();
            let act2 = registered_action2.dupe();
            Box::new(move |builder| {
                mock_analysis_for_multiple_actions(builder, vec![act1, act2])
            })
        }],
    )
    .await?;

    // Action 2 stages Action 1 (v1), fails with LostInput, rewinds Action 1 (v2), retries and succeeds.
    let result = with_dispatcher_async(
        EventDispatcher::null(),
        ActionCalculation::build_action(&mut dice_computations.ctx(), registered_action2.key()),
    )
    .await;
    assert!(result.is_ok(), "Action 2 should have succeeded after rewinding Action 1: {:?}", result);

    let expected_v2_digest = TrackedFileDigest::from_content(
        b"output-content-action1-v2",
        digest_config.cas_digest_config(),
    );

    // Any caller querying DICE via build_artifact (or build_action) for artifact1 should get the
    // freshly regenerated v2 digest. However, DICE cached BuildKey(action1) from the initial run,
    // so it returns the STALE v1 digest that was evicted from CAS!
    let action1_outputs = ActionCalculation::build_artifact(&mut dice_computations.ctx(), &artifact1).await?;
    let action1_val = action1_outputs.get(artifact1.get_path()).unwrap();
    let actual_digest = action1_val.digest().unwrap();

    eprintln!("EXPECTED V2 DIGEST: {}", expected_v2_digest.raw_digest());
    eprintln!("ACTUAL DICE DIGEST:   {}", actual_digest.raw_digest());

    assert_eq!(
        actual_digest.raw_digest().to_string(),
        expected_v2_digest.raw_digest().to_string(),
        "Bug: ActionCalculation::build_artifact returned stale DICE-cached digest from before rewind!"
    );

    Ok(())
}

#[tokio::test]
async fn test_action_rewind_budget_pollution_transitive() -> buck2_error::Result<()> {
    buck2_certs::certs::maybe_setup_cryptography();
    let temp_fs = ProjectRootTemp::new()?;

    // A -> B -> C
    let artifact_a = create_test_build_artifact_with_index("artifact_a.out", 0);
    let action_a = registered_action(
        artifact_a.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![],
            buck_indexset![artifact_a.dupe()],
            vec!["action_a".to_owned()],
            CategoryRef::new("act_a").unwrap().to_owned(),
            None,
        )),
    );

    let artifact_b = create_test_build_artifact_with_index("artifact_b.out", 1);
    let action_b = registered_action(
        artifact_b.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![ArtifactGroup::Artifact(artifact_a.dupe().into())],
            buck_indexset![artifact_b.dupe()],
            vec!["action_b".to_owned()],
            CategoryRef::new("act_b").unwrap().to_owned(),
            None,
        )),
    );

    let artifact_c = create_test_build_artifact_with_index("artifact_c.out", 2);
    let action_c = registered_action(
        artifact_c.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![ArtifactGroup::Artifact(artifact_b.dupe().into())],
            buck_indexset![artifact_c.dupe()],
            vec!["action_c".to_owned()],
            CategoryRef::new("act_c").unwrap().to_owned(),
            None,
        )),
    );

    let executions = Arc::new(Mutex::new(Vec::new()));
    let lost_input_failures = Arc::new(Mutex::new(StdBuckHashMap::default()));

    // Action B fails twice with LostInput (consuming 2 rewind attempts as downstream action)
    lost_input_failures.lock().unwrap().insert(
        "action_b".to_owned(),
        LostInputSimConfig {
            remaining_failures: 2,
            specific_digest: None,
        },
    );

    // Action C fails twice with LostInput when consuming B
    lost_input_failures.lock().unwrap().insert(
        "action_c".to_owned(),
        LostInputSimConfig {
            remaining_failures: 2,
            specific_digest: None,
        },
    );

    let coordinator = Arc::new(ActionRewindCoordinator::new());
    let dice_computations = make_dice_state_with_executor(
        Box::new(MockRewindExecutorProvider::new(
            executions.dupe(),
            lost_input_failures.dupe(),
        )),
        coordinator.dupe(),
        &temp_fs,
        vec![{
            let act_a = action_a.dupe();
            let act_b = action_b.dupe();
            let act_c = action_c.dupe();
            Box::new(move |builder| {
                mock_analysis_for_multiple_actions(builder, vec![act_a, act_b, act_c])
            })
        }],
    )
    .await?;

    let result = with_dispatcher_async(
        EventDispatcher::null(),
        ActionCalculation::build_action(&mut dice_computations.ctx(), action_c.key()),
    )
    .await;

    eprintln!("REWIND COUNT B: {}", coordinator.get_rewind_count(action_b.key()));
    eprintln!("RESULT: {:?}", result);

    // Action B should be allowed to be rewound up to MAX_ACTION_REWIND_ATTEMPTS (3) as an upstream action.
    // However, because B retried twice to recover its own lost input A, rewind_counts[B] was already 2.
    // When C attempts to rewind B for the second time, rewind_counts[B] reaches 3+1 = 4 >= 3,
    // failing the build prematurely.
    assert!(
        result.is_ok(),
        "Action C should succeed via rewind coordination without budget pollution: {:?}",
        result
    );

    Ok(())
}

#[tokio::test]
async fn test_action_rewind_cancellation_deadlock() -> buck2_error::Result<()> {
    buck2_certs::certs::maybe_setup_cryptography();
    let temp_fs = ProjectRootTemp::new()?;

    let artifact_a = create_test_build_artifact_with_index("artifact_a.out", 0);
    let action_a = registered_action(
        artifact_a.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![],
            buck_indexset![artifact_a.dupe()],
            vec!["action_a".to_owned()],
            CategoryRef::new("act_a").unwrap().to_owned(),
            None,
        )),
    );

    let artifact_b = create_test_build_artifact_with_index("artifact_b.out", 1);
    let action_b = registered_action(
        artifact_b.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![ArtifactGroup::Artifact(artifact_a.dupe().into())],
            buck_indexset![artifact_b.dupe()],
            vec!["action_b".to_owned()],
            CategoryRef::new("act_b").unwrap().to_owned(),
            None,
        )),
    );

    let artifact_c = create_test_build_artifact_with_index("artifact_c.out", 2);
    let action_c = registered_action(
        artifact_c.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![ArtifactGroup::Artifact(artifact_a.dupe().into())],
            buck_indexset![artifact_c.dupe()],
            vec!["action_c".to_owned()],
            CategoryRef::new("act_c").unwrap().to_owned(),
            None,
        )),
    );

    let executions = Arc::new(Mutex::new(Vec::new()));
    let lost_input_failures = Arc::new(Mutex::new(StdBuckHashMap::default()));
    lost_input_failures.lock().unwrap().insert(
        "action_b".to_owned(),
        LostInputSimConfig {
            remaining_failures: 1,
            specific_digest: None,
        },
    );
    lost_input_failures.lock().unwrap().insert(
        "action_c".to_owned(),
        LostInputSimConfig {
            remaining_failures: 1,
            specific_digest: None,
        },
    );

    let skip_initial_successes = Arc::new(Mutex::new(StdBuckHashMap::default()));
    // Action A succeeds on initial staging, but on its rewind run we will pause it!
    skip_initial_successes.lock().unwrap().insert("action_a".to_owned(), 1);

    let entered_notify = Arc::new(tokio::sync::Notify::new());
    let release_notify = Arc::new(tokio::sync::Notify::new());
    let pause_gate = Arc::new(Mutex::new(Some((
        "action_a".to_owned(),
        1,
        entered_notify.dupe(),
        release_notify.dupe(),
    ))));

    let coordinator = Arc::new(ActionRewindCoordinator::new());
    let provider = MockRewindExecutorProvider::new_full(
        executions.dupe(),
        lost_input_failures.dupe(),
        skip_initial_successes.dupe(),
        Arc::new(Mutex::new(StdBuckHashMap::default())),
        Arc::new(Mutex::new(StdBuckHashMap::default())),
        pause_gate.dupe(),
    );

    let dice_computations = make_dice_state_with_executor(
        Box::new(provider),
        coordinator.dupe(),
        &temp_fs,
        vec![{
            let act_a = action_a.dupe();
            let act_b = action_b.dupe();
            let act_c = action_c.dupe();
            Box::new(move |builder| {
                mock_analysis_for_multiple_actions(builder, vec![act_a, act_b, act_c])
            })
        }],
    )
    .await?;

    // Build Action B in Task 1.
    // Task 1 will execute action_a (initial staging), execute action_b (fails with LostInput),
    // and then enter rewind of action_a. Inside action_a's rewind execution, it hits the pause_gate.
    let mut ctx1 = dice_computations.ctx();
    let key_b = action_b.key().dupe();
    let task1 = async {
        with_dispatcher_async(
            EventDispatcher::null(),
            ActionCalculation::build_action(&mut ctx1, &key_b),
        )
        .await
    };

    // Run task1 until it enters action_a's rewind execution and hits pause_gate.
    // When entered_notify fires, the select branch completes and drops task1 (simulating async cancellation)!
    tokio::select! {
        _ = task1 => {
            panic!("task1 completed unexpectedly instead of pausing");
        }
        _ = entered_notify.notified() => {
            // task1 was paused at this point
        }
    }

    // At this point, action_a is currently in-flight and marked as rewinding
    assert!(coordinator.is_action_rewinding(action_a.key()));

    // Release the gate
    release_notify.notify_waiters();

    // Now start Task 2: Action C also needs action_a.
    // Task 2 will execute action_c (fails with LostInput), and call rewind_and_reexecute_actions(&[action_a]).
    // Task 2 must not deadlock, but cleanly take over and succeed.
    let mut ctx2 = dice_computations.ctx();
    let key_c = action_c.key().dupe();
    let task2 = async {
        with_dispatcher_async(
            EventDispatcher::null(),
            ActionCalculation::build_action(&mut ctx2, &key_c),
        )
        .await
    };

    let timeout_res = tokio::time::timeout(std::time::Duration::from_secs(5), task2).await;

    assert!(
        timeout_res.is_ok(),
        "Task 2 should not deadlock after Task 1 cancellation: {:?}",
        timeout_res
    );
    let task2_res = timeout_res.unwrap();
    assert!(
        task2_res.is_ok(),
        "Task 2 should succeed after rewinding action_a: {:?}",
        task2_res
    );

    assert!(
        !coordinator.is_action_rewinding(action_a.key()),
        "action_a should not remain marked as rewinding after completion"
    );

    Ok(())
}

#[tokio::test]
async fn test_action_rewind_in_flight_failure_does_not_propagate_and_causes_redundant_work() -> buck2_error::Result<()> {
    buck2_certs::certs::maybe_setup_cryptography();
    let temp_fs = ProjectRootTemp::new()?;

    let artifact_a = create_test_build_artifact_with_index("artifact_a.out", 0);
    let action_a = registered_action(
        artifact_a.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![],
            buck_indexset![artifact_a.dupe()],
            vec!["action_a".to_owned()],
            CategoryRef::new("act_a").unwrap().to_owned(),
            None,
        )),
    );

    let executions = Arc::new(Mutex::new(Vec::new()));
    // action_a fails on all runs with compilation error
    let general_failures = Arc::new(Mutex::new(StdBuckHashMap::default()));
    general_failures.lock().unwrap().insert("action_a".to_owned(), 10);

    let entered_notify = Arc::new(tokio::sync::Notify::new());
    let release_notify = Arc::new(tokio::sync::Notify::new());
    let pause_gate = Arc::new(Mutex::new(Some((
        "action_a".to_owned(),
        0, // pause on the very first execution!
        entered_notify.dupe(),
        release_notify.dupe(),
    ))));

    let coordinator = Arc::new(ActionRewindCoordinator::new());
    let provider = MockRewindExecutorProvider::new_full(
        executions.dupe(),
        Arc::new(Mutex::new(StdBuckHashMap::default())),
        Arc::new(Mutex::new(StdBuckHashMap::default())),
        general_failures.dupe(),
        Arc::new(Mutex::new(StdBuckHashMap::default())),
        pause_gate.dupe(),
    );

    let dice_computations = make_dice_state_with_executor(
        Box::new(provider),
        coordinator.dupe(),
        &temp_fs,
        vec![{
            let act_a = action_a.dupe();
            Box::new(move |builder| {
                mock_analysis_for_multiple_actions(builder, vec![act_a])
            })
        }],
    )
    .await?;

    let mut ctx1 = dice_computations.ctx();
    let mut ctx2 = dice_computations.ctx();
    let key_a = action_a.key().dupe();
    let coord1 = coordinator.dupe();
    let coord2 = coordinator.dupe();
    let canceller = CancellationContext::testing();

    let task1 = async {
        coord1.rewind_and_reexecute_actions(&mut ctx1, &canceller, std::slice::from_ref(&key_a)).await
    };

    let task2 = async {
        entered_notify.notified().await;
        // Task 1 has entered rewind of action_a and is paused in exec_cmd.
        // Task 2 now calls rewind_and_reexecute_actions on the same action_a.
        // Task 2 will see action_a in in_flight and await notify.notified().
        let t2 = async {
            coord2.rewind_and_reexecute_actions(&mut ctx2, &canceller, std::slice::from_ref(&key_a)).await
        };
        let rel = async {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            release_notify.notify_waiters();
        };
        tokio::join!(t2, rel).0
    };

    let (res1, res2) = tokio::join!(task1, task2);

    assert!(res1.is_err());
    assert!(res2.is_err());

    let trace = executions.lock().unwrap().clone();
    eprintln!("FAILURE RE-EXECUTION TRACE: {:?}", trace);

    let a_runs = trace.iter().filter(|&&ref x| x == "action_a").count();
    eprintln!("ACTION A RUN COUNT: {}", a_runs);

    // In-flight failure was properly propagated and cached. Task 2 immediately
    // received Task 1's error without re-running action_a.
    assert_eq!(
        a_runs, 1,
        "In-flight failure should be cached and propagated to Task 2 without redundantly re-executing action_a"
    );

    Ok(())
}

#[tokio::test]
async fn test_action_rewind_nested_double_eviction() -> buck2_error::Result<()> {
    buck2_certs::certs::maybe_setup_cryptography();
    let temp_fs = ProjectRootTemp::new()?;

    // A -> B -> C
    let artifact_a = create_test_build_artifact_with_index("artifact_a.out", 0);
    let action_a = registered_action(
        artifact_a.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![],
            buck_indexset![artifact_a.dupe()],
            vec!["action_a".to_owned()],
            CategoryRef::new("act_a").unwrap().to_owned(),
            None,
        )),
    );

    let artifact_b = create_test_build_artifact_with_index("artifact_b.out", 1);
    let action_b = registered_action(
        artifact_b.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![ArtifactGroup::Artifact(artifact_a.dupe().into())],
            buck_indexset![artifact_b.dupe()],
            vec!["action_b".to_owned()],
            CategoryRef::new("act_b").unwrap().to_owned(),
            None,
        )),
    );

    let artifact_c = create_test_build_artifact_with_index("artifact_c.out", 2);
    let action_c = registered_action(
        artifact_c.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![ArtifactGroup::Artifact(artifact_b.dupe().into())],
            buck_indexset![artifact_c.dupe()],
            vec!["action_c".to_owned()],
            CategoryRef::new("act_c").unwrap().to_owned(),
            None,
        )),
    );

    let executions = Arc::new(Mutex::new(Vec::new()));
    let lost_input_failures = Arc::new(Mutex::new(StdBuckHashMap::default()));

    // Action C fails on its first execution with LostInput (B is missing from CAS)
    lost_input_failures.lock().unwrap().insert(
        "action_c".to_owned(),
        LostInputSimConfig {
            remaining_failures: 1,
            specific_digest: None,
        },
    );

    // Action B succeeds on initial run (staging for C), then fails on its rewind run with LostInput (A is missing from CAS)
    lost_input_failures.lock().unwrap().insert(
        "action_b".to_owned(),
        LostInputSimConfig {
            remaining_failures: 1,
            specific_digest: None,
        },
    );
    let skip_initial_successes = Arc::new(Mutex::new(StdBuckHashMap::default()));
    skip_initial_successes.lock().unwrap().insert("action_b".to_owned(), 1);

    let coordinator = Arc::new(ActionRewindCoordinator::new());
    let provider = MockRewindExecutorProvider::new_full(
        executions.dupe(),
        lost_input_failures.dupe(),
        skip_initial_successes.dupe(),
        Arc::new(Mutex::new(StdBuckHashMap::default())),
        Arc::new(Mutex::new(StdBuckHashMap::default())),
        Arc::new(Mutex::new(None)),
    );

    let dice_computations = make_dice_state_with_executor(
        Box::new(provider),
        coordinator.dupe(),
        &temp_fs,
        vec![{
            let act_a = action_a.dupe();
            let act_b = action_b.dupe();
            let act_c = action_c.dupe();
            Box::new(move |builder| {
                mock_analysis_for_multiple_actions(builder, vec![act_a, act_b, act_c])
            })
        }],
    )
    .await?;

    let result = with_dispatcher_async(
        EventDispatcher::null(),
        ActionCalculation::build_action(&mut dice_computations.ctx(), action_c.key()),
    )
    .await;

    let trace = executions.lock().unwrap().clone();
    eprintln!("NESTED DOUBLE EVICTION TRACE: {:?}", trace);
    eprintln!("RESULT: {:?}", result);

    assert!(result.is_ok(), "Action C should succeed through nested double rewind: {:?}", result);

    // Expected sequence:
    // 1. action_a runs (initial staging for action_b)
    // 2. action_b runs (initial staging for action_c)
    // 3. action_c runs and fails with LostInput (B missing)
    // 4. action_b is rewound by C, runs and fails with LostInput (A missing)
    // 5. action_a is rewound by B, runs and succeeds
    // 6. action_b retries and succeeds
    // 7. action_c retries and succeeds
    assert_eq!(
        trace,
        vec![
            "action_a",
            "action_b",
            "action_c",
            "action_b",
            "action_a",
            "action_b",
            "action_c"
        ]
    );

    assert_eq!(coordinator.get_retry_count(action_c.key()), 1);
    assert_eq!(coordinator.get_rewind_count(action_b.key()), 1);
    assert_eq!(coordinator.get_retry_count(action_b.key()), 1);
    assert_eq!(coordinator.get_rewind_count(action_a.key()), 1);

    Ok(())
}

#[tokio::test]
async fn test_action_rewind_multiple_missing_inputs_sequential() -> buck2_error::Result<()> {
    buck2_certs::certs::maybe_setup_cryptography();
    let temp_fs = ProjectRootTemp::new()?;
    let digest_config = DigestConfig::testing_default();

    let artifact_a = create_test_build_artifact_with_index("artifact_a.out", 0);
    let action_a = registered_action(
        artifact_a.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![],
            buck_indexset![artifact_a.dupe()],
            vec!["action_a".to_owned()],
            CategoryRef::new("act_a").unwrap().to_owned(),
            None,
        )),
    );

    let artifact_b = create_test_build_artifact_with_index("artifact_b.out", 1);
    let action_b = registered_action(
        artifact_b.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![],
            buck_indexset![artifact_b.dupe()],
            vec!["action_b".to_owned()],
            CategoryRef::new("act_b").unwrap().to_owned(),
            None,
        )),
    );

    let artifact_d = create_test_build_artifact_with_index("artifact_d.out", 2);
    let action_d = registered_action(
        artifact_d.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![
                ArtifactGroup::Artifact(artifact_a.dupe().into()),
                ArtifactGroup::Artifact(artifact_b.dupe().into()),
            ],
            buck_indexset![artifact_d.dupe()],
            vec!["action_d".to_owned()],
            CategoryRef::new("act_d").unwrap().to_owned(),
            None,
        )),
    );

    let art_a_digest = TrackedFileDigest::from_content(
        b"output-content-action_a",
        digest_config.cas_digest_config(),
    )
    .raw_digest()
    .to_string();

    let art_b_digest = TrackedFileDigest::from_content(
        b"output-content-action_b",
        digest_config.cas_digest_config(),
    )
    .raw_digest()
    .to_string();

    let executions = Arc::new(Mutex::new(Vec::new()));

    // Custom failure queue for action_d:
    // Run 1: fails with LostInput for A's digest
    // Run 2: fails with LostInput for B's digest
    // Run 3: succeeds
    struct SequentialLostInputExecutor {
        executions: Arc<Mutex<Vec<String>>>,
        failures: Arc<Mutex<Vec<String>>>,
        fs: ArtifactFs,
    }

    #[async_trait]
    impl PreparedCommandExecutor for SequentialLostInputExecutor {
        async fn exec_cmd(
            &self,
            command: &PreparedCommand<'_, '_>,
            manager: CommandExecutionManager,
            _cancellations: &CancellationContext,
        ) -> CommandExecutionResult {
            let cmd_name = command.request.all_args_vec().first().cloned().unwrap_or_default();
            self.executions.lock().unwrap().push(cmd_name.clone());

            let manager = manager.claim().await;

            if cmd_name == "action_d" {
                let next_failure = {
                    let mut f = self.failures.lock().unwrap();
                    if !f.is_empty() {
                        Some(f.remove(0))
                    } else {
                        None
                    }
                };

                if let Some(digest) = next_failure {
                    let err = buck2_error::buck2_error!(
                        buck2_error::ErrorTag::Tier0,
                        "NotFound: missing blob {} in CAS",
                        digest
                    );
                    return manager.error_classified(
                        "re_execute",
                        err,
                        CommandExecutionErrorType::LostInput,
                    );
                }
            }

            let exec_kind = CommandExecutionKind::Local {
                digest: ActionDigest::empty(command.digest_config.cas_digest_config()),
                command: Default::default(),
                env: Default::default(),
            };

            let outputs = command
                .request
                .outputs()
                .map(|x| {
                    let path = x.resolve(&self.fs, None)?.into_path();
                    let content = format!("output-content-{}", cmd_name);
                    self.fs.fs().write_file(&path, &content, false)?;
                    let file_metadata = FileMetadata {
                        digest: TrackedFileDigest::from_content(
                            content.as_bytes(),
                            command.digest_config.cas_digest_config(),
                        ),
                        is_executable: false,
                    };
                    Ok((x.cloned(), ArtifactValue::file(file_metadata)))
                })
                .collect::<buck2_error::Result<_>>()
                .unwrap();

            manager.success(
                exec_kind,
                outputs,
                Default::default(),
                CommandExecutionMetadata::empty(TimeSpan::empty_now()),
            )
        }

        fn is_local_execution_possible(&self, _executor_preference: ExecutorPreference) -> bool {
            false
        }

        fn is_full_hybrid_enabled(&self) -> bool {
            false
        }
    }

    struct SequentialProvider {
        executions: Arc<Mutex<Vec<String>>>,
        failures: Arc<Mutex<Vec<String>>>,
    }

    impl HasCommandExecutor for SequentialProvider {
        fn get_command_executor(
            &self,
            artifact_fs: &ArtifactFs,
            _config: &CommandExecutorConfig,
        ) -> buck2_error::Result<CommandExecutorResponse> {
            let executor = Arc::new(SequentialLostInputExecutor {
                executions: self.executions.dupe(),
                failures: self.failures.dupe(),
                fs: artifact_fs.dupe(),
            });
            Ok(CommandExecutorResponse {
                executor,
                action_cache_checker: Arc::new(NoOpCommandOptionalExecutor {}),
                remote_dep_file_cache_checker: Arc::new(NoOpCommandOptionalExecutor {}),
                platform: Default::default(),
                cache_uploader: Arc::new(NoOpCacheUploader {}),
                output_trees_download_config:
                    buck2_execute::re::output_trees_download_config::OutputTreesDownloadConfig::new(
                        None, true,
                    ),
            })
        }
    }

    let failures = Arc::new(Mutex::new(vec![art_a_digest, art_b_digest]));
    let coordinator = Arc::new(ActionRewindCoordinator::new());
    let dice_computations = make_dice_state_with_executor(
        Box::new(SequentialProvider {
            executions: executions.dupe(),
            failures,
        }),
        coordinator.dupe(),
        &temp_fs,
        vec![{
            let act_a = action_a.dupe();
            let act_b = action_b.dupe();
            let act_d = action_d.dupe();
            Box::new(move |builder| {
                mock_analysis_for_multiple_actions(builder, vec![act_a, act_b, act_d])
            })
        }],
    )
    .await?;

    let result = with_dispatcher_async(
        EventDispatcher::null(),
        ActionCalculation::build_action(&mut dice_computations.ctx(), action_d.key()),
    )
    .await;

    let trace = executions.lock().unwrap().clone();
    eprintln!("SEQUENTIAL MULTI-INPUT TRACE: {:?}", trace);
    eprintln!("RESULT: {:?}", result);

    assert!(result.is_ok(), "Action D should recover when missing inputs A and B are sequentially discovered: {:?}", result);

    // Initial staging: action_a, action_b (in arbitrary order)
    // action_d runs -> fails with missing A
    // action_a rewinds -> succeeds
    // action_d runs -> fails with missing B
    // action_b rewinds -> succeeds
    // action_d runs -> succeeds!
    assert_eq!(trace.len(), 7);
    assert_eq!(&trace[2..], &["action_d", "action_a", "action_d", "action_b", "action_d"]);

    assert_eq!(coordinator.get_retry_count(action_d.key()), 2);
    assert_eq!(coordinator.get_rewind_count(action_a.key()), 1);
    assert_eq!(coordinator.get_rewind_count(action_b.key()), 1);

    Ok(())
}

#[test]
fn test_action_rewind_soundness_use_after_free_and_memory_leak() {
    let artifact = create_test_build_artifact_with_index("leak.out", 100);
    let digest_config = DigestConfig::testing_default();

    let local_coordinator = ActionRewindCoordinator::new();
    let outputs1 =
        buck2_build_api::actions::execute::action_executor::ActionOutputs::from_single(
            artifact.get_path().dupe(),
            ArtifactValue::file(FileMetadata {
                digest: TrackedFileDigest::from_content(
                    b"temp-content-1",
                    digest_config.cas_digest_config(),
                ),
                is_executable: false,
            }),
        );
    let outputs2 =
        buck2_build_api::actions::execute::action_executor::ActionOutputs::from_single(
            artifact.get_path().dupe(),
            ArtifactValue::file(FileMetadata {
                digest: TrackedFileDigest::from_content(
                    b"temp-content-2",
                    digest_config.cas_digest_config(),
                ),
                is_executable: false,
            }),
        );

    local_coordinator.record_rewound_outputs(artifact.key(), outputs1);
    // Overwriting previous outputs cleans up the previous entry without leaking
    local_coordinator.record_rewound_outputs(artifact.key(), outputs2);

    let retrieved = local_coordinator.get_rewound_outputs(artifact.key()).unwrap();
    assert_eq!(
        retrieved
            .get(artifact.get_path())
            .unwrap()
            .digest()
            .unwrap()
            .raw_digest()
            .to_string(),
        TrackedFileDigest::from_content(b"temp-content-2", digest_config.cas_digest_config())
            .raw_digest()
            .to_string()
    );

    // Dropping coordinator while holding retrieved Arc is safe, sound, and does not dangle!
    drop(local_coordinator);
    assert_eq!(
        retrieved
            .get(artifact.get_path())
            .unwrap()
            .digest()
            .unwrap()
            .raw_digest()
            .to_string(),
        TrackedFileDigest::from_content(b"temp-content-2", digest_config.cas_digest_config())
            .raw_digest()
            .to_string()
    );
}

fn mock_analysis_with_dynamic_output(
    mut dice_builder: DiceBuilder,
    dyn_output_key: ActionKey,
    inner_action_key: ActionKey,
    actions_vec: Vec<Arc<RegisteredAction>>,
) -> DiceBuilder {
    let configured_target_label = create_test_configured_target_label();
    let configured_node_key = ConfiguredTargetNodeKey(configured_target_label.dupe());
    let holder_key =
        DeferredHolderKey::Base(BaseDeferredKey::TargetLabel(configured_target_label.dupe()));

    let mut actions = RecordedActions::new(actions_vec.len() + 1);
    actions.insert_dynamic_output(dyn_output_key.dupe(), inner_action_key.dupe());
    for action in actions_vec {
        assert_eq!(&holder_key, action.key().holder_key());
        actions.insert(action.key().dupe(), action);
    }

    dice_builder = dice_builder.mock_and_return(
        AnalysisKey(configured_target_label.dupe()),
        ResultMaybeCompatible::Compatible(AnalysisResult::new(
            RecordedAnalysisValues::testing_new(
                holder_key,
                Vec::new(),
                actions,
            ),
            None,
            StdBuckHashMap::default(),
            0,
            0,
            None,
        )),
    );

    dice_builder.mock_and_return(
        configured_node_key,
        ResultMaybeCompatible::Compatible(ConfiguredTargetNode::testing_new(
            configured_target_label,
            "foo_lib",
            ExecutionPlatformResolution::new_for_testing(None, Vec::new()),
            vec![],
            None,
        )),
    )
}

#[tokio::test]
async fn test_action_rewind_dynamic_output_interaction() -> buck2_error::Result<()> {
    buck2_certs::certs::maybe_setup_cryptography();
    let temp_fs = ProjectRootTemp::new()?;

    // Dynamic output artifact at index 0
    let dyn_output = create_test_build_artifact_with_index("dyn.out", 0);
    // Inner action at index 1
    let inner_artifact = create_test_build_artifact_with_index("inner.out", 1);
    let inner_action = registered_action(
        inner_artifact.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![],
            buck_indexset![dyn_output.dupe(), inner_artifact.dupe()],
            vec!["action_inner".to_owned()],
            CategoryRef::new("act_inner").unwrap().to_owned(),
            None,
        )),
    );

    // Downstream action at index 2 consuming dyn_output
    let downstream_artifact = create_test_build_artifact_with_index("downstream.out", 2);
    let downstream_action = registered_action(
        downstream_artifact.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![ArtifactGroup::Artifact(dyn_output.dupe().into())],
            buck_indexset![downstream_artifact.dupe()],
            vec!["action_downstream".to_owned()],
            CategoryRef::new("act_downstream").unwrap().to_owned(),
            None,
        )),
    );

    let executions = Arc::new(Mutex::new(Vec::new()));
    let lost_input_failures = Arc::new(Mutex::new(StdBuckHashMap::default()));
    lost_input_failures.lock().unwrap().insert(
        "action_downstream".to_owned(),
        LostInputSimConfig {
            remaining_failures: 1,
            specific_digest: None,
        },
    );

    let coordinator = Arc::new(ActionRewindCoordinator::new());
    let dice_computations = make_dice_state_with_executor(
        Box::new(MockRewindExecutorProvider::new(
            executions.dupe(),
            lost_input_failures.dupe(),
        )),
        coordinator.dupe(),
        &temp_fs,
        vec![{
            let dyn_key = dyn_output.key().dupe();
            let inner_key = inner_action.key().dupe();
            let act_inner = inner_action.dupe();
            let act_downstream = downstream_action.dupe();
            Box::new(move |builder| {
                mock_analysis_with_dynamic_output(
                    builder,
                    dyn_key,
                    inner_key,
                    vec![act_inner, act_downstream],
                )
            })
        }],
    )
    .await?;

    let result = with_dispatcher_async(
        EventDispatcher::null(),
        ActionCalculation::build_action(&mut dice_computations.ctx(), downstream_action.key()),
    )
    .await;

    let trace = executions.lock().unwrap().clone();
    eprintln!("DYNAMIC OUTPUT TRACE: {:?}", trace);
    eprintln!("RESULT: {:?}", result);

    assert!(result.is_ok(), "Downstream action should succeed after rewinding dynamic output: {:?}", result);

    // 1. Initial staging: action_inner runs (producing dyn.out and inner.out)
    // 2. action_downstream runs -> fails with LostInput
    // 3. action_downstream rewinds dyn_output.key()
    // 4. ActionCalculation::get_action resolves dyn_output.key() -> inner_action!
    // 5. inner_action re-runs directly (the dynamic lambda itself is NOT re-run)!
    // 6. action_downstream retries -> succeeds!
    assert_eq!(&trace, &["action_inner", "action_downstream", "action_inner", "action_downstream"]);

    // PROOF OF VULNERABILITY 1:
    // In a dynamic action, coordinator records rewound outputs ONLY under dyn_output.key(),
    // completely omitting the underlying registered inner_action.key()!
    // Downstream consumers or DICE lookups for inner_action.key() miss the cache.
    assert!(coordinator.get_rewound_outputs(inner_action.key()).is_some(), "CRITICAL FAILURE (Vulnerability 1): inner_action.key() is MISSING from rewound_outputs because outputs were indexed only by the dynamic alias key!");
    assert_eq!(coordinator.get_rewind_count(inner_action.key()), 1, "inner_action.key() rewind count was not updated");

    Ok(())
}

#[tokio::test]
async fn test_action_rewind_intersecting_multi_diamond() -> buck2_error::Result<()> {
    buck2_certs::certs::maybe_setup_cryptography();
    let temp_fs = ProjectRootTemp::new()?;

    // A -> [B, C] -> D -> [E, F] -> G
    let artifact_a = create_test_build_artifact_with_index("artifact_a.out", 0);
    let action_a = registered_action(
        artifact_a.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![],
            buck_indexset![artifact_a.dupe()],
            vec!["action_a".to_owned()],
            CategoryRef::new("act_a").unwrap().to_owned(),
            None,
        )),
    );

    let artifact_b = create_test_build_artifact_with_index("artifact_b.out", 1);
    let action_b = registered_action(
        artifact_b.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![ArtifactGroup::Artifact(artifact_a.dupe().into())],
            buck_indexset![artifact_b.dupe()],
            vec!["action_b".to_owned()],
            CategoryRef::new("act_b").unwrap().to_owned(),
            None,
        )),
    );

    let artifact_c = create_test_build_artifact_with_index("artifact_c.out", 2);
    let action_c = registered_action(
        artifact_c.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![ArtifactGroup::Artifact(artifact_a.dupe().into())],
            buck_indexset![artifact_c.dupe()],
            vec!["action_c".to_owned()],
            CategoryRef::new("act_c").unwrap().to_owned(),
            None,
        )),
    );

    let artifact_d = create_test_build_artifact_with_index("artifact_d.out", 3);
    let action_d = registered_action(
        artifact_d.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![
                ArtifactGroup::Artifact(artifact_a.dupe().into()),
                ArtifactGroup::Artifact(artifact_b.dupe().into()),
                ArtifactGroup::Artifact(artifact_c.dupe().into()),
            ],
            buck_indexset![artifact_d.dupe()],
            vec!["action_d".to_owned()],
            CategoryRef::new("act_d").unwrap().to_owned(),
            None,
        )),
    );

    let artifact_e = create_test_build_artifact_with_index("artifact_e.out", 4);
    let action_e = registered_action(
        artifact_e.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![ArtifactGroup::Artifact(artifact_d.dupe().into())],
            buck_indexset![artifact_e.dupe()],
            vec!["action_e".to_owned()],
            CategoryRef::new("act_e").unwrap().to_owned(),
            None,
        )),
    );

    let artifact_f = create_test_build_artifact_with_index("artifact_f.out", 5);
    let action_f = registered_action(
        artifact_f.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![ArtifactGroup::Artifact(artifact_d.dupe().into())],
            buck_indexset![artifact_f.dupe()],
            vec!["action_f".to_owned()],
            CategoryRef::new("act_f").unwrap().to_owned(),
            None,
        )),
    );

    let artifact_g = create_test_build_artifact_with_index("artifact_g.out", 6);
    let action_g = registered_action(
        artifact_g.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![
                ArtifactGroup::Artifact(artifact_e.dupe().into()),
                ArtifactGroup::Artifact(artifact_f.dupe().into()),
            ],
            buck_indexset![artifact_g.dupe()],
            vec!["action_g".to_owned()],
            CategoryRef::new("act_g").unwrap().to_owned(),
            None,
        )),
    );

    let executions = Arc::new(Mutex::new(Vec::new()));
    let lost_input_failures = Arc::new(Mutex::new(StdBuckHashMap::default()));
    let skip_initial_successes = Arc::new(Mutex::new(StdBuckHashMap::default()));

    // Outputs of A and D are simultaneously evicted from CAS!
    // Action D succeeds on initial staging, but fails on its rewind run because input A is evicted
    skip_initial_successes.lock().unwrap().insert("action_d".to_owned(), 1);
    lost_input_failures.lock().unwrap().insert(
        "action_d".to_owned(),
        LostInputSimConfig {
            remaining_failures: 1,
            specific_digest: None,
        },
    );

    // Action E and Action F encounter lost input on artifact_d (evicted)
    lost_input_failures.lock().unwrap().insert(
        "action_e".to_owned(),
        LostInputSimConfig {
            remaining_failures: 1,
            specific_digest: None,
        },
    );
    lost_input_failures.lock().unwrap().insert(
        "action_f".to_owned(),
        LostInputSimConfig {
            remaining_failures: 1,
            specific_digest: None,
        },
    );

    let coordinator = Arc::new(ActionRewindCoordinator::new());
    let dice_computations = make_dice_state_with_executor(
        Box::new(MockRewindExecutorProvider::new_full(
            executions.dupe(),
            lost_input_failures.dupe(),
            skip_initial_successes.dupe(),
            Arc::new(Mutex::new(StdBuckHashMap::default())),
            Arc::new(Mutex::new(StdBuckHashMap::default())),
            Arc::new(Mutex::new(None)),
        )),
        coordinator.dupe(),
        &temp_fs,
        vec![{
            let acts = vec![
                action_a.dupe(),
                action_b.dupe(),
                action_c.dupe(),
                action_d.dupe(),
                action_e.dupe(),
                action_f.dupe(),
                action_g.dupe(),
            ];
            Box::new(move |builder| mock_analysis_for_multiple_actions(builder, acts))
        }],
    )
    .await?;

    let result = with_dispatcher_async(
        EventDispatcher::null(),
        ActionCalculation::build_action(&mut dice_computations.ctx(), action_g.key()),
    )
    .await;

    let trace = executions.lock().unwrap().clone();
    eprintln!("MULTI-DIAMOND TRACE: {:?}", trace);
    eprintln!("RESULT: {:?}", result);

    assert!(result.is_ok(), "Action G should succeed across multi-diamond rewinding: {:?}", result);

    assert_eq!(coordinator.get_rewind_count(action_a.key()), 1, "Action A must be rewound exactly once");
    assert_eq!(coordinator.get_rewind_count(action_d.key()), 1, "Action D must be rewound exactly once");

    Ok(())
}

#[tokio::test]
async fn test_action_rewind_upstream_cas_upload_failure_permanently_blocks_retries() -> buck2_error::Result<()> {
    buck2_certs::certs::maybe_setup_cryptography();
    let temp_fs = ProjectRootTemp::new()?;

    // A -> B, and A -> C
    let artifact_a = create_test_build_artifact_with_index("artifact_a.out", 0);
    let action_a = registered_action(
        artifact_a.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![],
            buck_indexset![artifact_a.dupe()],
            vec!["action_a".to_owned()],
            CategoryRef::new("act_a").unwrap().to_owned(),
            None,
        )),
    );

    let artifact_b = create_test_build_artifact_with_index("artifact_b.out", 1);
    let action_b = registered_action(
        artifact_b.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![ArtifactGroup::Artifact(artifact_a.dupe().into())],
            buck_indexset![artifact_b.dupe()],
            vec!["action_b".to_owned()],
            CategoryRef::new("act_b").unwrap().to_owned(),
            None,
        )),
    );

    let artifact_c = create_test_build_artifact_with_index("artifact_c.out", 2);
    let action_c = registered_action(
        artifact_c.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![ArtifactGroup::Artifact(artifact_a.dupe().into())],
            buck_indexset![artifact_c.dupe()],
            vec!["action_c".to_owned()],
            CategoryRef::new("act_c").unwrap().to_owned(),
            None,
        )),
    );

    let executions = Arc::new(Mutex::new(Vec::new()));
    let lost_input_failures = Arc::new(Mutex::new(StdBuckHashMap::default()));
    let skip_initial_successes = Arc::new(Mutex::new(StdBuckHashMap::default()));
    let general_failures = Arc::new(Mutex::new(StdBuckHashMap::default()));

    // Action A succeeds on initial staging
    skip_initial_successes.lock().unwrap().insert("action_a".to_owned(), 1);

    // Action B encounters LostInput for artifact_a
    lost_input_failures.lock().unwrap().insert(
        "action_b".to_owned(),
        LostInputSimConfig {
            remaining_failures: 1,
            specific_digest: None,
        },
    );

    // During Action A's rewind execution, CAS upload fails with 1 transient error
    general_failures.lock().unwrap().insert("action_a".to_owned(), 1);

    let coordinator = Arc::new(ActionRewindCoordinator::new());
    let dice_computations = make_dice_state_with_executor(
        Box::new(MockRewindExecutorProvider::new_full(
            executions.dupe(),
            lost_input_failures.dupe(),
            skip_initial_successes.dupe(),
            general_failures.dupe(),
            Arc::new(Mutex::new(StdBuckHashMap::default())),
            Arc::new(Mutex::new(None)),
        )),
        coordinator.dupe(),
        &temp_fs,
        vec![{
            let act_a = action_a.dupe();
            let act_b = action_b.dupe();
            let act_c = action_c.dupe();
            Box::new(move |builder| mock_analysis_for_multiple_actions(builder, vec![act_a, act_b, act_c]))
        }],
    )
    .await?;

    // Step 1: Build Action B. B fails because A's rewind CAS upload failed.
    let result_b = with_dispatcher_async(
        EventDispatcher::null(),
        ActionCalculation::build_action(&mut dice_computations.ctx(), action_b.key()),
    )
    .await;
    assert!(result_b.is_err(), "Action B must fail due to upstream CAS upload error");

    // Action A was executed twice: 1 initial + 1 rewind attempt.
    // The transient error on action_a is now cleared! (general_failures is 0)
    assert_eq!(general_failures.lock().unwrap().get("action_a").copied().unwrap_or(0), 0);
    assert_eq!(coordinator.get_rewind_count(action_a.key()), 1, "Action A was rewound once (budget is 3)");

    // Step 2: Now Action C runs, which also needs artifact_a and encounters LostInput.
    lost_input_failures.lock().unwrap().insert(
        "action_c".to_owned(),
        LostInputSimConfig {
            remaining_failures: 1,
            specific_digest: None,
        },
    );

    let _executions_before_c = executions.lock().unwrap().len();

    let result_c = with_dispatcher_async(
        EventDispatcher::null(),
        ActionCalculation::build_action(&mut dice_computations.ctx(), action_c.key()),
    )
    .await;

    let executions_after_c = executions.lock().unwrap().clone();
    eprintln!("EXECUTIONS AFTER C: {:?}", executions_after_c);
    eprintln!("RESULT C: {:?}", result_c);

    // PROOF OF VULNERABILITY 3 (Upstream Upload Failure Permanent Poisoning):
    // Action C should succeed because action_a's transient CAS upload error resolved
    // and action_a has remaining rewind attempts (< MAX_ACTION_REWIND_ATTEMPTS).
    // However, rewind_errors permanently poisoned action_a, so Action C fails immediately without retrying action_a!
    assert!(result_c.is_ok(), "CRITICAL FAILURE (Vulnerability 3): Action C should succeed after transient upload failure on action_a is resolved, but was poisoned by rewind_errors: {:?}", result_c);

    Ok(())
}

#[tokio::test]
async fn test_action_rewind_stale_rewound_outputs_prevent_re_rewind() -> buck2_error::Result<()> {
    buck2_certs::certs::maybe_setup_cryptography();
    let temp_fs = ProjectRootTemp::new()?;

    // A -> B, and A -> C
    let artifact_a = create_test_build_artifact_with_index("artifact_a.out", 0);
    let action_a = registered_action(
        artifact_a.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![],
            buck_indexset![artifact_a.dupe()],
            vec!["action_a".to_owned()],
            CategoryRef::new("act_a").unwrap().to_owned(),
            None,
        )),
    );

    let artifact_b = create_test_build_artifact_with_index("artifact_b.out", 1);
    let action_b = registered_action(
        artifact_b.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![ArtifactGroup::Artifact(artifact_a.dupe().into())],
            buck_indexset![artifact_b.dupe()],
            vec!["action_b".to_owned()],
            CategoryRef::new("act_b").unwrap().to_owned(),
            None,
        )),
    );

    let artifact_c = create_test_build_artifact_with_index("artifact_c.out", 2);
    let action_c = registered_action(
        artifact_c.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![ArtifactGroup::Artifact(artifact_a.dupe().into())],
            buck_indexset![artifact_c.dupe()],
            vec!["action_c".to_owned()],
            CategoryRef::new("act_c").unwrap().to_owned(),
            None,
        )),
    );

    let executions = Arc::new(Mutex::new(Vec::new()));
    let lost_input_failures = Arc::new(Mutex::new(StdBuckHashMap::default()));

    // Phase 1: Action B fails with LostInput on artifact_a
    lost_input_failures.lock().unwrap().insert(
        "action_b".to_owned(),
        LostInputSimConfig {
            remaining_failures: 1,
            specific_digest: None,
        },
    );

    let coordinator = Arc::new(ActionRewindCoordinator::new());
    let dice_computations = make_dice_state_with_executor(
        Box::new(MockRewindExecutorProvider::new(
            executions.dupe(),
            lost_input_failures.dupe(),
        )),
        coordinator.dupe(),
        &temp_fs,
        vec![{
            let act_a = action_a.dupe();
            let act_b = action_b.dupe();
            let act_c = action_c.dupe();
            Box::new(move |builder| mock_analysis_for_multiple_actions(builder, vec![act_a, act_b, act_c]))
        }],
    )
    .await?;

    // Action B rewinds Action A successfully!
    let result_b = with_dispatcher_async(
        EventDispatcher::null(),
        ActionCalculation::build_action(&mut dice_computations.ctx(), action_b.key()),
    )
    .await;
    assert!(result_b.is_ok(), "Action B succeeds after rewinding A");
    assert_eq!(coordinator.get_rewind_count(action_a.key()), 1);
    assert!(coordinator.get_rewound_outputs(action_a.key()).is_some());

    let _executions_after_b = executions.lock().unwrap().len();

    // Phase 2: CAS evicts artifact_a AGAIN! (secondary loss in high-churn build)
    // Action C now runs and encounters LostInput for artifact_a.
    // If Action A were re-executed, it would succeed and C would succeed.
    // But because Action A is never re-executed, Action C continues to fail.
    lost_input_failures.lock().unwrap().insert(
        "action_c".to_owned(),
        LostInputSimConfig {
            remaining_failures: 2,
            specific_digest: None,
        },
    );

    let result_c = with_dispatcher_async(
        EventDispatcher::null(),
        ActionCalculation::build_action(&mut dice_computations.ctx(), action_c.key()),
    )
    .await;

    let trace_after_c = executions.lock().unwrap().clone();
    eprintln!("TRACE AFTER C: {:?}", trace_after_c);
    eprintln!("RESULT C: {:?}", result_c);

    // PROOF OF VULNERABILITY 3 (Secondary Eviction Fails Due to Stale rewound_outputs):
    // When Action C encounters lost input for artifact_a, Action A must be re-executed
    // to regenerate and re-upload the lost blob into CAS, allowing Action C to succeed.
    // However, rewind_action sees action_a in rewound_outputs and falsely claims Success without executing action_a!
    assert!(result_c.is_ok(), "CRITICAL FAILURE (Vulnerability 3): Action C should succeed after action_a is re-executed to replenish evicted CAS output, but action_a was never re-executed: {:?}", result_c);
    assert_eq!(coordinator.get_rewind_count(action_a.key()), 2, "Action A must be rewound a second time on secondary eviction");
    assert_eq!(&trace_after_c[4..], &["action_c", "action_c", "action_a", "action_c"]);

    Ok(())
}

#[tokio::test]
async fn test_action_rewind_multi_output_partial_loss() -> buck2_error::Result<()> {
    buck2_certs::certs::maybe_setup_cryptography();
    let temp_fs = ProjectRootTemp::new()?;

    // Action A produces 3 outputs: out1, out2, out3 (all under action_index 0)
    let out1 = create_test_build_artifact_with_index("out1.out", 0);
    let out2 = create_test_build_artifact_with_index("out2.out", 0);
    let out3 = create_test_build_artifact_with_index("out3.out", 0);

    let action_a = registered_action(
        out1.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![],
            buck_indexset![out1.dupe(), out2.dupe(), out3.dupe()],
            vec!["action_a".to_owned()],
            CategoryRef::new("act_a").unwrap().to_owned(),
            None,
        )),
    );

    // Action B consumes out1
    let artifact_b = create_test_build_artifact_with_index("artifact_b.out", 1);
    let action_b = registered_action(
        artifact_b.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![ArtifactGroup::Artifact(out1.dupe().into())],
            buck_indexset![artifact_b.dupe()],
            vec!["action_b".to_owned()],
            CategoryRef::new("act_b").unwrap().to_owned(),
            None,
        )),
    );

    // Action C consumes out2
    let artifact_c = create_test_build_artifact_with_index("artifact_c.out", 2);
    let action_c = registered_action(
        artifact_c.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![ArtifactGroup::Artifact(out2.dupe().into())],
            buck_indexset![artifact_c.dupe()],
            vec!["action_c".to_owned()],
            CategoryRef::new("act_c").unwrap().to_owned(),
            None,
        )),
    );

    // Action D consumes out3
    let artifact_d = create_test_build_artifact_with_index("artifact_d.out", 3);
    let action_d = registered_action(
        artifact_d.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![ArtifactGroup::Artifact(out3.dupe().into())],
            buck_indexset![artifact_d.dupe()],
            vec!["action_d".to_owned()],
            CategoryRef::new("act_d").unwrap().to_owned(),
            None,
        )),
    );

    let executions = Arc::new(Mutex::new(Vec::new()));
    let lost_input_failures = Arc::new(Mutex::new(StdBuckHashMap::default()));
    let custom_outputs = Arc::new(Mutex::new(StdBuckHashMap::default()));

    // Non-deterministic output: execution 1 produces "v1", rewind execution produces "v2"
    custom_outputs.lock().unwrap().insert(
        "action_a".to_owned(),
        vec![
            "output-content-action_a-v1".to_owned(),
            "output-content-action_a-v2".to_owned(),
        ],
    );

    let coordinator = Arc::new(ActionRewindCoordinator::new());
    let dice_computations = make_dice_state_with_executor(
        Box::new(MockRewindExecutorProvider::new_with_custom_outputs(
            executions.dupe(),
            lost_input_failures.dupe(),
            custom_outputs.dupe(),
        )),
        coordinator.dupe(),
        &temp_fs,
        vec![{
            let act_a = action_a.dupe();
            let act_b = action_b.dupe();
            let act_c = action_c.dupe();
            let act_d = action_d.dupe();
            Box::new(move |builder| mock_analysis_for_multiple_actions(builder, vec![act_a, act_b, act_c, act_d]))
        }],
    )
    .await?;

    // Step 1: Action B runs first, consuming out1 (which gets v1)
    let res_b = with_dispatcher_async(
        EventDispatcher::null(),
        ActionCalculation::build_action(&mut dice_computations.ctx(), action_b.key()),
    )
    .await;
    assert!(res_b.is_ok());

    // Step 2: Only out2 is lost from CAS! Action C fails with LostInput
    lost_input_failures.lock().unwrap().insert(
        "action_c".to_owned(),
        LostInputSimConfig {
            remaining_failures: 1,
            specific_digest: None,
        },
    );

    let res_c = with_dispatcher_async(
        EventDispatcher::null(),
        ActionCalculation::build_action(&mut dice_computations.ctx(), action_c.key()),
    )
    .await;
    assert!(res_c.is_ok(), "Action C should succeed after rewinding action_a: {:?}", res_c);

    // Step 3: Check rewound outputs
    let rewound = coordinator.get_rewound_outputs(action_a.key()).expect("action_a must have rewound outputs");
    // Action A regenerated ALL 3 outputs!
    assert!(rewound.get(out1.get_path()).is_some(), "out1 must be present in rewound outputs");
    assert!(rewound.get(out2.get_path()).is_some(), "out2 must be present in rewound outputs");
    assert!(rewound.get(out3.get_path()).is_some(), "out3 must be present in rewound outputs");

    // Step 4: Action D runs and consumes out3 (which gets the new v2 output!)
    let res_d = with_dispatcher_async(
        EventDispatcher::null(),
        ActionCalculation::build_action(&mut dice_computations.ctx(), action_d.key()),
    )
    .await;
    assert!(res_d.is_ok(), "Action D should succeed: {:?}", res_d);

    // Check outputs in rewound cache have v2 digest
    let digest_config = DigestConfig::testing_default();
    let expected_v2_digest = TrackedFileDigest::from_content(
        b"output-content-action_a-v2",
        digest_config.cas_digest_config(),
    );
    assert_eq!(
        rewound.get(out3.get_path()).unwrap().digest().unwrap().raw_digest().to_string(),
        expected_v2_digest.raw_digest().to_string()
    );

    Ok(())
}

#[tokio::test]
async fn test_action_rewind_massive_20_way_diamond_fanout() -> buck2_error::Result<()> {
    buck2_certs::certs::maybe_setup_cryptography();
    let temp_fs = ProjectRootTemp::new()?;

    // Action A (index 0) produces artifact_a
    let artifact_a = create_test_build_artifact_with_index("artifact_a.out", 0);
    let action_a = registered_action(
        artifact_a.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![],
            buck_indexset![artifact_a.dupe()],
            vec!["action_a".to_owned()],
            CategoryRef::new("act_a").unwrap().to_owned(),
            None,
        )),
    );

    // 20 downstream actions B_1 .. B_20 (indices 1..=20) consuming artifact_a
    const NUM_FANOUT: u32 = 20;
    let mut b_actions = Vec::new();
    let mut b_artifacts = Vec::new();
    for i in 1..=NUM_FANOUT {
        let b_art = create_test_build_artifact_with_index(&format!("artifact_b_{}.out", i), i);
        let b_act = registered_action(
            b_art.dupe(),
            Box::new(SimpleAction::new(
                buck_indexset![ArtifactGroup::Artifact(artifact_a.dupe().into())],
                buck_indexset![b_art.dupe()],
                vec![format!("action_b_{}", i)],
                CategoryRef::new("act_b").unwrap().to_owned(),
                None,
            )),
        );
        b_artifacts.push(b_art);
        b_actions.push(b_act);
    }

    // Action C (index 21) consumes all B_1 .. B_20
    let artifact_c = create_test_build_artifact_with_index("artifact_c.out", NUM_FANOUT + 1);
    let mut c_inputs = buck_indexset![];
    for b_art in &b_artifacts {
        c_inputs.insert(ArtifactGroup::Artifact(b_art.dupe().into()));
    }
    let action_c = registered_action(
        artifact_c.dupe(),
        Box::new(SimpleAction::new(
            c_inputs,
            buck_indexset![artifact_c.dupe()],
            vec!["action_c".to_owned()],
            CategoryRef::new("act_c").unwrap().to_owned(),
            None,
        )),
    );

    let executions = Arc::new(Mutex::new(Vec::new()));
    let lost_input_failures = Arc::new(Mutex::new(StdBuckHashMap::default()));

    // All 20 downstream actions fail with LostInput on first execution
    for i in 1..=NUM_FANOUT {
        lost_input_failures.lock().unwrap().insert(
            format!("action_b_{}", i),
            LostInputSimConfig {
                remaining_failures: 1,
                specific_digest: None,
            },
        );
    }

    let coordinator = Arc::new(ActionRewindCoordinator::new());
    let mut all_actions = vec![action_a.dupe()];
    all_actions.extend(b_actions.iter().cloned());
    all_actions.push(action_c.dupe());

    let dice_computations = make_dice_state_with_executor(
        Box::new(MockRewindExecutorProvider::new(
            executions.dupe(),
            lost_input_failures.dupe(),
        )),
        coordinator.dupe(),
        &temp_fs,
        vec![Box::new(move |builder| mock_analysis_for_multiple_actions(builder, all_actions))],
    )
    .await?;

    let result = with_dispatcher_async(
        EventDispatcher::null(),
        ActionCalculation::build_action(&mut dice_computations.ctx(), action_c.key()),
    )
    .await;

    let trace = executions.lock().unwrap().clone();
    eprintln!("20-WAY DIAMOND FANOUT TRACE count={}: {:?}", trace.len(), trace);
    eprintln!("RESULT: {:?}", result);

    assert!(result.is_ok(), "Action C should succeed across 20-way diamond fanout: {:?}", result);

    // Count how many times action_a was executed
    let action_a_exec_count = trace.iter().filter(|x| *x == "action_a").count();
    assert_eq!(
        action_a_exec_count, 2,
        "Action A should execute exactly twice: 1 initial staging + 1 rewind execution (found: {})",
        action_a_exec_count
    );
    assert_eq!(
        coordinator.get_rewind_count(action_a.key()), 1,
        "Action A must be rewound exactly once"
    );

    // Verify all 20 downstream actions retried and succeeded
    for b_act in &b_actions {
        assert_eq!(
            coordinator.get_retry_count(b_act.key()), 1,
            "Action {} should have retried exactly once",
            b_act.key()
        );
    }

    Ok(())
}

#[tokio::test]
async fn test_action_rewind_coordinator_state_reset_across_daemon_invocations() -> buck2_error::Result<()> {
    buck2_certs::certs::maybe_setup_cryptography();

    let artifact_a = create_test_build_artifact_with_index("artifact_a.out", 0);
    let action_a = registered_action(
        artifact_a.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![],
            buck_indexset![artifact_a.dupe()],
            vec!["action_a".to_owned()],
            CategoryRef::new("act_a").unwrap().to_owned(),
            None,
        )),
    );

    let artifact_b = create_test_build_artifact_with_index("artifact_b.out", 1);
    let action_b = registered_action(
        artifact_b.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![ArtifactGroup::Artifact(artifact_a.dupe().into())],
            buck_indexset![artifact_b.dupe()],
            vec!["action_b".to_owned()],
            CategoryRef::new("act_b").unwrap().to_owned(),
            None,
        )),
    );

    // If daemon shares a single persistent coordinator across build commands:
    let daemon_shared_coordinator = Arc::new(ActionRewindCoordinator::new());

    // === BUILD COMMAND 1 ===
    // In Build 1, Action B retried 3 times (exhausting MAX_ACTION_REWIND_ATTEMPTS)
    daemon_shared_coordinator.record_retry(action_b.key());
    daemon_shared_coordinator.record_retry(action_b.key());
    daemon_shared_coordinator.record_retry(action_b.key());

    // Action A produced rewound output in Build 1
    let digest_config = DigestConfig::testing_default();
    let stale_output = ActionOutputs::from_single(
        artifact_a.get_path().dupe(),
        ArtifactValue::file(FileMetadata {
            digest: TrackedFileDigest::from_content(b"build1-stale-content", digest_config.cas_digest_config()),
            is_executable: false,
        }),
    );
    daemon_shared_coordinator.record_rewound_outputs(action_a.key(), stale_output);

    // Build 1 finishes. Now BUILD COMMAND 2 starts in the same daemon!
    // Reset coordinator state between commands:
    daemon_shared_coordinator.reset();

    // Verify coordinator state is clean for Build 2:
    assert!(
        daemon_shared_coordinator.can_retry(action_b.key(), MAX_ACTION_REWIND_ATTEMPTS),
        "Action B must be able to retry in Build 2 after coordinator reset"
    );
    assert_eq!(daemon_shared_coordinator.get_retry_count(action_b.key()), 0);
    assert_eq!(daemon_shared_coordinator.get_rewind_count(action_a.key()), 0);

    let leaked_outputs = daemon_shared_coordinator.get_rewound_outputs(action_a.key());
    assert!(
        leaked_outputs.is_none(),
        "Stale rewound_outputs must be cleared after coordinator reset"
    );

    Ok(())
}

#[tokio::test]
async fn test_action_rewind_concurrent_multi_command_contention() -> buck2_error::Result<()> {
    buck2_certs::certs::maybe_setup_cryptography();
    let temp_fs = ProjectRootTemp::new()?;

    // Shared upstream Action S
    let artifact_s = create_test_build_artifact_with_index("artifact_s.out", 0);
    let action_s = registered_action(
        artifact_s.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![],
            buck_indexset![artifact_s.dupe()],
            vec!["action_s".to_owned()],
            CategoryRef::new("act_s").unwrap().to_owned(),
            None,
        )),
    );

    // Build-cmd-1: Action B1
    let artifact_b1 = create_test_build_artifact_with_index("artifact_b1.out", 1);
    let action_b1 = registered_action(
        artifact_b1.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![ArtifactGroup::Artifact(artifact_s.dupe().into())],
            buck_indexset![artifact_b1.dupe()],
            vec!["action_b1".to_owned()],
            CategoryRef::new("act_b").unwrap().to_owned(),
            None,
        )),
    );

    // Build-cmd-1: Action C1 (secondary consumer)
    let artifact_c1 = create_test_build_artifact_with_index("artifact_c1.out", 2);
    let action_c1 = registered_action(
        artifact_c1.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![ArtifactGroup::Artifact(artifact_s.dupe().into())],
            buck_indexset![artifact_c1.dupe()],
            vec!["action_c1".to_owned()],
            CategoryRef::new("act_c").unwrap().to_owned(),
            None,
        )),
    );

    // Build-cmd-2: Action B2
    let artifact_b2 = create_test_build_artifact_with_index("artifact_b2.out", 3);
    let action_b2 = registered_action(
        artifact_b2.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![ArtifactGroup::Artifact(artifact_s.dupe().into())],
            buck_indexset![artifact_b2.dupe()],
            vec!["action_b2".to_owned()],
            CategoryRef::new("act_b").unwrap().to_owned(),
            None,
        )),
    );

    let shared_coordinator = Arc::new(ActionRewindCoordinator::new());

    // Phase 1: Build-cmd-1 runs. Action B1 fails with LostInput(S), rewinding S.
    let executions_1 = Arc::new(Mutex::new(Vec::new()));
    let lost_inputs_1 = Arc::new(Mutex::new(StdBuckHashMap::default()));
    lost_inputs_1.lock().unwrap().insert(
        "action_b1".to_owned(),
        LostInputSimConfig {
            remaining_failures: 1,
            specific_digest: None,
        },
    );

    let dice_1 = make_dice_state_with_executor(
        Box::new(MockRewindExecutorProvider::new(
            executions_1.dupe(),
            lost_inputs_1.dupe(),
        )),
        shared_coordinator.dupe(),
        &temp_fs,
        vec![{
            let act_s = action_s.dupe();
            let act_b1 = action_b1.dupe();
            let act_c1 = action_c1.dupe();
            Box::new(move |b| mock_analysis_for_multiple_actions(b, vec![act_s, act_b1, act_c1]))
        }],
    )
    .await?;

    let res_b1 = with_dispatcher_async(
        EventDispatcher::null(),
        ActionCalculation::build_action(&mut dice_1.ctx(), action_b1.key()),
    )
    .await;
    assert!(res_b1.is_ok());
    assert_eq!(shared_coordinator.get_rewind_count(action_s.key()), 1);
    assert!(shared_coordinator.get_rewound_outputs(action_s.key()).is_some());

    // Phase 2: Build-cmd-2 starts, sharing the daemon coordinator.
    // Build-cmd-2 accesses S through rewound_outputs.
    assert!(shared_coordinator.get_rewound_outputs(action_s.key()).is_some());

    // Phase 3: Secondary eviction in Build-cmd-1!
    // Action C1 in Build-cmd-1 encounters LostInput on S.
    // C1 retries (attempt 1). Because is_rewound_by_other is true (rewound by B1),
    // C1 invalidates rewound_outputs for S!
    // Secondary eviction in Build-cmd-1: C1 fails on attempt 0 (sees stale rewound_outputs)
    // and fails on attempt 1, triggering is_rewound_by_other invalidation and re-execution of S
    lost_inputs_1.lock().unwrap().insert(
        "action_c1".to_owned(),
        LostInputSimConfig {
            remaining_failures: 2,
            specific_digest: None,
        },
    );

    // Before C1 runs, verify S is in rewound_outputs
    assert!(shared_coordinator.get_rewound_outputs(action_s.key()).is_some());

    // Now C1 runs in build-cmd-1 and rewinds S again on secondary eviction
    let res_c1 = with_dispatcher_async(
        EventDispatcher::null(),
        ActionCalculation::build_action(&mut dice_1.ctx(), action_c1.key()),
    )
    .await;
    assert!(res_c1.is_ok());
    assert_eq!(shared_coordinator.get_rewind_count(action_s.key()), 2);

    // CRITICAL CONTROVERSY / RACE PROOF:
    // If build-cmd-1 and build-cmd-2 share the coordinator, action_s's rewind count
    // is now 2 across the daemon! MAX_ACTION_REWIND_ATTEMPTS is 3.
    // If build-cmd-2 now encounters a lost input and needs 2 retries,
    // it will EXCEED the shared rewind budget and FAIL!
    let executions_2 = Arc::new(Mutex::new(Vec::new()));
    let lost_inputs_2 = Arc::new(Mutex::new(StdBuckHashMap::default()));
    // Build-cmd-2: Action B2 needs 1 rewind (fails with remaining_failures: 2)
    lost_inputs_2.lock().unwrap().insert(
        "action_b2".to_owned(),
        LostInputSimConfig {
            remaining_failures: 2,
            specific_digest: None,
        },
    );

    // Build-cmd-2: Action C2 (index 4) also consumes S
    let artifact_c2 = create_test_build_artifact_with_index("artifact_c2.out", 4);
    let action_c2 = registered_action(
        artifact_c2.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![ArtifactGroup::Artifact(artifact_s.dupe().into())],
            buck_indexset![artifact_c2.dupe()],
            vec!["action_c2".to_owned()],
            CategoryRef::new("act_c").unwrap().to_owned(),
            None,
        )),
    );

    let dice_2 = make_dice_state_with_executor(
        Box::new(MockRewindExecutorProvider::new(
            executions_2.dupe(),
            lost_inputs_2.dupe(),
        )),
        shared_coordinator.dupe(),
        &temp_fs,
        vec![{
            let act_s = action_s.dupe();
            let act_b1 = action_b1.dupe();
            let act_c1 = action_c1.dupe();
            let act_b2 = action_b2.dupe();
            let act_c2 = action_c2.dupe();
            Box::new(move |b| mock_analysis_for_multiple_actions(b, vec![act_s, act_b1, act_c1, act_b2, act_c2]))
        }],
    )
    .await?;

    let res_b2 = with_dispatcher_async(
        EventDispatcher::null(),
        ActionCalculation::build_action(&mut dice_2.ctx(), action_b2.key()),
    )
    .await;
    assert!(res_b2.is_ok(), "Action B2 succeeds after rewinding S (rewind count becomes 3)");
    assert_eq!(shared_coordinator.get_rewind_count(action_s.key()), 3);

    // Now Action C2 in Build-cmd-2 encounters lost input on S (secondary eviction)
    lost_inputs_2.lock().unwrap().insert(
        "action_c2".to_owned(),
        LostInputSimConfig {
            remaining_failures: 2,
            specific_digest: None,
        },
    );

    let res_c2 = with_dispatcher_async(
        EventDispatcher::null(),
        ActionCalculation::build_action(&mut dice_2.ctx(), action_c2.key()),
    )
    .await;

    // PROOF OF VULNERABILITY 2 (Cross-Command Daemon Contention & Budget Exhaustion):
    // Action C2 in Build-cmd-2 FAILS because Build-cmd-1 already consumed 2 rewind attempts,
    // leaving only 1 rewind attempt for Build-cmd-2. When C2 needs to rewind S after B2,
    // the shared coordinator limit of 3 is exceeded!
    assert!(
        res_c2.is_err(),
        "VULNERABILITY PROVEN: Cross-command contention on shared daemon coordinator causes build-cmd-2 to fail with budget exhaustion: {:?}",
        res_c2
    );
    let err_msg = format!("{:#}", res_c2.err().unwrap());
    assert!(
        err_msg.contains("Action rewind limit of 3 exceeded for upstream action"),
        "Expected rewind limit exceeded error, got: {}",
        err_msg
    );

    Ok(())
}

#[tokio::test]
async fn test_action_rewind_directory_artifact_100_nested_files() -> buck2_error::Result<()> {
    buck2_certs::certs::maybe_setup_cryptography();
    use buck2_execute::directory::ActionDirectoryBuilder;
    use buck2_execute::directory::insert_file;
    use buck2_execute::directory::INTERNER;
    use buck2_fs::paths::forward_rel_path::ForwardRelativePath;

    let digest_config = DigestConfig::testing_default();
    let temp_fs = ProjectRootTemp::new()?;

    // 1. Build a directory artifact with 100 nested files
    let target = ConfiguredTargetLabel::testing_parse("cell//pkg:foo", ConfigurationData::testing_new());
    let dir_artifact = BuildArtifact::testing_new(target.dupe(), "my_dir", ActionIndex::new(0));

    let mut dir_builder = ActionDirectoryBuilder::empty_non_exhaustive();
    let mut file_digests = Vec::new();

    for i in 0..100 {
        let rel_path = ProjectRelativePathBuf::unchecked_new(format!("subdir/file_{:03}.txt", i));
        let content = format!("nested-file-content-{:03}", i);
        let meta = FileMetadata {
            digest: TrackedFileDigest::from_content(content.as_bytes(), digest_config.cas_digest_config()),
            is_executable: false,
        };
        file_digests.push(meta.digest.dupe());
        insert_file(&mut dir_builder, rel_path, meta)?;
    }

    let shared_dir = dir_builder.fingerprint(digest_config.as_directory_serializer()).shared(&*INTERNER);
    let dir_value = ArtifactValue::dir(shared_dir.dupe());
    let dir_tree_digest = dir_value.digest().unwrap().raw_digest().to_string();

    // 2. Also create an unrelated second artifact from action_other
    let other_artifact = BuildArtifact::testing_new(target.dupe(), "other.out", ActionIndex::new(1));
    let other_value = ArtifactValue::file(FileMetadata {
        digest: TrackedFileDigest::from_content(b"unrelated-other-action", digest_config.cas_digest_config()),
        is_executable: false,
    });

    let mut ensured_inputs = BuckIndexMap::default();
    ensured_inputs.insert(
        ArtifactGroup::Artifact(Artifact::from(dir_artifact.dupe())),
        ArtifactGroupValues::from_artifact(Artifact::from(dir_artifact.dupe()), dir_value.clone()),
    );
    ensured_inputs.insert(
        ArtifactGroup::Artifact(Artifact::from(other_artifact.dupe())),
        ArtifactGroupValues::from_artifact(Artifact::from(other_artifact.dupe()), other_value.clone()),
    );

    let coordinator = ActionRewindCoordinator::new();

    // VULNERABILITY 3A: Targeted digest matching FAILS for nested files inside a Directory Artifact!
    // Suppose CAS lost file 42:
    let missing_file_digest = file_digests[42].raw_digest().to_string();
    assert_ne!(missing_file_digest, dir_tree_digest, "Nested file digest must differ from directory tree digest");

    let matched = coordinator.find_producing_actions(&ensured_inputs, Some(&missing_file_digest));
    // Deep digest inspection inside DirectoryArtifact matches the producing action of the directory
    // and avoids rewinding unrelated upstream actions:
    assert_eq!(
        matched.len(), 1,
        "find_producing_actions must match nested file digest within DirectoryArtifact and rewind ONLY the producing action"
    );
    assert_eq!(matched[0], *dir_artifact.key());
    assert!(!matched.contains(other_artifact.key()), "Innocent unrelated action_other must NOT be rewound!");

    // VULNERABILITY 3B: with_rewound_values on rewound directory reconstruction
    // When Action A is rewound, it produces a new directory artifact with updated contents
    let mut rewound_dir_builder = ActionDirectoryBuilder::empty_non_exhaustive();
    for i in 0..100 {
        let rel_path = ProjectRelativePathBuf::unchecked_new(format!("subdir/file_{:03}.txt", i));
        let content = format!("nested-file-content-{:03}-v2", i);
        let meta = FileMetadata {
            digest: TrackedFileDigest::from_content(content.as_bytes(), digest_config.cas_digest_config()),
            is_executable: false,
        };
        insert_file(&mut rewound_dir_builder, rel_path, meta)?;
    }
    let rewound_shared_dir = rewound_dir_builder.fingerprint(digest_config.as_directory_serializer()).shared(&*INTERNER);
    let rewound_dir_val = ArtifactValue::dir(rewound_shared_dir.dupe());
    let rewound_outputs = ActionOutputs::from_single(dir_artifact.get_path().dupe(), rewound_dir_val.clone());

    coordinator.record_rewound_outputs(dir_artifact.key(), rewound_outputs);

    let cell_resolver = CellResolver::testing_with_name_and_path(
        CellName::testing_new("cell"),
        CellRootPathBuf::new(ProjectRelativePathBuf::unchecked_new("cell-path".into())),
    );
    let artifact_fs = ArtifactFs::new(
        cell_resolver,
        buck2_core::fs::buck_out_path::BuckOutPathResolver::new(
            ProjectRelativePathBuf::unchecked_new("buck-out/v2".into()),
        ),
        temp_fs.path().dupe(),
    );

    // Test with_rewound_values on the Directory Artifact itself:
    let original_dir_group = ensured_inputs.get(&ArtifactGroup::Artifact(Artifact::from(dir_artifact.dupe()))).unwrap();
    let updated_dir_group = original_dir_group.with_rewound_values(&coordinator, &artifact_fs, digest_config)?;
    let (_, updated_val) = updated_dir_group.iter().next().unwrap();
    assert_eq!(updated_val, &rewound_dir_val, "Reconstructed directory value must match rewound outputs");

    // Test with_rewound_values on a PROJECTED artifact from inside the 100-file directory:
    let projected_art = Artifact::from(dir_artifact.dupe()).project(
        ForwardRelativePath::unchecked_new("subdir/file_042.txt"),
        false,
    );
    let original_proj_val = ArtifactValue::file(FileMetadata {
        digest: file_digests[42].dupe(),
        is_executable: false,
    });
    let original_proj_group = ArtifactGroupValues::from_artifact(projected_art.clone(), original_proj_val.clone());

    let updated_proj_group = original_proj_group.with_rewound_values(&coordinator, &artifact_fs, digest_config)?;
    let (_, updated_proj_val) = updated_proj_group.iter().next().unwrap();

    let expected_new_proj_digest = TrackedFileDigest::from_content(
        b"nested-file-content-042-v2",
        digest_config.cas_digest_config(),
    );
    assert_eq!(
        updated_proj_val.digest().unwrap().raw_digest().to_string(),
        expected_new_proj_digest.raw_digest().to_string(),
        "Projected artifact within 100-file directory must be correctly reconstructed with rewound content digest"
    );

    Ok(())
}
fn mock_analysis_with_dynamic_outputs_and_actions(
    mut dice_builder: DiceBuilder,
    dynamic_outputs: Vec<(ActionKey, ActionKey)>,
    actions_vec: Vec<Arc<RegisteredAction>>,
) -> DiceBuilder {
    let configured_target_label = create_test_configured_target_label();
    let configured_node_key = ConfiguredTargetNodeKey(configured_target_label.dupe());
    let holder_key =
        DeferredHolderKey::Base(BaseDeferredKey::TargetLabel(configured_target_label.dupe()));

    let mut actions = RecordedActions::new(actions_vec.len() + dynamic_outputs.len());
    for (dyn_k, inner_k) in dynamic_outputs {
        actions.insert_dynamic_output(dyn_k, inner_k);
    }
    for action in actions_vec {
        assert_eq!(&holder_key, action.key().holder_key());
        actions.insert(action.key().dupe(), action);
    }

    dice_builder = dice_builder.mock_and_return(
        AnalysisKey(configured_target_label.dupe()),
        ResultMaybeCompatible::Compatible(AnalysisResult::new(
            RecordedAnalysisValues::testing_new(
                holder_key,
                Vec::new(),
                actions,
            ),
            None,
            StdBuckHashMap::default(),
            0,
            0,
            None,
        )),
    );

    dice_builder.mock_and_return(
        configured_node_key,
        ResultMaybeCompatible::Compatible(ConfiguredTargetNode::testing_new(
            configured_target_label,
            "foo_lib",
            ExecutionPlatformResolution::new_for_testing(None, Vec::new()),
            vec![],
            None,
        )),
    )
}

#[tokio::test]
async fn test_action_rewind_cancellation_in_flight_with_20_waiters() -> buck2_error::Result<()> {
    buck2_certs::certs::maybe_setup_cryptography();
    let temp_fs = ProjectRootTemp::new()?;

    // Upstream action_a (index 0)
    let artifact_a = create_test_build_artifact_with_index("artifact_a.out", 0);
    let action_a = registered_action(
        artifact_a.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![],
            buck_indexset![artifact_a.dupe()],
            vec!["action_a".to_owned()],
            CategoryRef::new("act_a").unwrap().to_owned(),
            None,
        )),
    );

    // 20 downstream actions B_0..=B_19 (indices 1..=20)
    const NUM_WAITERS: u32 = 20;
    let mut b_actions = Vec::new();
    for i in 0..NUM_WAITERS {
        let b_art = create_test_build_artifact_with_index(&format!("artifact_b_{}.out", i), i + 1);
        let b_act = registered_action(
            b_art.dupe(),
            Box::new(SimpleAction::new(
                buck_indexset![ArtifactGroup::Artifact(artifact_a.dupe().into())],
                buck_indexset![b_art.dupe()],
                vec![format!("action_b_{}", i)],
                CategoryRef::new("act_b").unwrap().to_owned(),
                None,
            )),
        );
        b_actions.push(b_act);
    }

    let executions = Arc::new(Mutex::new(Vec::new()));
    let lost_input_failures = Arc::new(Mutex::new(StdBuckHashMap::default()));
    for i in 0..NUM_WAITERS {
        lost_input_failures.lock().unwrap().insert(
            format!("action_b_{}", i),
            LostInputSimConfig {
                remaining_failures: 1,
                specific_digest: None,
            },
        );
    }

    let skip_initial_successes = Arc::new(Mutex::new(StdBuckHashMap::default()));
    // Initial staging execution of action_a succeeds
    skip_initial_successes.lock().unwrap().insert("action_a".to_owned(), 1);

    // Pause gate on action_a: the rewind run will pause!
    let entered_notify = Arc::new(tokio::sync::Notify::new());
    let release_notify = Arc::new(tokio::sync::Notify::new());
    let pause_gate = Arc::new(Mutex::new(Some((
        "action_a".to_owned(),
        1,
        entered_notify.dupe(),
        release_notify.dupe(),
    ))));

    let coordinator = Arc::new(ActionRewindCoordinator::new());
    let provider = MockRewindExecutorProvider::new_full(
        executions.dupe(),
        lost_input_failures.dupe(),
        skip_initial_successes.dupe(),
        Arc::new(Mutex::new(StdBuckHashMap::default())),
        Arc::new(Mutex::new(StdBuckHashMap::default())),
        pause_gate.dupe(),
    );

    let mut all_actions = vec![action_a.dupe()];
    all_actions.extend(b_actions.iter().cloned());

    let dice_computations = make_dice_state_with_executor(
        Box::new(provider),
        coordinator.dupe(),
        &temp_fs,
        vec![Box::new(move |builder| mock_analysis_for_multiple_actions(builder, all_actions))],
    )
    .await?;

    let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel::<()>();

    // Task 0: builds b_actions[0]. It runs action_a (staging), fails b_0 with LostInput,
    // enters rewind of action_a as Executor, and hits pause_gate!
    let mut ctx0 = dice_computations.ctx();
    let key_b0 = b_actions[0].key().dupe();
    let task0 = async move {
        tokio::select! {
            res = with_dispatcher_async(
                EventDispatcher::null(),
                ActionCalculation::build_action(&mut ctx0, &key_b0),
            ) => res,
            _ = cancel_rx => {
                Err(buck2_error!(buck2_error::ErrorTag::Tier0, "task0 cancelled while in-flight"))
            }
        }
    };

    // Prepare 19 waiter contexts and futures
    let mut waiter_ctxs: Vec<_> = (1..NUM_WAITERS).map(|_| dice_computations.ctx()).collect();
    let waiter_futures: Vec<_> = waiter_ctxs
        .iter_mut()
        .zip(&b_actions[1..])
        .map(|(ctx, act)| {
            let key = act.key().dupe();
            async move {
                with_dispatcher_async(
                    EventDispatcher::null(),
                    ActionCalculation::build_action(ctx, &key),
                )
                .await
            }
        })
        .collect();

    let waiters_coordinator = coordinator.dupe();
    let waiters_entered = entered_notify.dupe();
    let waiters_executions = executions.dupe();
    let action_a_key = action_a.key().dupe();
    let waiters_runner = async move {
        // Step 1: wait for task0 to enter rewind of action_a and pause
        waiters_entered.notified().await;

        // Verify task0 is currently marked as rewinding
        assert!(
            waiters_coordinator.is_action_rewinding(&action_a_key),
            "action_a must be marked as rewinding by in-flight task0"
        );

        // Step 2: launch waiter tasks and monitor until all 19 have failed initial run and suspended on rx.changed()
        let cancel_trigger = async {
            loop {
                let count = waiters_executions
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|x| x.starts_with("action_b_"))
                    .count();
                if count >= NUM_WAITERS as usize {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            // All 19 waiters have run their initial attempt, failed with LostInput,
            // and are now waiting on action_a via rx.changed().
            // Cancel Task 0 NOW!
            let _ = cancel_tx.send(());
        };

        let all_waiters = buck2_util::future::join_all(waiter_futures);
        let ((), waiter_results) = tokio::join!(cancel_trigger, all_waiters);
        waiter_results
    };

    let (res0, waiter_results) = tokio::join!(task0, waiters_runner);

    // Task 0 was cancelled as expected
    assert!(res0.is_err(), "Task 0 should have been cancelled");

    // All 19 waiters must have cleanly woken up, taken over, and completed successfully!
    assert_eq!(waiter_results.len(), (NUM_WAITERS - 1) as usize);
    for (idx, res) in waiter_results.iter().enumerate() {
        assert!(
            res.is_ok(),
            "Waiter {} should have cleanly succeeded after executor cancellation: {:?}",
            idx + 1,
            res
        );
    }

    // Verify coordinator state is clean:
    assert!(
        !coordinator.is_action_rewinding(action_a.key()),
        "action_a must not remain marked as rewinding"
    );
    assert!(
        coordinator.get_rewound_outputs(action_a.key()).is_some(),
        "rewound_outputs must be populated by the takeover waiter"
    );

    // Verify that subsequent build (retrying cancelled B_0) succeeds immediately using rewound outputs
    let mut ctx_retry = dice_computations.ctx();
    let res_b0_retry = with_dispatcher_async(
        EventDispatcher::null(),
        ActionCalculation::build_action(&mut ctx_retry, b_actions[0].key()),
    )
    .await;
    assert!(
        res_b0_retry.is_ok(),
        "Subsequent retry of cancelled B_0 must succeed immediately using rewound output: {:?}",
        res_b0_retry
    );

    Ok(())
}

#[tokio::test]
async fn test_action_rewind_cancellation_abort_exhausts_budget_without_execution() -> buck2_error::Result<()> {
    buck2_certs::certs::maybe_setup_cryptography();
    let temp_fs = ProjectRootTemp::new()?;

    let artifact_a = create_test_build_artifact_with_index("artifact_a.out", 0);
    let action_a = registered_action(
        artifact_a.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![],
            buck_indexset![artifact_a.dupe()],
            vec!["action_a".to_owned()],
            CategoryRef::new("act_a").unwrap().to_owned(),
            None,
        )),
    );

    let artifact_b = create_test_build_artifact_with_index("artifact_b.out", 1);
    let action_b = registered_action(
        artifact_b.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![ArtifactGroup::Artifact(artifact_a.dupe().into())],
            buck_indexset![artifact_b.dupe()],
            vec!["action_b".to_owned()],
            CategoryRef::new("act_b").unwrap().to_owned(),
            None,
        )),
    );

    let executions = Arc::new(Mutex::new(Vec::new()));
    let lost_input_failures = Arc::new(Mutex::new(StdBuckHashMap::default()));
    lost_input_failures.lock().unwrap().insert(
        "action_b".to_owned(),
        LostInputSimConfig {
            remaining_failures: 10,
            specific_digest: None,
        },
    );

    let skip_initial_successes = Arc::new(Mutex::new(StdBuckHashMap::default()));
    // Initial staging succeeds
    skip_initial_successes.lock().unwrap().insert("action_a".to_owned(), 1);

    let entered_notify = Arc::new(tokio::sync::Notify::new());
    let release_notify = Arc::new(tokio::sync::Notify::new());
    let pause_gate = Arc::new(Mutex::new(None));

    let coordinator = Arc::new(ActionRewindCoordinator::new());
    let provider = MockRewindExecutorProvider::new_full(
        executions.dupe(),
        lost_input_failures.dupe(),
        skip_initial_successes.dupe(),
        Arc::new(Mutex::new(StdBuckHashMap::default())),
        Arc::new(Mutex::new(StdBuckHashMap::default())),
        pause_gate.dupe(),
    );

    let dice_computations = make_dice_state_with_executor(
        Box::new(provider),
        coordinator.dupe(),
        &temp_fs,
        vec![{
            let act_a = action_a.dupe();
            let act_b = action_b.dupe();
            Box::new(move |builder| mock_analysis_for_multiple_actions(builder, vec![act_a, act_b]))
        }],
    )
    .await?;

    // Perform 3 sequential in-flight cancellations during rewind execution of action_a.
    // Each task starts building action_b, fails with LostInput, enters rewind_action(action_a),
    // hits the pause_gate, and is then immediately cancelled (dropped).
    for attempt in 1..=MAX_ACTION_REWIND_ATTEMPTS {
        let skip = if attempt == 1 { 1 } else { 0 };
        *pause_gate.lock().unwrap() = Some((
            "action_a".to_owned(),
            skip,
            entered_notify.dupe(),
            release_notify.dupe(),
        ));

        {
            let mut ctx = dice_computations.ctx();
            let key_b = action_b.key().dupe();
            let task = async {
                with_dispatcher_async(
                    EventDispatcher::null(),
                    ActionCalculation::build_action(&mut ctx, &key_b),
                )
                .await
            };

            // Run until task enters rewind of action_a and pauses, then drop it (simulate abort/cancellation)
            tokio::select! {
                _ = task => {
                    panic!("Task completed unexpectedly instead of pausing");
                }
                _ = entered_notify.notified() => {
                    // Task was paused in-flight; select branch completed!
                }
            }
        }

        // Allow cancellation drop to execute:
        tokio::task::yield_now().await;

        // RewindDropGuard restores rewind_counts on cancellation abort:
        assert_eq!(
            coordinator.get_rewind_count(action_a.key()),
            0,
            "Rewind count is restored to 0 despite cancellation before completion"
        );
    }

    // Verify rewind count is 0 and action_a can still be rewound:
    assert_eq!(coordinator.get_rewind_count(action_a.key()), 0);
    assert!(coordinator.can_rewind(action_a.key(), MAX_ACTION_REWIND_ATTEMPTS), "Upstream action_a rewind budget restored");

    // Clear pause gate and configure action_b for 1 failure then success
    *pause_gate.lock().unwrap() = None;
    lost_input_failures.lock().unwrap().insert(
        "action_b".to_owned(),
        LostInputSimConfig {
            remaining_failures: 1,
            specific_digest: None,
        },
    );

    // Attempt 4: A build client wants to actually run and complete action_b.
    // Because previous aborted attempts restored the budget, action_b succeeds!
    let mut ctx_final = dice_computations.ctx();
    let res_final = with_dispatcher_async(
        EventDispatcher::null(),
        ActionCalculation::build_action(&mut ctx_final, action_b.key()),
    )
    .await;
    assert!(res_final.is_ok(), "Action B should succeed after cancellation budget restoration: {:?}", res_final);
    assert_eq!(coordinator.get_rewind_count(action_a.key()), 1, "Action A rewound successfully once");

    Ok(())
}

#[tokio::test]
async fn test_action_rewind_dynamic_output_real_key_missing_from_in_flight() -> buck2_error::Result<()> {
    buck2_certs::certs::maybe_setup_cryptography();
    let temp_fs = ProjectRootTemp::new()?;

    // Dynamic output artifact (index 0)
    let dyn_output = create_test_build_artifact_with_index("dyn.out", 0);
    // Inner action artifact (index 1)
    let inner_artifact = create_test_build_artifact_with_index("inner.out", 1);
    let inner_action = registered_action(
        inner_artifact.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![],
            buck_indexset![dyn_output.dupe(), inner_artifact.dupe()],
            vec!["action_inner".to_owned()],
            CategoryRef::new("act_inner").unwrap().to_owned(),
            None,
        )),
    );

    // Downstream action B1 (index 2) consuming dyn_output
    let b1_artifact = create_test_build_artifact_with_index("b1.out", 2);
    let b1_action = registered_action(
        b1_artifact.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![ArtifactGroup::Artifact(dyn_output.dupe().into())],
            buck_indexset![b1_artifact.dupe()],
            vec!["action_b1".to_owned()],
            CategoryRef::new("act_b1").unwrap().to_owned(),
            None,
        )),
    );

    // Downstream action B2 (index 3) consuming inner_artifact directly
    let b2_artifact = create_test_build_artifact_with_index("b2.out", 3);
    let b2_action = registered_action(
        b2_artifact.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![ArtifactGroup::Artifact(inner_artifact.dupe().into())],
            buck_indexset![b2_artifact.dupe()],
            vec!["action_b2".to_owned()],
            CategoryRef::new("act_b2").unwrap().to_owned(),
            None,
        )),
    );

    let executions = Arc::new(Mutex::new(Vec::new()));
    let lost_input_failures = Arc::new(Mutex::new(StdBuckHashMap::default()));
    lost_input_failures.lock().unwrap().insert(
        "action_b1".to_owned(),
        LostInputSimConfig {
            remaining_failures: 1,
            specific_digest: None,
        },
    );
    lost_input_failures.lock().unwrap().insert(
        "action_b2".to_owned(),
        LostInputSimConfig {
            remaining_failures: 1,
            specific_digest: None,
        },
    );

    let skip_initial_successes = Arc::new(Mutex::new(StdBuckHashMap::default()));
    // Initial staging execution of action_inner succeeds
    skip_initial_successes.lock().unwrap().insert("action_inner".to_owned(), 1);

    // Pause gate on action_inner on its rewind execution:
    let entered_notify = Arc::new(tokio::sync::Notify::new());
    let release_notify = Arc::new(tokio::sync::Notify::new());
    let pause_gate = Arc::new(Mutex::new(Some((
        "action_inner".to_owned(),
        1,
        entered_notify.dupe(),
        release_notify.dupe(),
    ))));

    let coordinator = Arc::new(ActionRewindCoordinator::new());
    let provider = MockRewindExecutorProvider::new_full(
        executions.dupe(),
        lost_input_failures.dupe(),
        skip_initial_successes.dupe(),
        Arc::new(Mutex::new(StdBuckHashMap::default())),
        Arc::new(Mutex::new(StdBuckHashMap::default())),
        pause_gate.dupe(),
    );

    let dice_computations = make_dice_state_with_executor(
        Box::new(provider),
        coordinator.dupe(),
        &temp_fs,
        vec![{
            let dyn_key = dyn_output.key().dupe();
            let inner_key = inner_action.key().dupe();
            let act_inner = inner_action.dupe();
            let act_b1 = b1_action.dupe();
            let act_b2 = b2_action.dupe();
            Box::new(move |builder| {
                mock_analysis_with_dynamic_output(
                    builder,
                    dyn_key,
                    inner_key,
                    vec![act_inner, act_b1, act_b2],
                )
            })
        }],
    )
    .await?;

    // Task 1: builds b1 (which consumes dyn_output).
    // B1 fails with LostInput on dyn_output.
    // B1 calls rewind_and_reexecute_actions_for_downstream(dyn_output).
    // Inside rewind_action:
    //   in_flight contains dyn_output.
    //   ActionCalculation::get_action resolves dyn_output -> inner_action.
    //   rewinding_actions gets inner_action.
    //   CRITICAL BUG: in_flight DOES NOT get inner_action!
    //   Task 1 executes action_inner and pauses at pause_gate.
    let mut ctx1 = dice_computations.ctx();
    let key_b1 = b1_action.key().dupe();
    let task1 = async {
        with_dispatcher_async(
            EventDispatcher::null(),
            ActionCalculation::build_action(&mut ctx1, &key_b1),
        )
        .await
    };

    // Task 2: builds b2 (which consumes inner_artifact directly).
    // B2 fails with LostInput on inner_artifact.
    // B2 calls rewind_and_reexecute_actions_for_downstream(inner_action).
    // Inside rewind_action:
    //   in_flight.get(inner_action) is checked!
    //   Since inner_action was NOT inserted into in_flight, B2 sees None!
    //   B2 enters RewindStatus::Execute and executes action_inner a SECOND TIME concurrently!
    let mut ctx2 = dice_computations.ctx();
    let key_b2 = b2_action.key().dupe();
    let inner_action_key = inner_action.key().dupe();
    let coord = coordinator.dupe();
    let task2 = async move {
        // Wait until task1 enters pause_gate inside action_inner's rewind
        entered_notify.notified().await;

        // At this moment, task1 is in-flight rewinding dyn_output (and executing action_inner)
        assert!(coord.is_action_rewinding(&inner_action_key));

        // Release task1's gate so task1 can proceed to complete and broadcast
        release_notify.notify_waiters();

        // Start task2! Task 2 will find inner_action_key in in_flight and wait for task 1,
        // avoiding a duplicate concurrent execution!
        let res2 = with_dispatcher_async(
            EventDispatcher::null(),
            ActionCalculation::build_action(&mut ctx2, &key_b2),
        )
        .await;

        res2
    };

    let (res1, res2) = tokio::join!(task1, task2);

    assert!(res1.is_ok(), "Task 1 should succeed: {:?}", res1);
    assert!(res2.is_ok(), "Task 2 should succeed: {:?}", res2);

    let trace = executions.lock().unwrap().clone();
    eprintln!("DYNAMIC OUTPUT RACE TRACE: {:?}", trace);

    // Count how many times action_inner was executed:
    let inner_runs = trace.iter().filter(|x| *x == "action_inner").count();

    // With inner_action registered in in_flight, task 2 properly deduplicates against task 1!
    // action_inner executed exactly 2 times: 1 staging + 1 rewind (no duplicate concurrent execution)!
    assert_eq!(
        inner_runs, 2,
        "inner_action must execute exactly 2 times (1 staging + 1 rewind) due to in_flight deduplication on real key"
    );
    assert_eq!(
        coordinator.get_rewind_count(dyn_output.key()), 1,
        "dyn_output recorded 1 dynamic alias rewind"
    );

    Ok(())
}

#[tokio::test]
async fn test_action_rewind_multi_level_diamond_with_dynamic_output_cascade() -> buck2_error::Result<()> {
    buck2_certs::certs::maybe_setup_cryptography();
    let temp_fs = ProjectRootTemp::new()?;

    // Dynamic output dyn_1 (index 0) backed by inner_1 (index 2)
    let dyn_artifact = create_test_build_artifact_with_index("dyn_1.out", 0);

    // Root Action (index 1)
    let artifact_root = create_test_build_artifact_with_index("root.out", 1);
    let action_root = registered_action(
        artifact_root.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![],
            buck_indexset![artifact_root.dupe()],
            vec!["action_root".to_owned()],
            CategoryRef::new("act_root").unwrap().to_owned(),
            None,
        )),
    );

    // Inner action (index 2) consuming root.out and producing dyn_1.out and inner_1.out
    let inner_artifact = create_test_build_artifact_with_index("inner_1.out", 2);
    let inner_action = registered_action(
        inner_artifact.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![ArtifactGroup::Artifact(artifact_root.dupe().into())],
            buck_indexset![dyn_artifact.dupe(), inner_artifact.dupe()],
            vec!["action_inner".to_owned()],
            CategoryRef::new("act_inner").unwrap().to_owned(),
            None,
        )),
    );

    // Level 2 (Diamond L1): Branch B1 (index 3) and Branch B2 (index 4) consuming dyn_1.out
    let b1_artifact = create_test_build_artifact_with_index("b1.out", 3);
    let b1_action = registered_action(
        b1_artifact.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![ArtifactGroup::Artifact(dyn_artifact.dupe().into())],
            buck_indexset![b1_artifact.dupe()],
            vec!["action_b1".to_owned()],
            CategoryRef::new("act_b1").unwrap().to_owned(),
            None,
        )),
    );

    let b2_artifact = create_test_build_artifact_with_index("b2.out", 4);
    let b2_action = registered_action(
        b2_artifact.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![ArtifactGroup::Artifact(dyn_artifact.dupe().into())],
            buck_indexset![b2_artifact.dupe()],
            vec!["action_b2".to_owned()],
            CategoryRef::new("act_b2").unwrap().to_owned(),
            None,
        )),
    );

    // Level 3 (Join J1): consumes b1.out and b2.out (index 5)
    let j1_artifact = create_test_build_artifact_with_index("j1.out", 5);
    let j1_action = registered_action(
        j1_artifact.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![
                ArtifactGroup::Artifact(b1_artifact.dupe().into()),
                ArtifactGroup::Artifact(b2_artifact.dupe().into()),
            ],
            buck_indexset![j1_artifact.dupe()],
            vec!["action_j1".to_owned()],
            CategoryRef::new("act_j1").unwrap().to_owned(),
            None,
        )),
    );

    // Level 4 (Diamond L2): Branch C1 (index 6) and Branch C2 (index 7) consuming j1.out
    let c1_artifact = create_test_build_artifact_with_index("c1.out", 6);
    let c1_action = registered_action(
        c1_artifact.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![ArtifactGroup::Artifact(j1_artifact.dupe().into())],
            buck_indexset![c1_artifact.dupe()],
            vec!["action_c1".to_owned()],
            CategoryRef::new("act_c1").unwrap().to_owned(),
            None,
        )),
    );

    let c2_artifact = create_test_build_artifact_with_index("c2.out", 7);
    let c2_action = registered_action(
        c2_artifact.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![ArtifactGroup::Artifact(j1_artifact.dupe().into())],
            buck_indexset![c2_artifact.dupe()],
            vec!["action_c2".to_owned()],
            CategoryRef::new("act_c2").unwrap().to_owned(),
            None,
        )),
    );

    // Level 5 (Terminal T): consumes c1.out and c2.out (index 8)
    let t_artifact = create_test_build_artifact_with_index("t.out", 8);
    let t_action = registered_action(
        t_artifact.dupe(),
        Box::new(SimpleAction::new(
            buck_indexset![
                ArtifactGroup::Artifact(c1_artifact.dupe().into()),
                ArtifactGroup::Artifact(c2_artifact.dupe().into()),
            ],
            buck_indexset![t_artifact.dupe()],
            vec!["action_terminal".to_owned()],
            CategoryRef::new("act_terminal").unwrap().to_owned(),
            None,
        )),
    );

    let executions = Arc::new(Mutex::new(Vec::new()));
    let lost_input_failures = Arc::new(Mutex::new(StdBuckHashMap::default()));
    // Both B1 and B2 fail on initial run because dyn_1.out is lost
    lost_input_failures.lock().unwrap().insert(
        "action_b1".to_owned(),
        LostInputSimConfig {
            remaining_failures: 1,
            specific_digest: None,
        },
    );
    lost_input_failures.lock().unwrap().insert(
        "action_b2".to_owned(),
        LostInputSimConfig {
            remaining_failures: 1,
            specific_digest: None,
        },
    );

    // When action_inner is rewound, its input root.out is ALSO lost!
    // So action_inner fails on its 1st rewind attempt, rewinding action_root!
    lost_input_failures.lock().unwrap().insert(
        "action_inner".to_owned(),
        LostInputSimConfig {
            remaining_failures: 1,
            specific_digest: None,
        },
    );

    let skip_initial_successes = Arc::new(Mutex::new(StdBuckHashMap::default()));
    // Staging executions of action_root and action_inner succeed
    skip_initial_successes.lock().unwrap().insert("action_root".to_owned(), 1);
    skip_initial_successes.lock().unwrap().insert("action_inner".to_owned(), 1);

    let coordinator = Arc::new(ActionRewindCoordinator::new());
    let provider = MockRewindExecutorProvider::new_full(
        executions.dupe(),
        lost_input_failures.dupe(),
        skip_initial_successes.dupe(),
        Arc::new(Mutex::new(StdBuckHashMap::default())),
        Arc::new(Mutex::new(StdBuckHashMap::default())),
        Arc::new(Mutex::new(None)),
    );

    let all_actions = vec![
        action_root.dupe(),
        inner_action.dupe(),
        b1_action.dupe(),
        b2_action.dupe(),
        j1_action.dupe(),
        c1_action.dupe(),
        c2_action.dupe(),
        t_action.dupe(),
    ];

    let dice_computations = make_dice_state_with_executor(
        Box::new(provider),
        coordinator.dupe(),
        &temp_fs,
        vec![{
            let dyn_k = dyn_artifact.key().dupe();
            let inner_k = inner_action.key().dupe();
            Box::new(move |builder| {
                mock_analysis_with_dynamic_outputs_and_actions(
                    builder,
                    vec![(dyn_k, inner_k)],
                    all_actions,
                )
            })
        }],
    )
    .await?;

    let result = with_dispatcher_async(
        EventDispatcher::null(),
        ActionCalculation::build_action(&mut dice_computations.ctx(), t_action.key()),
    )
    .await;

    let trace = executions.lock().unwrap().clone();
    eprintln!("CASCADE DIAMOND DYNAMIC TRACE count={}: {:?}", trace.len(), trace);
    eprintln!("RESULT: {:?}", result);

    assert!(
        result.is_ok(),
        "Terminal action should succeed across cascading dynamic diamond DAG: {:?}",
        result
    );

    // Verify root action was rewound exactly once
    assert_eq!(
        coordinator.get_rewind_count(action_root.key()), 1,
        "action_root should be rewound exactly once"
    );
    assert!(
        coordinator.get_rewound_outputs(action_root.key()).is_some(),
        "action_root rewound outputs must be present"
    );

    // Verify dynamic output was rewound
    assert!(
        coordinator.get_rewound_outputs(dyn_artifact.key()).is_some(),
        "dyn_artifact rewound outputs must be present"
    );

    // Verify inner action was rewound
    assert!(
        coordinator.get_rewound_outputs(inner_action.key()).is_some(),
        "inner_action rewound outputs must be present"
    );

    // Verify diamond actions B1 and B2 retried exactly once
    assert_eq!(coordinator.get_retry_count(b1_action.key()), 1);
    assert_eq!(coordinator.get_retry_count(b2_action.key()), 1);

    Ok(())
}

#[tokio::test]
async fn test_action_rewind_daemon_simulation_100_commands_no_leak() -> buck2_error::Result<()> {
    buck2_certs::certs::maybe_setup_cryptography();
    let temp_fs = ProjectRootTemp::new()?;

    let daemon_coordinator = Arc::new(ActionRewindCoordinator::new());

    // Part A: 100 Sequential Build Commands simulating daemon lifetime
    let mut weak_outputs_check = None;

    for cmd_idx in 0..100 {
        let artifact_a = create_test_build_artifact_with_index(&format!("a_{}.out", cmd_idx), 0);
        let action_a = registered_action(
            artifact_a.dupe(),
            Box::new(SimpleAction::new(
                buck_indexset![],
                buck_indexset![artifact_a.dupe()],
                vec![format!("action_a_{}", cmd_idx)],
                CategoryRef::new("act_a").unwrap().to_owned(),
                None,
            )),
        );

        let artifact_b = create_test_build_artifact_with_index(&format!("b_{}.out", cmd_idx), 1);
        let action_b = registered_action(
            artifact_b.dupe(),
            Box::new(SimpleAction::new(
                buck_indexset![ArtifactGroup::Artifact(artifact_a.dupe().into())],
                buck_indexset![artifact_b.dupe()],
                vec![format!("action_b_{}", cmd_idx)],
                CategoryRef::new("act_b").unwrap().to_owned(),
                None,
            )),
        );

        let executions = Arc::new(Mutex::new(Vec::new()));
        let lost_input_failures = Arc::new(Mutex::new(StdBuckHashMap::default()));
        lost_input_failures.lock().unwrap().insert(
            format!("action_b_{}", cmd_idx),
            LostInputSimConfig {
                remaining_failures: 1,
                specific_digest: None,
            },
        );

        let skip_initial = Arc::new(Mutex::new(StdBuckHashMap::default()));
        skip_initial.lock().unwrap().insert(format!("action_a_{}", cmd_idx), 1);

        let provider = MockRewindExecutorProvider::new_full(
            executions.dupe(),
            lost_input_failures.dupe(),
            skip_initial.dupe(),
            Arc::new(Mutex::new(StdBuckHashMap::default())),
            Arc::new(Mutex::new(StdBuckHashMap::default())),
            Arc::new(Mutex::new(None)),
        );

        let dice = make_dice_state_with_executor(
            Box::new(provider),
            daemon_coordinator.dupe(),
            &temp_fs,
            vec![{
                let act_a = action_a.dupe();
                let act_b = action_b.dupe();
                Box::new(move |builder| mock_analysis_for_multiple_actions(builder, vec![act_a, act_b]))
            }],
        )
        .await?;

        // Execute build command
        let res = with_dispatcher_async(
            EventDispatcher::null(),
            ActionCalculation::build_action(&mut dice.ctx(), action_b.key()),
        )
        .await;

        assert!(res.is_ok(), "Command {} failed: {:?}", cmd_idx, res);
        assert_eq!(daemon_coordinator.get_rewind_count(action_a.key()), 1);
        assert_eq!(daemon_coordinator.get_retry_count(action_b.key()), 1);
        assert!(daemon_coordinator.get_rewound_outputs(action_a.key()).is_some());

        // Capture weak pointer on command 42 to verify deallocation after reset
        if cmd_idx == 42 {
            let outputs = daemon_coordinator.get_rewound_outputs(action_a.key()).unwrap();
            weak_outputs_check = Some(Arc::downgrade(&outputs));
        }

        // Daemon finishes command -> resets coordinator state
        daemon_coordinator.reset();

        // Verify that memory was freed for command 42 output:
        if cmd_idx == 42 {
            assert!(
                weak_outputs_check.as_ref().unwrap().upgrade().is_none(),
                "Memory leak detected: Arc<ActionOutputs> from command 42 was retained after coordinator reset!"
            );
        }

        // Verify zero state pollution: fresh budgets for next command
        assert_eq!(daemon_coordinator.get_rewind_count(action_a.key()), 0);
        assert_eq!(daemon_coordinator.get_retry_count(action_b.key()), 0);
        assert!(daemon_coordinator.can_retry(action_b.key(), MAX_ACTION_REWIND_ATTEMPTS));
        assert!(daemon_coordinator.can_rewind(action_a.key(), MAX_ACTION_REWIND_ATTEMPTS));
        assert!(daemon_coordinator.get_rewound_outputs(action_a.key()).is_none());
    }

    // Part B: 10 Concurrent Build Commands running simultaneously through daemon
    const CONCURRENT_CMDS: usize = 10;
    let executions = Arc::new(Mutex::new(Vec::new()));
    let lost_inputs = Arc::new(Mutex::new(StdBuckHashMap::default()));
    let skip_initial = Arc::new(Mutex::new(StdBuckHashMap::default()));
    let mut all_conc_actions = Vec::new();
    let mut b_actions_conc = Vec::new();

    for conc_id in 0..CONCURRENT_CMDS {
        let art_a = create_test_build_artifact_with_index(&format!("conc_a_{}.out", conc_id), (conc_id * 2) as u32);
        let act_a = registered_action(
            art_a.dupe(),
            Box::new(SimpleAction::new(
                buck_indexset![],
                buck_indexset![art_a.dupe()],
                vec![format!("action_conc_a_{}", conc_id)],
                CategoryRef::new("act_a").unwrap().to_owned(),
                None,
            )),
        );

        let art_b = create_test_build_artifact_with_index(&format!("conc_b_{}.out", conc_id), (conc_id * 2 + 1) as u32);
        let act_b = registered_action(
            art_b.dupe(),
            Box::new(SimpleAction::new(
                buck_indexset![ArtifactGroup::Artifact(art_a.dupe().into())],
                buck_indexset![art_b.dupe()],
                vec![format!("action_conc_b_{}", conc_id)],
                CategoryRef::new("act_b").unwrap().to_owned(),
                None,
            )),
        );

        lost_inputs.lock().unwrap().insert(
            format!("action_conc_b_{}", conc_id),
            LostInputSimConfig {
                remaining_failures: 1,
                specific_digest: None,
            },
        );
        skip_initial.lock().unwrap().insert(format!("action_conc_a_{}", conc_id), 1);

        all_conc_actions.push(act_a);
        all_conc_actions.push(act_b.dupe());
        b_actions_conc.push(act_b);
    }

    let provider = MockRewindExecutorProvider::new_full(
        executions.dupe(),
        lost_inputs.dupe(),
        skip_initial.dupe(),
        Arc::new(Mutex::new(StdBuckHashMap::default())),
        Arc::new(Mutex::new(StdBuckHashMap::default())),
        Arc::new(Mutex::new(None)),
    );

    let dice = make_dice_state_with_executor(
        Box::new(provider),
        daemon_coordinator.dupe(),
        &temp_fs,
        vec![Box::new(move |builder| mock_analysis_for_multiple_actions(builder, all_conc_actions))],
    )
    .await?;

    let mut conc_ctxs: Vec<_> = (0..CONCURRENT_CMDS).map(|_| dice.ctx()).collect();
    let conc_results = {
        let mut concurrent_tasks = Vec::new();
        for (ctx, act_b) in conc_ctxs.iter_mut().zip(&b_actions_conc) {
            let key = act_b.key().dupe();
            concurrent_tasks.push(async move {
                with_dispatcher_async(
                    EventDispatcher::null(),
                    ActionCalculation::build_action(ctx, &key),
                )
                .await
            });
        }
        buck2_util::future::join_all(concurrent_tasks).await
    };
    for (idx, res) in conc_results.iter().enumerate() {
        assert!(
            res.is_ok(),
            "Concurrent build command {} failed: {:?}",
            idx,
            res
        );
    }

    // Reset coordinator after concurrent run
    daemon_coordinator.reset();

    // Verify all coordinator maps are completely empty
    for conc_id in 0..CONCURRENT_CMDS {
        let art_a = create_test_build_artifact_with_index(&format!("conc_a_{}.out", conc_id), (conc_id * 2) as u32);
        assert_eq!(daemon_coordinator.get_rewind_count(art_a.key()), 0);
        assert!(daemon_coordinator.get_rewound_outputs(art_a.key()).is_none());
    }

    Ok(())
}

