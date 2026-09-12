/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use buck2_core::fs::project_rel_path::ProjectRelativePathBuf;
use buck2_execute::execute::request::OutputType;

use crate::actions::execute::action_executor::ActionOutputs;

/// This type intentionally does not implement `std::error::Error`. That's because it represents an
/// "incomplete" error - it needs more information like the command results, action keys, etc.
/// before it can be turned into a `buck2_build_api::actions::error::ActionError`.
#[derive(Debug)]
pub enum ExecuteError {
    MissingOutputs {
        declared: Vec<ProjectRelativePathBuf>,
    },
    MismatchedOutputs {
        declared: Vec<ProjectRelativePathBuf>,
        real: Vec<ProjectRelativePathBuf>,
    },
    WrongOutputType {
        path: ProjectRelativePathBuf,
        declared: OutputType,
        real: OutputType,
    },
    Error {
        error: buck2_error::Error,
    },
    CommandExecutionError {
        action_outputs: ActionOutputs,
        error: Option<buck2_error::Error>,
    },
}

impl ExecuteError {
    pub fn is_lost_input(&self) -> bool {
        match self {
            Self::Error { error } => buck2_execute::execute::lost_input::is_lost_input_error(error),
            Self::CommandExecutionError {
                error: Some(error), ..
            } => buck2_execute::execute::lost_input::is_lost_input_error(error),
            _ => false,
        }
    }

    pub fn as_lost_input(&self) -> Option<buck2_execute::execute::lost_input::LostInputError> {
        let err = match self {
            Self::Error { error } => Some(error),
            Self::CommandExecutionError {
                error: Some(error), ..
            } => Some(error),
            _ => None,
        }?;
        if let Some(lost) =
            err.find_typed_context::<buck2_execute::execute::lost_input::LostInputError>()
        {
            return Some((*lost).clone());
        }
        if buck2_execute::execute::lost_input::is_lost_input_error(err) {
            let digest = buck2_execute::execute::lost_input::extract_lost_input_digest(err);
            return Some(buck2_execute::execute::lost_input::LostInputError {
                message: format!("{:#}", err),
                digest,
            });
        }
        None
    }
}

impl From<buck2_error::Error> for ExecuteError {
    fn from(error: buck2_error::Error) -> Self {
        Self::Error { error }
    }
}
