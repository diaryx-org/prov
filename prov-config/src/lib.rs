//! Pure workspace policy and codec types.
//!
//! This crate deliberately contains no filesystem discovery or pointer
//! resolution. It describes, parses, serializes, and diagnoses workspace
//! policy values; the `prov` crate applies that policy to a mutable workspace.

mod textdist;

pub mod config;
pub mod now;
pub mod upgrade;
pub mod vocabulary;

use prov_graph::meta::Mapping;
use prov_graph::meta::Value;

pub use config::{
    About, ActorBinding, ConfigIssue, ConfigIssueKind, ConfirmationBinding, FIELD_TYPES, FieldSpec,
    Fixity, IdStorage, OpenClosed, PAYLOAD_TYPE, ROOT_CONFIG_KEY, RelationDef, RelationStyleConfig,
    SPEC_VERSION, Stamp, WorkspaceConfig, diagnose, field_type_as_config_str,
    field_type_from_config_str, is_valid_scope_path, is_valid_workspace_id,
    metadata_format_from_str, metadata_format_str, spec_ahead,
};
pub use now::Now;
pub use upgrade::{ConfigEdit, upgrade};
pub use vocabulary::{Term, Vocabulary};

/// The closest live vocabulary term, if it is within the policy's typo
/// threshold. Kept as a policy-level operation so callers do not need access
/// to the crate-private edit-distance implementation.
pub fn nearest_vocabulary_term(key: &str, candidates: &[String]) -> Option<String> {
    textdist::nearest_owned(key, candidates)
}

/// Recursively overlay `overlay` onto `base`: a mapping-valued key present in both
/// merges key-by-key; every other key is replaced. The deep counterpart of
/// `Mapping::extend`, so `references: { notation }` in one config home and
/// `references: { target }` in the other combine rather than clobber.
pub fn deep_merge(base: &mut Mapping, overlay: &Mapping) {
    for (key, value) in overlay {
        match (base.get_mut(key), value) {
            (Some(Value::Mapping(base_inner)), Value::Mapping(overlay_inner)) => {
                deep_merge(base_inner, overlay_inner);
            }
            _ => {
                base.insert(key.clone(), value.clone());
            }
        }
    }
}

/// Whether two strings are within the typo threshold used by diagnostics.
pub fn vocabulary_terms_near(a: &str, b: &str) -> bool {
    (1..=2).contains(&textdist::levenshtein(a, b))
}

/// The edit distance when two vocabulary-like strings are near enough to be
/// considered a typo.
pub fn vocabulary_distance(a: &str, b: &str) -> Option<usize> {
    let distance = textdist::levenshtein(a, b);
    (1..=2).contains(&distance).then_some(distance)
}
