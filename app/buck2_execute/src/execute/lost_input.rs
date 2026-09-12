/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use allocative::Allocative;
use buck2_error::TypedContext;
use remote_execution::TCode;

use crate::re::error::RemoteExecutionError;

/// An error representing a missing input in CAS (evicted or not uploaded).
/// When an action fails with this error, Buck2 can rewind the DAG to re-run
/// the upstream action that produced the missing artifact.
#[derive(Allocative, Debug, Clone, buck2_error::Error, PartialEq, Eq)]
#[error("Lost input error (missing from CAS): {}{}", .message, .digest.as_ref().map(|d| format!(" (digest: {})", d)).unwrap_or_default())]
#[buck2(tag = ReNotFound)]
pub struct LostInputError {
    pub message: String,
    pub digest: Option<String>,
}

impl TypedContext for LostInputError {
    fn eq(&self, other: &dyn TypedContext) -> bool {
        match (other as &dyn std::any::Any).downcast_ref::<Self>() {
            Some(right) => self == right,
            None => false,
        }
    }

    fn display(&self) -> Option<String> {
        Some(format!("{self}"))
    }
}

/// Check whether an error represents a lost CAS input.
pub fn is_lost_input_error(err: &buck2_error::Error) -> bool {
    if err.find_typed_context::<LostInputError>().is_some() {
        return true;
    }
    if let Some(re_err) = err.find_typed_context::<RemoteExecutionError>() {
        if is_lost_input_code_and_message(re_err.code, &re_err.message) {
            return true;
        }
    }
    let s = format!("{:#}", err);
    is_lost_input_message(&s)
}

/// Check whether a gRPC code and message indicate a lost CAS input.
pub fn is_lost_input_code_and_message(code: TCode, message: &str) -> bool {
    code == TCode::NOT_FOUND || is_lost_input_message(message)
}

/// Check whether an error message contains indicators of missing CAS digests/inputs.
pub fn is_lost_input_message(message: &str) -> bool {
    let lower = message.to_lowercase();
    lower.contains("missing digest")
        || lower.contains("digest not found")
        || lower.contains("blobs not found")
        || lower.contains("blob not found")
        || lower.contains("missing blob")
        || lower.contains("missing input")
        || lower.contains("lost input")
        || lower.contains("lostinput")
        || lower.contains("not_found")
        || (lower.contains("not found")
            && (lower.contains("cas")
                || lower.contains("digest")
                || lower.contains("blob")
                || lower.contains("action_digest")
                || lower.contains("tree")))
        || lower.contains("outmiss")
}

/// Parse a missing digest hash from an error message if present.
pub fn parse_digest_from_error_message(message: &str) -> Option<String> {
    let words: Vec<&str> = message
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '/' || c == '-' || c == '_'))
        .filter(|w| !w.is_empty())
        .collect();

    for word in words {
        // Formats like "abc123.../456"
        let candidate = if let Some((hash, _)) = word.split_once('/') {
            hash
        } else {
            word
        };
        // 64-character (SHA-256 / BLAKE3) or 40-character (SHA-1) hex digests
        if (candidate.len() == 64 || candidate.len() == 40)
            && candidate.chars().all(|c| c.is_ascii_hexdigit())
        {
            return Some(candidate.to_ascii_lowercase());
        }
    }
    None
}

/// Extract the lost input digest from a buck2_error::Error if available.
pub fn extract_lost_input_digest(err: &buck2_error::Error) -> Option<String> {
    if let Some(lost) = err.find_typed_context::<LostInputError>() {
        if let Some(ref d) = lost.digest {
            return Some(d.clone());
        }
    }
    let s = format!("{:#}", err);
    parse_digest_from_error_message(&s)
}

/// Convert any error into a LostInputError with extracted digest.
pub fn to_lost_input_error(err: &buck2_error::Error) -> buck2_error::Error {
    let digest = extract_lost_input_digest(err);
    let lost_err = LostInputError {
        message: format!("{err:#}"),
        digest,
    };
    buck2_error::Error::from(lost_err.clone()).context(lost_err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_lost_input_classification() {
        let msg = "NotFound: Digest 6b86b273ff34fce19d6b804eff5a3f5747ada4eaa22f1d49c01e52ddb7875b4b/123 not found in CAS";
        assert!(is_lost_input_message(msg));
        assert_eq!(
            parse_digest_from_error_message(msg),
            Some("6b86b273ff34fce19d6b804eff5a3f5747ada4eaa22f1d49c01e52ddb7875b4b".to_owned())
        );

        let msg2 = "gRPC status: NOT_FOUND: Blobs not found: [da39a3ee5e6b4b0d3255bfef95601890afd80709/0]";
        assert!(is_lost_input_message(msg2));
        assert_eq!(
            parse_digest_from_error_message(msg2),
            Some("da39a3ee5e6b4b0d3255bfef95601890afd80709".to_owned())
        );

        let msg3 = "Compilation error in file.cpp: syntax error";
        assert!(!is_lost_input_message(msg3));
        assert_eq!(parse_digest_from_error_message(msg3), None);
    }
}
