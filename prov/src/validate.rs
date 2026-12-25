//! Validation — integrity findings over the workspace graph, from a root.
//!
//! The sleeper feature (DESIGN §8): walk the spanning tree and report every
//! violated invariant as a [`Finding`] — data, not a panic.
//!
//! Findings are a **view** over [`prov_graph::graph`]'s census
//! ([`Workspace::census`]): every forward link the walk resolves becomes a
//! finding when it fails to resolve cleanly, joined with the structural
//! findings (unreadable document, duplicate containment, missing inverse) the
//! same walk raises from traversal state. See `graph`'s module doc for why the
//! census is ground truth and everything here is downstream of it.
//! [`Workspace::check`] is the findings view. The checks:
//!
//! - **broken link** — a path target (in a relation or a wikilink) that
//!   resolves to nothing on disk;
//! - **case mismatch** — a target that only resolves because the filesystem is
//!   case-insensitive (`docs/design.md` vs `docs/DESIGN.md`): works on macOS,
//!   breaks on Linux. Caught by comparing exact directory listings;
//! - **cycle / duplicate containment** — a spanning target already visited
//!   (the spanning relation must be a single-parent tree);
//! - **missing inverse** — a spanning child whose inverse field (`part_of`)
//!   does not point back at its parent;
//! - **missing containment** — the mirror of it: a document nothing reaches
//!   whose `part_of` names a parent that does not list it, which is how a whole
//!   unlinked subtree becomes visible to a walk that by construction cannot
//!   reach it;
//! - **malformed / dangling ID** — a `id:<id>` reference (in a relation
//!   or a wikilink) that fails its check character, or that no live registry
//!   entry resolves;
//! - **unreadable** — a document that exists but cannot be read or parsed.
//!
//! External targets (URLs, `mailto:`) are never checked.
//!
//! **What is deliberately not here.** A finding says what is wrong; it carries
//! no opinion about what to do about it. Repairs live one layer downstream in
//! [`remedy`](crate::remedy) — [`Fix`](crate::remedy::Fix),
//! [`Remedy`](crate::remedy::Remedy), and
//! [`apply_fix`](crate::workspace::Workspace::apply_fix) — for the same reason
//! `graph` stays ignorant of `Finding`: a finding is a *statement*, and most
//! statements admit several defensible answers. Nothing in this module knows
//! how to change a document, and that is what keeps it a view.

use std::collections::BTreeSet;

use prov_graph::hash::FastSet;
use std::fmt;
use std::path::{Path, PathBuf};

use crate::workspace::Workspace;
use fig::ExtKind;
use fig_schema::FieldType;
use prov_graph::content::ContentFormat;
use prov_graph::error::{Error, Result};
use prov_graph::field::{FieldPath, strings_at};
use prov_graph::graph::{
    CensusEntry, LinkSite, Resolution, StructuralFact, Target, Walk, reachable_set,
};
use prov_graph::identity::Id;
use prov_graph::link::{self, Link};
use prov_store::fs::Storage;
use prov_store::index::IndexStore;

/// The integrity finding a census entry represents when its target failed to
/// resolve cleanly — `None` for a link that resolves.
///
/// A free function rather than a method because [`CensusEntry`] belongs to
/// `prov-graph`, which deliberately knows nothing of [`Finding`]: the walk
/// reports what it saw, and naming it is this module's job. The orphan rule
/// enforcing that is the boundary working, not fighting it.
fn finding_for(entry: &CensusEntry) -> Option<Finding> {
    let doc = entry.source.clone();
    let site = entry.site.clone();
    let target = entry.target_text.clone();
    {
        match &entry.resolution {
            Resolution::CaseMismatch { actual, .. } => Some(Finding::CaseMismatch {
                doc,
                site,
                target,
                actual: actual.clone(),
            }),
            Resolution::Broken => Some(Finding::BrokenLink { doc, site, target }),
            Resolution::MalformedId => Some(Finding::MalformedId { doc, site, target }),
            Resolution::DanglingId { id, tombstoned } => Some(Finding::DanglingId {
                doc,
                site,
                target,
                id: id.clone(),
                tombstoned: *tombstoned,
            }),
            Resolution::AmbiguousAlias { name, candidates } => Some(Finding::AmbiguousAlias {
                doc,
                site,
                name: name.clone(),
                candidates: candidates.clone(),
            }),
            // `Foreign` sits with the resolutions that produce nothing, not
            // with the ones that produce a finding: prov has no evidence about
            // a workspace it cannot see, and a link reported broken on no
            // evidence is a false positive the host would have to filter back
            // out (see `Resolution::Foreign`).
            //
            // `SameDocument` is there for the same reason, one level down: `#3`
            // addresses a place inside this document, and prov does not read a
            // document's internal address space, so it has no evidence about
            // whether that place exists either.
            Resolution::Path(_)
            | Resolution::Id { .. }
            | Resolution::External
            | Resolution::SameDocument
            | Resolution::Foreign { .. } => None,
        }
    }
}

/// The walk's [`StructuralFact`]s, named. Each variant here is exactly the
/// fact the walk observed — a document that would not load, a single-parent
/// invariant broken, and so on — so this is a relabeling, not a judgment call:
/// `graph` stays ignorant of `Finding` (see the module doc at
/// [`prov_graph::graph`]) and `validate` supplies the one vocabulary a report is
/// written in.
impl From<StructuralFact> for Finding {
    fn from(fact: StructuralFact) -> Self {
        match fact {
            StructuralFact::Unreadable { doc, error } => Finding::Unreadable { doc, error },
            StructuralFact::IdMismatch {
                doc,
                frontmatter,
                registry,
            } => Finding::IdMismatch {
                doc,
                frontmatter,
                registry,
            },
            StructuralFact::UnregisteredId { doc, frontmatter } => {
                Finding::UnregisteredId { doc, frontmatter }
            }
            StructuralFact::UnstampedId { doc, registry } => Finding::UnstampedId { doc, registry },
            StructuralFact::DuplicateContainment { doc, target } => {
                Finding::DuplicateContainment { doc, target }
            }
            StructuralFact::MissingInverse {
                doc,
                child,
                inverse,
            } => Finding::MissingInverse {
                doc,
                child,
                inverse,
            },
            StructuralFact::CaseMismatch {
                doc,
                site,
                target,
                actual,
            } => Finding::CaseMismatch {
                doc,
                site,
                target,
                actual,
            },
            StructuralFact::BrokenLink { doc, site, target } => {
                Finding::BrokenLink { doc, site, target }
            }
            StructuralFact::ManifestConflict { doc } => Finding::ManifestConflict { doc },
        }
    }
}

/// How much a finding claims — whether the workspace has broken a promise, or
/// has drifted from one it still keeps. [`Finding::severity`] is the judgement,
/// made once here so that every consumer inherits it rather than keeping a
/// list of kinds that happens to agree with the CLI's.
///
/// The line is drawn by what the workspace *says* about itself. A document
/// that lists a child, links a target, records a checksum or declares a setting
/// has made a claim, and a finding that the claim is not so is an
/// [`Error`](Severity::Error). A finding where every claim still holds — the
/// link resolves, just not on a case-sensitive disk; the id resolves, and its
/// label is stale; the value is legal in an open vocabulary and spelled unlike
/// its neighbours — is a [`Warning`](Severity::Warning): advice, or drift, and
/// nothing a reader will be misled by.
///
/// Severity says nothing about whether a repair exists or how safe it is. That
/// is the repair's own [`Warrant`](crate::remedy::Warrant): a warning may offer
/// only a judgment call (`TermNearMiss`), and an error may offer a derived one
/// (`MissingInverse`), so the two axes are kept apart on purpose.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    /// Something has drifted or is being advised against, and no claim the
    /// workspace makes is false.
    Warning,
    /// A claim the workspace makes is not so: a link resolves to nothing, a
    /// document is unreachable or unreadable, a checksum disagrees with the
    /// bytes, a setting is not in effect.
    Error,
}

impl Severity {
    /// The stable lowercase name — `error`, `warning` — for a report.
    pub fn as_str(self) -> &'static str {
        match self {
            Severity::Error => "error",
            Severity::Warning => "warning",
        }
    }
}

impl fmt::Display for Severity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One integrity finding. `doc` is always the document that *declares* the
/// problem (workspace-relative); `site` is where in it the offending link sits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Finding {
    /// `target` (written at `site`) resolves to nothing on disk.
    BrokenLink {
        doc: PathBuf,
        site: LinkSite,
        target: String,
    },
    /// `target` only resolves case-insensitively; the exact on-disk name is
    /// `actual`. Portable workspaces need the exact name.
    CaseMismatch {
        doc: PathBuf,
        site: LinkSite,
        target: String,
        actual: String,
    },
    /// A spanning target that was already reached — a containment cycle or a
    /// second parent, either of which breaks the single-parent spanning tree.
    DuplicateContainment { doc: PathBuf, target: String },
    /// A spanning child whose inverse field does not link back to `doc`.
    MissingInverse {
        doc: PathBuf,
        child: PathBuf,
        inverse: String,
    },
    /// A document that exists but could not be read or parsed.
    Unreadable { doc: PathBuf, error: String },
    /// A `id:<id>` reference whose ID fails the shape/check-character
    /// test — almost certainly a typo, caught before it dangles silently.
    MalformedId {
        doc: PathBuf,
        site: LinkSite,
        target: String,
    },
    /// A well-formed `id:<id>` reference with no live registry entry.
    /// `tombstoned` distinguishes "that document was deleted" from "this ID
    /// was never issued here" (an out-of-band reference the registry has not
    /// reconciled — DESIGN §4's known hazard). `target` is the reference
    /// exactly as written (`id:<id>`, a qualified `id:<ws>/<id>`, or the
    /// legacy `colophon:<id>`) — the handle a repair addresses the entry by.
    DanglingId {
        doc: PathBuf,
        site: LinkSite,
        target: String,
        id: Id,
        tombstoned: bool,
    },
    /// A nominal (alias) reference whose name several documents claim, so it
    /// cannot resolve to one — the fallible edge of title-based linking.
    /// `candidates` are the documents that share the name, sorted.
    AmbiguousAlias {
        doc: PathBuf,
        site: LinkSite,
        name: String,
        candidates: Vec<PathBuf>,
    },
    /// An **id-addressed** link (`[label](id:…)`) whose display `label` no longer
    /// matches the current `title` of the document it resolves to — the target was
    /// retitled out of band (another editor, a merge) without the label following.
    /// `expected` is the target's current title; `actual` is the stale label;
    /// `target` is the link exactly as written. Only id links are flagged: their
    /// label is decorative (the id is the real reference), so a divergence is
    /// almost certainly staleness — a path link's label may be an intentional
    /// custom name. Auto-fixable by relabeling
    /// ([`Fix::RelabelLink`](crate::remedy::Fix::RelabelLink)); the in-app
    /// path keeps labels fresh via [`Workspace::retitle`](crate::Workspace::retitle),
    /// so this catches only what changed behind prov's back.
    StaleLabel {
        doc: PathBuf,
        site: LinkSite,
        target: String,
        expected: String,
        actual: String,
    },
    /// A document's self-stored `id` frontmatter disagrees with the registry —
    /// the portable shadow copy and the registry entry have drifted (an
    /// out-of-band edit or move). `frontmatter` is the ID the document claims;
    /// `registry` is the ID the registry records for this path, or `None` when
    /// the registry instead assigns the claimed ID to a *different* document. A
    /// reconcile hazard specific to frontmatter storage (DESIGN §5).
    IdMismatch {
        doc: PathBuf,
        frontmatter: Id,
        registry: Option<Id>,
    },
    /// A document carries a self-stored `id` the registry has no record of — the
    /// portable shadow got ahead of the cache (a document copied in with its
    /// `id`, or a registry rebuilt from a stale snapshot). Reconcilable by
    /// adopting the id into the registry.
    UnregisteredId { doc: PathBuf, frontmatter: Id },
    /// The registry holds an id for a document that does not carry it — the
    /// inverse of [`UnregisteredId`](Finding::UnregisteredId), and raised only
    /// under a stamping mode ([`IdStorage::stamps_frontmatter`], DESIGN §5),
    /// where every document is meant to be self-describing. Raised for a
    /// workspace converted from registry-only storage, and for any document
    /// whose `id` was stripped out of band.
    ///
    /// It is the finding that makes the conversion mechanical: `check` names
    /// every unstamped document, and [`Fix::SetId`](crate::remedy::Fix::SetId)
    /// writes the registry's id into
    /// each one — the registry is the authority here, since it is the home the
    /// id has had all along.
    ///
    /// [`IdStorage::stamps_frontmatter`]: crate::config::IdStorage::stamps_frontmatter
    UnstampedId { doc: PathBuf, registry: Id },
    /// A content document that exists on disk but nothing reachable from the
    /// checked root links to it — the self-describing structure silently omits
    /// it. The onboarding signal (DESIGN §8): a folder of notes that predates the
    /// workspace, or a file that fell out of the tree.
    ///
    /// Repaired by adopting it under a parent, and `root` is why the finding
    /// carries two paths instead of one: the *nearest* container above the orphan
    /// is usually the right home, but a workspace whose root has no children yet
    /// declares no spanning relation and so answers no structural test for being
    /// one. Only the pass that walked the tree knows which document it walked
    /// *from*, so it records it — leaving the root always offered as the home
    /// of last resort.
    Orphan { doc: PathBuf, root: PathBuf },
    /// A document nothing reaches that *names its own parent* — its inverse
    /// (`part_of`) points at a document the workspace does reach, and that
    /// document does not list it back. The mirror of
    /// [`MissingInverse`](Finding::MissingInverse), which is the same broken
    /// pair seen from the parent's side.
    ///
    /// This is the finding that lets `check` see a **disconnected island**.
    /// [`Orphan`](Finding::Orphan) is reachability-bounded (DESIGN §8) and so
    /// cannot be: an unlinked directory is never scanned, so the whole subtree
    /// under it — however well-linked internally, however large — produces no
    /// finding at all, and `check` reports clean precisely *because* it cannot
    /// see it. A document's own `part_of` is the one piece of evidence that
    /// survives that bound, because it is written down in the island rather than
    /// in the tree: a file that says which parent it belongs to is workspace
    /// content that lost a forward link, not a vendored copy or a nested
    /// workspace that never claimed membership.
    ///
    /// Only the island's **entry point** is reported. Its interior — every
    /// document whose parent does list it — is left alone, because writing the
    /// one missing entry makes the entire subtree reachable and every ordinary
    /// pass then sees it. So a 400-note folder is one finding and one repair,
    /// not four hundred of each.
    MissingContainment { doc: PathBuf, parent: PathBuf },
    /// A document's stored content checksum no longer matches its bytes — the
    /// bit-rot signal (fixity). `recorded` is the hash on file; `actual` is what
    /// the bytes hash to now. Unlike a broken link there is nothing to re-point:
    /// the finding asks whether the change was *intended* (an out-of-band edit →
    /// re-stamp) or *corruption* (→ restore from backup), a judgment prov
    /// surfaces rather than makes.
    FixityMismatch {
        doc: PathBuf,
        recorded: String,
        actual: String,
    },
    /// A file a document owns through a `type: payload` field no longer hashes
    /// to the `content_hash` recorded beside it —
    /// [`FixityMismatch`](Finding::FixityMismatch) for a row rather than a sidecar.
    /// Filed against `doc`, the document that made the claim, at `address`, where
    /// the checksum is written (`attachments[0].content_hash`), because that
    /// is what a repair rewrites; `payload` is the file it covers.
    PayloadFixityMismatch {
        doc: PathBuf,
        address: String,
        payload: PathBuf,
        recorded: String,
        actual: String,
    },
    /// Two `type: payload` values own one file. A payload is moved and
    /// deleted with its owner, so two owners would each take it somewhere
    /// the other does not expect. `doc` at `address` is the second owner the
    /// walk met, `owner` at `owner_address` the first; either may be the same
    /// document.
    ///
    /// **Diagnosis only.** The repairs — drop one row, or give the file a
    /// sidecar of its own that both documents link to — say different things
    /// about the file, and are not prov's to pick between. Any number of
    /// documents may still *link* to an owned file.
    PayloadOwnedTwice {
        doc: PathBuf,
        address: String,
        payload: PathBuf,
        owner: PathBuf,
        owner_address: String,
    },
    /// Documents carrying a `content_hash` of their **own body** — the coverage
    /// the retired `fixity: all` tier wrote, which nothing writes now. `count` is
    /// how many were reached and `example` names one, because reporting each
    /// would mean one finding per document in a workspace that ran that tier.
    ///
    /// The checksums themselves are still verified: `check` honors any hash on
    /// record regardless of the setting, so a flipped bit in one of these bodies
    /// is still a [`FixityMismatch`](Finding::FixityMismatch). What they lack
    /// is *upkeep* — no write verb restamps one, so the next ordinary edit will
    /// drift the hash and leave a mismatch that only `check --fix` can settle,
    /// once per edit, forever.
    ///
    /// **Diagnosis only.** Two answers are defensible and they are not prov's to
    /// pick between: unset the field, which is the coverage this build stands
    /// behind, or keep it as a private record and re-stamp on demand. Either
    /// beats the treadmill, and only the author knows which the archive wants.
    LegacyBodyHash {
        root: PathBuf,
        count: usize,
        example: PathBuf,
    },
    /// A key in the workspace's config document that [`WorkspaceConfig::apply`]
    /// silently ignores — a misspelled key that resembles a real axis, or a
    /// recognized axis with a value prov does not understand. In both cases
    /// `apply` keeps the default, so the policy the author wrote never takes
    /// effect; this makes that visible instead of leaving it to be discovered
    /// by surprise. A misspelled key or value is offered the spellings prov
    /// reads, never applied unattended; a retired form is rewritten exactly,
    /// and may be unattended; the other kinds are diagnosis only.
    ///
    /// [`WorkspaceConfig::apply`]: crate::config::WorkspaceConfig::apply
    ConfigIssue {
        doc: PathBuf,
        issue: crate::config::ConfigIssue,
    },
    /// A config surface declares a `spec` (`declared`) newer than this build
    /// understands ([`SPEC_VERSION`](crate::config::SPEC_VERSION)), so prov
    /// may be silently ignoring settings a newer prov wrote. Diagnosis only —
    /// the resolution is to upgrade prov, not to edit the workspace.
    ConfigSpecAhead { doc: PathBuf, declared: i64 },
    /// Two workspace nodes exist and only the first is read (`node`); `shadowed`
    /// is one that is not.
    ///
    /// Resolved by [`NODE_DIRS`](crate::node::NODE_DIRS) precedence rather than
    /// refused, because a workspace that cannot be opened cannot be repaired —
    /// but a config file that looks live and is not is exactly the mistake
    /// nobody finds by reading.
    ShadowedWorkspaceNode { node: PathBuf, shadowed: PathBuf },
    /// The workspace node found by convention (`node`) is not the config
    /// document the root names (`named`).
    ///
    /// Both are policy homes and the named one wins, but two files disagreeing
    /// about which is the policy is a mistake rather than a configuration: the
    /// half that loses is edited by someone who believes it is being read.
    ConfigHomesDisagree { node: PathBuf, named: PathBuf },
    /// The node's `root` names `named`, and no such document is there.
    ///
    /// Discovery fell back to the candidate scan, so the workspace still opens —
    /// which is why this has to be reported rather than left to be noticed.
    NamedRootMissing { node: PathBuf, named: String },
    /// The node's `root` names a document that declares a spanning parent *in
    /// this workspace*, so the workspace calls its root something that says it
    /// is contained.
    ///
    /// Discovery honors the name — a stated root is not a guess to be overruled
    /// — which makes the contradiction invisible without this.
    ///
    /// A parent that resolves to [`Target::Foreign`] is not this: naming a
    /// document in *another* workspace is how a sub-workspace says what contains
    /// it without ceasing to be one (`docs/reference-styles.md`, "A workspace
    /// inside a workspace"), and it resolves to nothing here — no census, no
    /// spanning walk, no broken link. Everything else does report, including a
    /// reference qualified with this workspace's own name, which *is* local and
    /// so is a real parent.
    NamedRootContained { node: PathBuf, named: PathBuf },
    /// The node names no `root`, and the root it implies — `root`, its
    /// `index`/`readme` document, which discovery takes when the directory
    /// holds no candidate — declares a spanning parent *in this workspace*.
    ///
    /// [`NamedRootContained`](Finding::NamedRootContained) for the root nobody
    /// named: the same contradiction, judged the same way (a parent in another
    /// workspace is a sub-workspace saying what contains it, and is not this),
    /// and as invisible without it, since discovery stops at the node either
    /// way.
    ImpliedRootContained { node: PathBuf, root: PathBuf },
    /// A link written by path (or an id this registry maps to a path) that
    /// resolves into a workspace nested inside this one, at `workspace`.
    ///
    /// The nested workspace is a workspace of its own — its own registry, its
    /// own spanning tree — and the edge into it is meant to be foreign
    /// (`id:<workspace>/<id>`), which no walk crosses. A local link bridges
    /// the two: this workspace's census now reads the nested one's file as its
    /// own, and a rename on either side can break it without either noticing.
    LinkIntoNestedWorkspace {
        doc: PathBuf,
        site: LinkSite,
        target: String,
        workspace: PathBuf,
    },
    /// Two or more workspaces nested inside this one declare the same
    /// `workspace_id`, so `id:<name>/…` here cannot say which it means and
    /// resolves to neither. `roots` are their directories, sorted.
    NestedWorkspaceNameShared { name: String, roots: Vec<PathBuf> },
    /// A record store — reached through the `pointer` relation (`registry`,
    /// `recycle_bin`, or a `fields` vocabulary) — is a **markdown** document
    /// (fenced frontmatter) rather than a whole-file config document. prov
    /// re-lays-out these stores as sorted records (DESIGN §5), so a prose carrier
    /// has no stable home; make it a `.yaml`/`.json`/`.figl` file. Diagnosis only.
    MalformedStore { doc: PathBuf, pointer: String },
    /// A **closed** controlled field (`field`) carries a `value` that is not a
    /// known term in its vocabulary — the consistency guarantee closed vocabularies
    /// exist for (a mistyped diaryx `audience` is a disclosure bug). `retired` is
    /// true when the value *was* a term but has been retired. Offered the near
    /// spellings and, for a flat vocabulary and a value that is not retired,
    /// admission as a term; the choice is the author's.
    UnknownTerm {
        doc: PathBuf,
        field: String,
        value: String,
        retired: bool,
    },
    /// An **open** controlled field (`field`) carries a `value` that is not a
    /// known term but closely resembles `suggestion` — casing/spelling drift in a
    /// folksonomy (`todo` vs `to-do`). A warning, not an error: open vocabularies
    /// admit new values, so this only nudges toward an existing spelling.
    TermNearMiss {
        doc: PathBuf,
        field: String,
        value: String,
        suggestion: String,
    },
    /// The terms of `field`'s vocabulary read one another through
    /// `also_reads` in a cycle: each of `terms` (sorted) reads every other.
    /// `doc` is the vocabulary's store.
    ///
    /// A warning: the gate resolves it (every term on the cycle admits what
    /// the others admit), but a family that reads friends who read the family
    /// is one readership written as two, almost never what was meant.
    ReadsCycle {
        doc: PathBuf,
        field: String,
        terms: Vec<String>,
    },
    /// A field declared `type: date` carries a `value` that is not one: not
    /// a calendar date, not an RFC 3339 instant, and not EDTF — the
    /// `1943-05`, `1913~`, `192X`, `1918/1922`, `XXXX` an archive writes
    /// (see [`prov_grain::date`]). `why` is the parser's reason.
    ///
    /// The value is what a date view *silently* leaves ungrouped: `May 1943`
    /// and a torn-off day both land in the undated bucket, and only one of
    /// them meant to. This is what makes the other visible. The repair,
    /// where the prose has one reading, is its EDTF spelling.
    MalformedDate {
        doc: PathBuf,
        field: String,
        value: String,
        why: String,
    },
    /// The root reaches its deletion log through `recycle_bin`, the legacy
    /// spelling of `deletions`. `root` is the document declaring it, `relation`
    /// the old spelling, and `log` what it points at.
    ///
    /// Nothing is broken: the old spelling still resolves, and every verb reads
    /// the log through it. What the workspace has is a key whose name outlived
    /// its meaning — there is no bin, because prov does not keep the bytes of a
    /// deleted document — and a `recyclebin/items/` that is still parked out of
    /// every walk on the strength of that name.
    ///
    /// **Diagnosis only,** and deliberately: renaming the key is one edit, but
    /// the parked bytes under the old store are the last copy of whatever was
    /// binned before the rename, and prov will not decide their fate. Restore
    /// what is worth keeping ([`restore`](crate::Workspace::restore) still moves
    /// parked bytes home), or forget the rest
    /// ([`clear_deletions`](crate::Workspace::clear_deletions)), and then rename
    /// the pointer.
    LegacyDeletionsPointer {
        root: PathBuf,
        relation: String,
        log: PathBuf,
    },
    /// The generated `about.md` does not match what prov would produce from the
    /// current configuration — or the `about` pointer names a file that is not
    /// there. `path` is the page, `expected` what prov would write, and
    /// `missing` distinguishes "gone" from "drifted".
    ///
    /// This is what keeps the page's byline honest. "Derived from this
    /// workspace's own settings" is a claim a human byline cannot make, and it is
    /// worth more than a name precisely *because* it is checkable — so it has to
    /// actually be checked.
    ///
    /// Reached by ordinary means: a config edit made by hand rather than through
    /// `prov config`, a sync transport resolving a conflict by merging, someone
    /// improving the prose in place, or a prov old enough to predate a wording
    /// change. Every one of them is repaired the same way.
    ///
    /// **Autofixed by regeneration**
    /// ([`Fix::RegenerateAbout`](crate::remedy::Fix::RegenerateAbout)), and — unlike
    /// [`FixityMismatch`](Finding::FixityMismatch), which declines to guess on
    /// the author's behalf — with no confirmation gate. The correct content is
    /// fully determined by the configuration, so there is no judgment to get
    /// wrong, and nothing user-authored can be destroyed: spec §4 calls the page
    /// discardable, and it means it.
    ///
    /// A workspace with `about: off` and no pointer is silent here — not a
    /// finding. Nothing was promised, so nothing is broken.
    AboutStale {
        path: PathBuf,
        expected: String,
        missing: bool,
    },
    /// A document's newest confirmation was made against a version that no
    /// longer exists — its `at` is older than the document's `updated` stamp,
    /// or the `content_hash` it named as `of` is no longer the one on record —
    /// and nothing has confirmed the document since. Someone confirmed this,
    /// and then it changed (see [`provenance`]).
    ///
    /// Not an error: an edit after a review is the ordinary course of events.
    /// It is a *demotion* — the document is unconfirmed again — and the finding
    /// is how a reader learns that the assurance in the frontmatter describes
    /// a document that is not there any more. Raised only while no entry
    /// stands: a document confirmed again after the edit keeps its older
    /// entries as history without being reported for them. Diagnosis-only —
    /// the two remedies are to confirm again or to accept being unconfirmed,
    /// and which is a judgment prov does not make. Entries are never rewritten
    /// or dropped.
    ///
    /// [`provenance`]: crate::provenance
    ConfirmationStale {
        doc: PathBuf,
        by: String,
        at: String,
    },
    /// An actor field names a person by a bare string — `confirmed[].by: amh` —
    /// in a workspace that sets `actors: declared`, where a person is a link to
    /// a **person document**: one whose `handles:` lists the strings that stood
    /// for them. A bare string ties the act to nobody in particular, and two
    /// spellings of one person read as two people.
    ///
    /// `field` is the field path the value sits at (`generated.by`,
    /// `confirmed[].by`), and `persons` the person documents whose `handles:`
    /// list `actor`. **Autofixed** when exactly one does
    /// ([`Fix::LinkActor`](crate::remedy::Fix::LinkActor)): the value is
    /// rewritten to a link to that document in the workspace's reference style.
    /// Two or more is a judgment between them; none is diagnosis-only — the
    /// repair is to declare the person, which prov cannot do for you.
    ///
    /// Rewriting `confirmed[].by` is the one edit prov makes to a confirmation
    /// entry, and it moves no standing: the content digest leaves out the
    /// `confirmed` list, and the entry still names the same person. An entry
    /// carrying another tool's keys is the exception, and is never rewritten
    /// (`sealed`).
    BareActor {
        doc: PathBuf,
        field: String,
        actor: String,
        persons: Vec<PathBuf>,
        /// The value sits in a confirmation entry that carries another tool's
        /// keys — a signature, perhaps, over `by` as written — so it is never
        /// rewritten: a fix would break what the other tool vouched for. The
        /// repair is a new confirmation, by the person's link.
        sealed: bool,
    },
    /// A scoped field declaration (`fields.<field>` with an `under:`) whose
    /// anchor names no document, so the declaration governs nothing: no
    /// document is held to its vocabulary and none opens with its default.
    /// Filed against the config surface that declares it. Diagnosis-only —
    /// the repair is to make the index, or to fix the link, and prov cannot
    /// tell which was meant.
    FieldScopeUnresolved {
        doc: PathBuf,
        field: String,
        under: String,
        why: String,
    },
    /// A view whose `under('…')` names no document, or names several: the
    /// view reads as if the index had no members, which is indistinguishable
    /// from an index with none. Resolved exactly as a scoped `fields`
    /// declaration's anchor is, so the two cannot disagree about which region
    /// `under('Tasks')` means. Filed against the config surface that declares
    /// the view. Diagnosis-only, for the reason [`FieldScopeUnresolved`] is.
    ///
    /// [`FieldScopeUnresolved`]: Finding::FieldScopeUnresolved
    ViewScopeUnresolved {
        doc: PathBuf,
        view: String,
        under: String,
        why: String,
    },
    /// A node declares both `content` and `manifest` — a sidecar for one payload
    /// and for a whole directory at once. The two are mutually exclusive: a node
    /// stands for one set of bytes or for a set of files, and every pass that
    /// asks "what does this node cover" would get two answers.
    ///
    /// Diagnosis only. Which key is the mistake is the author's to say — dropping
    /// either one is a claim about what this node was meant to be, and prov has
    /// no evidence for it.
    ManifestConflict { doc: PathBuf },
    /// A manifest document could not be read as one: its `root` is missing or
    /// climbs out of the workspace, a row carries no `path`, or `files` is not a
    /// sequence. `doc` is the manifest, `error` what parsing said.
    ///
    /// Distinct from [`Unreadable`](Finding::Unreadable) on purpose: the file
    /// parsed fine *as a document* and failed as a *record store*, which is a
    /// different repair (fix the rows) and a different risk — a manifest that
    /// will not parse is a fixity baseline nothing is checking.
    ManifestMalformed { doc: PathBuf, error: String },
    /// The covered directory and the manifest disagree about what is in it:
    /// `missing` names rows whose file is not on disk, `extra` names opaque files
    /// under the root that no row claims. Both are relative to the manifest's
    /// `root`, as the rows are.
    ///
    /// This is the finding a bulk attachment exists for. One node stands for ten
    /// thousand files, so "did one of them vanish, did one appear" is a question
    /// nothing else in prov can answer: the files are not documents, so the
    /// orphan pass ignores them, and the census never sees them.
    ///
    /// **Cheap by construction.** One directory walk, no file reads — which is
    /// what lets it run inside every `check` over an archive. Corruption *inside*
    /// a present, listed file is the other half, and costs a full read of the
    /// archive: [`verify_manifest`](crate::Workspace::verify_manifest).
    ///
    /// Repaired by regenerating the manifest
    /// ([`Fix::RegenerateManifest`](crate::remedy::Fix::RegenerateManifest)) —
    /// confirmation-gated, because accepting the directory as it is now is a
    /// judgment, exactly as re-stamping a checksum is.
    ManifestDrift {
        node: PathBuf,
        manifest: PathBuf,
        missing: Vec<PathBuf>,
        extra: Vec<PathBuf>,
    },
    /// A manifest row's recorded digest does not match the bytes of the file it
    /// names — bit-rot inside a covered file. `path` is workspace-relative (the
    /// file a person has to go and look at), `manifest` the record that pinned it.
    ///
    /// Raised **per file**, unlike [`ManifestDrift`](Finding::ManifestDrift):
    /// one corrupted photograph is one thing to restore, and a report that
    /// collapsed fifty of them into a count would hide which fifty.
    ///
    /// Only [`verify_manifest`](crate::Workspace::verify_manifest) raises this;
    /// `check` does not read covered files. The same judgment
    /// [`FixityMismatch`](Finding::FixityMismatch) makes applies — intended
    /// change or corruption is not prov's to decide.
    ManifestMismatch {
        node: PathBuf,
        manifest: PathBuf,
        path: PathBuf,
        recorded: String,
        actual: String,
    },
    /// An album cannot be read as one: a pick is not a digest, or is picked
    /// twice; `picks_from` is not a link, or links to something that is not a
    /// manifest node with hashed rows; or the node also declares `manifest`.
    /// `doc` is the album, `error` what reading it said.
    ///
    /// A `picks_from` that resolves to nothing is not this: it is a broken link,
    /// reported where every broken link is.
    AlbumMalformed { doc: PathBuf, error: String },
    /// An album picks a digest its source manifest does not list: the
    /// photograph was taken out of the archive, or replaced by other bytes and
    /// the manifest refreshed. `album` is the album, `source` the manifest node
    /// it picks from, `hash` the pick as written.
    ///
    /// Raised per pick, as [`ManifestMismatch`](Finding::ManifestMismatch) is
    /// per file: each is one photograph someone chose and now has to find.
    /// Diagnosis only. Whether to drop the pick or put the photograph back is
    /// the author's call.
    AlbumPickMissing {
        album: PathBuf,
        source: PathBuf,
        hash: String,
    },
}

impl Finding {
    /// The document this finding is lodged against — **the file to open to act
    /// on it**.
    ///
    /// Every finding names several paths (a link has a source and a target, a
    /// manifest has a node and a directory), so "which file is this about" is a
    /// choice, not a field. The rule here is the one a person uses: the document
    /// a repair rewrites, or, where no repair is offered, the file they have to
    /// go and look at. That makes it a total function — every finding has
    /// exactly one — which is what lets a caller group findings by file, or
    /// filter them to one.
    ///
    /// Two of them are worth naming, because the obvious field is not the
    /// answer:
    ///
    /// - [`MissingInverse`](Self::MissingInverse) reports a *parent* whose child
    ///   does not link back, and its `doc` is that parent — but
    ///   [`AddInverse`](crate::remedy::Fix::AddInverse) writes the **child**, so
    ///   the child is the subject.
    /// - [`ManifestMismatch`](Self::ManifestMismatch) is a corrupted file inside
    ///   a covered directory: the **file**, not the node that pinned it.
    ///
    /// **This is not "every finding that mentions the file".** A broken link in
    /// `a.md` pointing at `b.md` is `a.md`'s finding, because `a.md` is what a
    /// repair rewrites — asking for `b.md`'s findings will not surface it. Which
    /// is the honest answer: nothing is wrong with `b.md`.
    ///
    /// A repair may still write a *derived* companion alongside the subject —
    /// the registry for [`RegisterId`](crate::remedy::Fix::RegisterId), the
    /// manifest for [`RegenerateManifest`](crate::remedy::Fix::RegenerateManifest)
    /// — since those are caches of the subject rather than documents in their
    /// own right.
    pub fn subject(&self) -> &Path {
        match self {
            Finding::BrokenLink { doc, .. }
            | Finding::CaseMismatch { doc, .. }
            | Finding::DuplicateContainment { doc, .. }
            | Finding::Unreadable { doc, .. }
            | Finding::MalformedId { doc, .. }
            | Finding::DanglingId { doc, .. }
            | Finding::AmbiguousAlias { doc, .. }
            | Finding::StaleLabel { doc, .. }
            | Finding::IdMismatch { doc, .. }
            | Finding::UnregisteredId { doc, .. }
            | Finding::UnstampedId { doc, .. }
            | Finding::Orphan { doc, .. }
            | Finding::MissingContainment { doc, .. }
            | Finding::FixityMismatch { doc, .. }
            | Finding::PayloadFixityMismatch { doc, .. }
            | Finding::PayloadOwnedTwice { doc, .. }
            | Finding::ConfigIssue { doc, .. }
            | Finding::ConfigSpecAhead { doc, .. }
            | Finding::MalformedStore { doc, .. }
            | Finding::UnknownTerm { doc, .. }
            | Finding::MalformedDate { doc, .. }
            | Finding::TermNearMiss { doc, .. }
            | Finding::ReadsCycle { doc, .. }
            | Finding::ManifestConflict { doc }
            | Finding::ManifestMalformed { doc, .. }
            | Finding::AlbumMalformed { doc, .. } => doc,
            // The album is what a person edits to drop the pick.
            Finding::AlbumPickMissing { album, .. } => album,
            // The child is what gains the back-link; `doc` is the parent that
            // reported it missing.
            Finding::MissingInverse { child, .. } => child,
            // The node is what carries the mistake and what an edit changes:
            // the shadowed file is deleted or the key is corrected, and either
            // way the node is where the reader has to look.
            Finding::ShadowedWorkspaceNode { node, .. }
            | Finding::ConfigHomesDisagree { node, .. }
            | Finding::NamedRootMissing { node, .. }
            | Finding::NamedRootContained { node, .. }
            | Finding::ImpliedRootContained { node, .. } => node,
            Finding::LinkIntoNestedWorkspace { doc, .. } => doc,
            // Every root is as much the subject as the others; the first,
            // sorted, so the grouping is stable.
            Finding::NestedWorkspaceNameShared { roots, .. } => {
                roots.first().map_or(Path::new(""), PathBuf::as_path)
            }
            // The root is what declares the outdated spelling, and what the
            // rename edits; the log it names is fine as it is.
            Finding::LegacyDeletionsPointer { root, .. } => root,
            // The workspace, not the example: the finding is about a population.
            Finding::LegacyBodyHash { root, .. } => root,
            Finding::AboutStale { path, .. } => path,
            Finding::ConfirmationStale { doc, .. } => doc,
            Finding::BareActor { doc, .. } => doc,
            Finding::FieldScopeUnresolved { doc, .. } => doc,
            Finding::ViewScopeUnresolved { doc, .. } => doc,
            Finding::ManifestDrift { node, .. } => node,
            // The one corrupted file, not the node covering ten thousand.
            Finding::ManifestMismatch { path, .. } => path,
        }
    }

    /// Whether this finding reports a broken claim or a drift from a kept one —
    /// see [`Severity`] for the line. Total: every variant answers, so a kind
    /// added here is classified here, and not by default in a consumer's list.
    pub fn severity(&self) -> Severity {
        match self {
            // Resolves, but only because this disk ignores case; the same
            // workspace on a case-sensitive one has a broken link, and nothing
            // is wrong here yet.
            Finding::CaseMismatch { .. }
            // The id is the reference and it resolves; the label is decoration
            // that has fallen behind.
            | Finding::StaleLabel { .. }
            // Nothing is ignored that this build knows how to read; the
            // resolution is to upgrade prov, not to edit the workspace.
            | Finding::ConfigSpecAhead { .. }
            // An open vocabulary admits the value; the nudge is toward a
            // spelling already in use.
            | Finding::TermNearMiss { .. }
            // Every term on the cycle resolves; what is wrong is what the
            // author meant, which only they can say.
            | Finding::ReadsCycle { .. }
            // The old spelling still resolves and every verb reads through it.
            | Finding::LegacyDeletionsPointer { .. }
            // The hashes are still verified; what they lack is upkeep, and what
            // to do about it is a decision, not a repair.
            | Finding::LegacyBodyHash { .. }
            // An edit after a review is the ordinary course of events; the
            // document is unconfirmed again, and says so.
            | Finding::ConfirmationStale { .. }
            // Every act still happened; what is missing is whose it was.
            | Finding::BareActor { .. } => Severity::Warning,
            Finding::BrokenLink { .. }
            | Finding::DuplicateContainment { .. }
            | Finding::MissingInverse { .. }
            | Finding::Unreadable { .. }
            | Finding::MalformedId { .. }
            | Finding::DanglingId { .. }
            | Finding::AmbiguousAlias { .. }
            | Finding::IdMismatch { .. }
            | Finding::UnregisteredId { .. }
            | Finding::UnstampedId { .. }
            | Finding::Orphan { .. }
            | Finding::MissingContainment { .. }
            | Finding::FixityMismatch { .. }
            | Finding::PayloadFixityMismatch { .. }
            | Finding::PayloadOwnedTwice { .. }
            | Finding::ConfigIssue { .. }
            | Finding::ShadowedWorkspaceNode { .. }
            | Finding::ConfigHomesDisagree { .. }
            | Finding::NamedRootMissing { .. }
            | Finding::NamedRootContained { .. }
            | Finding::ImpliedRootContained { .. }
            | Finding::LinkIntoNestedWorkspace { .. }
            | Finding::NestedWorkspaceNameShared { .. }
            | Finding::MalformedStore { .. }
            | Finding::UnknownTerm { .. }
            | Finding::MalformedDate { .. }
            | Finding::AboutStale { .. }
            | Finding::FieldScopeUnresolved { .. }
            | Finding::ViewScopeUnresolved { .. }
            | Finding::ManifestConflict { .. }
            | Finding::ManifestMalformed { .. }
            | Finding::ManifestDrift { .. }
            | Finding::ManifestMismatch { .. }
            | Finding::AlbumMalformed { .. }
            | Finding::AlbumPickMissing { .. } => Severity::Error,
        }
    }

    /// A stable snake_case name for this finding's kind — the discriminant on
    /// its own, for a consumer that branches on the kind rather than reading the
    /// prose. Matches the variant name, so the two never have to be reconciled
    /// by hand.
    pub fn kind(&self) -> &'static str {
        match self {
            Finding::BrokenLink { .. } => "broken_link",
            Finding::CaseMismatch { .. } => "case_mismatch",
            Finding::DuplicateContainment { .. } => "duplicate_containment",
            Finding::MissingInverse { .. } => "missing_inverse",
            Finding::Unreadable { .. } => "unreadable",
            Finding::MalformedId { .. } => "malformed_id",
            Finding::DanglingId { .. } => "dangling_id",
            Finding::AmbiguousAlias { .. } => "ambiguous_alias",
            Finding::StaleLabel { .. } => "stale_label",
            Finding::IdMismatch { .. } => "id_mismatch",
            Finding::UnregisteredId { .. } => "unregistered_id",
            Finding::UnstampedId { .. } => "unstamped_id",
            Finding::Orphan { .. } => "orphan",
            Finding::MissingContainment { .. } => "missing_containment",
            Finding::FixityMismatch { .. } => "fixity_mismatch",
            Finding::PayloadFixityMismatch { .. } => "payload_fixity_mismatch",
            Finding::PayloadOwnedTwice { .. } => "payload_owned_twice",
            Finding::ConfigIssue { .. } => "config_issue",
            Finding::ConfigSpecAhead { .. } => "config_spec_ahead",
            Finding::ShadowedWorkspaceNode { .. } => "shadowed_workspace_node",
            Finding::ConfigHomesDisagree { .. } => "config_homes_disagree",
            Finding::NamedRootMissing { .. } => "named_root_missing",
            Finding::NamedRootContained { .. } => "named_root_contained",
            Finding::ImpliedRootContained { .. } => "implied_root_contained",
            Finding::LinkIntoNestedWorkspace { .. } => "link_into_nested_workspace",
            Finding::NestedWorkspaceNameShared { .. } => "nested_workspace_name_shared",
            Finding::MalformedStore { .. } => "malformed_store",
            Finding::UnknownTerm { .. } => "unknown_term",
            Finding::TermNearMiss { .. } => "term_near_miss",
            Finding::ReadsCycle { .. } => "reads_cycle",
            Finding::MalformedDate { .. } => "malformed_date",
            Finding::LegacyDeletionsPointer { .. } => "legacy_deletions_pointer",
            Finding::LegacyBodyHash { .. } => "legacy_body_hash",
            Finding::AboutStale { .. } => "about_stale",
            Finding::ConfirmationStale { .. } => "confirmation_stale",
            Finding::BareActor { .. } => "bare_actor",
            Finding::FieldScopeUnresolved { .. } => "field_scope_unresolved",
            Finding::ViewScopeUnresolved { .. } => "view_scope_unresolved",
            Finding::ManifestConflict { .. } => "manifest_conflict",
            Finding::ManifestMalformed { .. } => "manifest_malformed",
            Finding::AlbumMalformed { .. } => "album_malformed",
            Finding::AlbumPickMissing { .. } => "album_pick_missing",
            Finding::ManifestDrift { .. } => "manifest_drift",
            Finding::ManifestMismatch { .. } => "manifest_mismatch",
        }
    }
}

impl fmt::Display for Finding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Finding::BrokenLink { doc, site, target } => {
                write!(f, "{}: broken {site} link: {target}", doc.display())
            }
            Finding::CaseMismatch {
                doc,
                site,
                target,
                actual,
            } => write!(
                f,
                "{}: case mismatch in {site} link: {target} is {actual} on disk",
                doc.display()
            ),
            Finding::DuplicateContainment { doc, target } => write!(
                f,
                "{}: {target} is already contained elsewhere (cycle or second parent)",
                doc.display()
            ),
            Finding::MissingInverse {
                doc,
                child,
                inverse,
            } => write!(
                f,
                "{}: child {} does not declare {inverse} back to it",
                doc.display(),
                child.display()
            ),
            Finding::Unreadable { doc, error } => {
                write!(f, "{}: unreadable: {error}", doc.display())
            }
            Finding::MalformedId { doc, site, target } => write!(
                f,
                "{}: malformed ID in {site} link: {target} (bad shape or check character)",
                doc.display()
            ),
            Finding::DanglingId {
                doc,
                site,
                target,
                tombstoned,
                ..
            } => write!(
                f,
                "{}: dangling {site} ID: {target} ({})",
                doc.display(),
                if *tombstoned {
                    "document was deleted"
                } else {
                    "never issued in this registry"
                }
            ),
            Finding::AmbiguousAlias {
                doc,
                site,
                name,
                candidates,
            } => write!(
                f,
                "{}: ambiguous {site} alias: [[{name}]] matches {} documents ({})",
                doc.display(),
                candidates.len(),
                candidates
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Finding::StaleLabel {
                doc,
                site,
                expected,
                actual,
                ..
            } => write!(
                f,
                "{}: stale {site} label: reads \"{actual}\" but the target is now titled \"{expected}\"",
                doc.display()
            ),
            Finding::IdMismatch {
                doc,
                frontmatter,
                registry,
            } => match registry {
                Some(reg) => write!(
                    f,
                    "{}: id mismatch: frontmatter says id:{frontmatter} but the registry records id:{reg} for this path",
                    doc.display()
                ),
                None => write!(
                    f,
                    "{}: id mismatch: frontmatter says id:{frontmatter}, which the registry assigns to another document",
                    doc.display()
                ),
            },
            Finding::UnregisteredId { doc, frontmatter } => write!(
                f,
                "{}: unregistered id: frontmatter says id:{frontmatter} but the registry has no such entry",
                doc.display()
            ),
            Finding::UnstampedId { doc, registry } => write!(
                f,
                "{}: unstamped id: the registry records id:{registry} but the document does not carry it",
                doc.display()
            ),
            Finding::Orphan { doc, .. } => {
                write!(
                    f,
                    "{}: orphan — on disk but not linked into the workspace",
                    doc.display()
                )
            }
            Finding::MissingContainment { doc, parent } => write!(
                f,
                "{}: claims {} as its parent, but {} does not list it — nothing reaches this \
                 document or anything under it",
                doc.display(),
                parent.display(),
                parent.display()
            ),
            Finding::FixityMismatch { doc, .. } => write!(
                f,
                "{}: fixity mismatch — content changed since its checksum was recorded \
                 (bit-rot, or an out-of-band edit)",
                doc.display()
            ),
            Finding::PayloadFixityMismatch {
                doc,
                address,
                payload,
                ..
            } => write!(
                f,
                "{}: fixity mismatch at {address} — {} changed since its checksum was \
                 recorded (bit-rot, or an out-of-band edit)",
                doc.display(),
                payload.display()
            ),
            Finding::PayloadOwnedTwice {
                doc,
                address,
                payload,
                owner,
                owner_address,
            } => write!(
                f,
                "{}: {address} owns {}, which {} already owns at {owner_address} — a file \
                 has one owner; drop one row, or give the file a sidecar both can link",
                doc.display(),
                payload.display(),
                owner.display()
            ),
            Finding::ConfigIssue { doc, issue } => match &issue.kind {
                crate::config::ConfigIssueKind::UnknownKey { suggestion } => write!(
                    f,
                    "{}: unknown config key `{}` — did you mean `{suggestion}`? (ignored, keeping the default)",
                    doc.display(),
                    issue.key
                ),
                crate::config::ConfigIssueKind::InvalidValue { value, expected } => write!(
                    f,
                    "{}: config `{}` has unrecognized value `{value}` (expected: {}) — keeping the default",
                    doc.display(),
                    issue.key,
                    expected.join(", ")
                ),
                crate::config::ConfigIssueKind::SpanningNotSingleParent { inverse } => write!(
                    f,
                    "{}: spanning relation's inverse `{inverse}` is `cardinality: many` — a spanning tree needs a single parent (make `{inverse}` cardinality `one`)",
                    doc.display(),
                ),
                crate::config::ConfigIssueKind::MalformedWorkspaceId { value } => write!(
                    f,
                    "{}: config `workspace_id` is `{value}` — a workspace name cannot be empty or contain `/`, `:` or whitespace (ignored; the workspace stays anonymous)",
                    doc.display(),
                ),
                crate::config::ConfigIssueKind::MalformedRoot { value } => write!(
                    f,
                    "{}: config `root` is `{value}` — the root must be named as a bare file name in this directory, with no `/` (ignored; the root is chosen by the usual `index`/`readme` scan)",
                    doc.display(),
                ),
                crate::config::ConfigIssueKind::NestNotSingleValued { field } => write!(
                    f,
                    "{}: config `{}` nests by `{field}`, which is declared `type: seq` — a document with several values has several homes, and containment allows one (file by a single-valued field, or drop `nest`)",
                    doc.display(),
                    issue.key,
                ),
                crate::config::ConfigIssueKind::FilingKindClaimedTwice { kind, by } => write!(
                    f,
                    "{}: config `{}` files `{kind}`, which `filing.{by}` already does — a host asking where a record of that kind goes gets two answers, so it takes neither (name the kind in one entry)",
                    doc.display(),
                    issue.key,
                ),
                crate::config::ConfigIssueKind::NestRefNotDeclared { field } => write!(
                    f,
                    "{}: config `{}` files by reference through `{field}`, which is not declared `type: ref` — until it is, the value is a string rather than a link, and a move of the shelf would leave it pointing at where the shelf was (declare the field `type: ref`, or drop `nest`)",
                    doc.display(),
                    issue.key,
                ),
                crate::config::ConfigIssueKind::ScopedReference { field } => write!(
                    f,
                    "{}: config `{}` scopes `{field}`, which is declared `type: ref` — whether a field holds links is read everywhere, as a relation's name is, so the scope narrows its other axes and not that (drop `under`, or declare the type once for the whole workspace)",
                    doc.display(),
                    issue.key,
                ),
                crate::config::ConfigIssueKind::ScopedStamp { field } => write!(
                    f,
                    "{}: config `{}` stamps `{field}` under a scope — when a document changes is not a fact about where it sits, so a stamp is read from the field's unscoped declaration only, and this one is not read (move `stamp` to a declaration with no `under`)",
                    doc.display(),
                    issue.key,
                ),
                crate::config::ConfigIssueKind::RepeatedStamp {
                    field,
                    stamp,
                    first,
                } => write!(
                    f,
                    "{}: config `{}` stamps `{field}` on {stamp}, but `{first}` already does — a document has one such instant, so `{first}` is stamped and `{field}` is not (drop one `stamp`)",
                    doc.display(),
                    issue.key,
                ),
                crate::config::ConfigIssueKind::BadExpression { message } => write!(
                    f,
                    "{}: config `{}` is not an expression prov can run — {message} (the view is not read until it is)",
                    doc.display(),
                    issue.key,
                ),
                crate::config::ConfigIssueKind::ViewRetired {
                    replacement,
                    filing_taken,
                } => match replacement {
                    Some(yaml) if *filing_taken => write!(
                        f,
                        "{}: config `{}` is written with the retired view keys (`group`, `by`, `under`, `nest`, or a `where:` mapping) and is not read — it now reads as below, but `filing.{}` already says something else, so it is not rewritten for you (keep one filing entry by hand):\n{}",
                        doc.display(),
                        issue.key,
                        issue.key.strip_prefix("views.").unwrap_or(&issue.key),
                        indent(yaml),
                    ),
                    Some(yaml) => write!(
                        f,
                        "{}: config `{}` is written with the retired view keys (`group`, `by`, `under`, `nest`, or a `where:` mapping) and is not read — it now reads:\n{}",
                        doc.display(),
                        issue.key,
                        indent(yaml),
                    ),
                    None => write!(
                        f,
                        "{}: config `{}` is written with the retired view keys (`group`, `by`, `under`, `nest`, or a `where:` mapping) and is not read — write it as `where:` and `key:` expressions",
                        doc.display(),
                        issue.key,
                    ),
                },
                crate::config::ConfigIssueKind::StampRetired {
                    stamp,
                    field,
                    claimed_by,
                } => match (field.is_empty(), claimed_by) {
                    (true, _) => write!(
                        f,
                        "{}: config `{}` is the retired way of naming a stamped field, and empty it says nothing (drop it)",
                        doc.display(),
                        issue.key,
                    ),
                    (false, Some(by)) => write!(
                        f,
                        "{}: config `{}` is the retired way of naming a stamped field and is not read — `{by}` already declares `stamp: {stamp}`, and a document has one such instant, so `{field}` is not stamped (drop `{}`, or move the stamp by hand)",
                        doc.display(),
                        issue.key,
                        issue.key,
                    ),
                    (false, None) => write!(
                        f,
                        "{}: config `{}` is the retired way of naming a stamped field and is not read, so `{field}` is not stamped (declare `fields.{field}.stamp: {stamp}` instead)",
                        doc.display(),
                        issue.key,
                    ),
                },
            },
            Finding::ConfigSpecAhead { doc, declared } => write!(
                f,
                "{}: config declares spec {declared}, newer than this build's spec {} — some settings may be ignored (upgrade prov)",
                doc.display(),
                crate::config::SPEC_VERSION
            ),
            Finding::ShadowedWorkspaceNode { node, shadowed } => write!(
                f,
                "{}: workspace policy is read from here, so {} is not read — two workspace nodes exist and only the first counts (delete the shadowed one, or move its settings into the node)",
                node.display(),
                shadowed.display(),
            ),
            Finding::ConfigHomesDisagree { node, named } => write!(
                f,
                "{}: the root names {} as its config document, so this node is read first and then overridden — two files disagree about which is the policy (point `config:` at this node, or delete it)",
                node.display(),
                named.display(),
            ),
            Finding::NamedRootMissing { node, named } => write!(
                f,
                "{}: `root` names `{named}`, which is not in this directory — the root fell back to the usual `index`/`readme` scan (fix the name, or drop the key)",
                node.display(),
            ),
            Finding::NamedRootContained { node, named } => write!(
                f,
                "{}: `root` names {}, which declares a spanning parent in this workspace — a root is the document nothing contains, and this one says it is contained (a parent in *another* workspace, `id:<workspace>/<id>`, is how a sub-workspace says what contains it)",
                node.display(),
                named.display(),
            ),
            Finding::ImpliedRootContained { node, root } => write!(
                f,
                "{}: names no `root`, so {} is the root, and it declares a spanning parent in this workspace — a root is the document nothing contains, and this one says it is contained (a parent in *another* workspace, `id:<workspace>/<id>`, is how a sub-workspace says what contains it; `root: <file>` names a different root)",
                node.display(),
                root.display(),
            ),
            Finding::LinkIntoNestedWorkspace {
                doc,
                site,
                target,
                workspace,
            } => write!(
                f,
                "{}: {site} links `{target}`, inside the workspace nested at {} — link it as `id:<workspace>/<id>`, since a local link makes its documents read as this workspace's",
                doc.display(),
                workspace.display(),
            ),
            Finding::NestedWorkspaceNameShared { name, roots } => write!(
                f,
                "workspaces nested at {} all declare `{name}`, so `id:{name}/…` here names none of them — give each its own `workspace_id`",
                roots
                    .iter()
                    .map(|root| root.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", "),
            ),
            Finding::MalformedStore { doc, pointer } => write!(
                f,
                "{}: `{pointer}` store is markdown — a record store must be a whole-file config document (.yaml/.json/.figl)",
                doc.display(),
            ),
            Finding::UnknownTerm {
                doc,
                field,
                value,
                retired,
            } => {
                if *retired {
                    write!(
                        f,
                        "{}: `{field}: {value}` names a retired term (no longer a valid value)",
                        doc.display(),
                    )
                } else {
                    write!(
                        f,
                        "{}: `{field}: {value}` is not a known term in this closed vocabulary",
                        doc.display(),
                    )
                }
            }
            Finding::TermNearMiss {
                doc,
                field,
                value,
                suggestion,
            } => write!(
                f,
                "{}: `{field}: {value}` is not a known term — did you mean `{suggestion}`?",
                doc.display(),
            ),
            Finding::ReadsCycle { doc, field, terms } => write!(
                f,
                "{}: the `{field}` terms {} read one another through `also_reads`, in a cycle",
                doc.display(),
                terms
                    .iter()
                    .map(|t| format!("`{t}`"))
                    .collect::<Vec<_>>()
                    .join(", "),
            ),
            Finding::MalformedDate {
                doc,
                field,
                value,
                why,
            } => write!(
                f,
                "{}: `{field}: {value}` is not a date ({why}) — write a calendar date or EDTF: \
                 `1943-05`, `1913~`, `192X`, `1918/1922`, or `XXXX` for not known",
                doc.display(),
            ),
            Finding::LegacyBodyHash {
                root,
                count,
                example,
            } => write!(
                f,
                "{}: {count} document(s) record a `content_hash` of their own body \
                 (e.g. {}) — coverage prov no longer writes, so nothing restamps \
                 one after an edit; unset the field, or keep it and re-stamp with \
                 `check --fix`",
                root.display(),
                example.display(),
            ),
            Finding::LegacyDeletionsPointer {
                root,
                relation,
                log,
            } => write!(
                f,
                "{}: reaches its deletion log ({}) through `{relation}`, the pointer \
                 `deletions` replaced — restore or forget anything still parked \
                 under it, then rename the key",
                root.display(),
                log.display(),
            ),
            // The expected content is deliberately not printed: it is the whole
            // page, and the repair is one command away.
            // Covers both shapes of "missing": a pointer naming a page that is
            // not there, and a workspace whose `about` axis is on but which has
            // never generated one.
            Finding::AboutStale {
                path,
                missing: true,
                ..
            } => {
                write!(
                    f,
                    "{}: not written — `prov about` writes the page that explains this workspace",
                    path.display()
                )
            }
            Finding::AboutStale { path, .. } => {
                write!(
                    f,
                    "{}: does not match what this workspace's configuration describes — `prov about` rewrites it",
                    path.display()
                )
            }
            Finding::ConfirmationStale { doc, by, at } => write!(
                f,
                "{}: confirmation stale — {by} confirmed it at {at} and it has changed since \
                 (`prov confirm` to confirm it again)",
                doc.display()
            ),
            Finding::BareActor {
                doc,
                field,
                actor,
                sealed: true,
                ..
            } => write!(
                f,
                "{}: {field} names {actor:?} by a bare string, in an entry another \
                 tool's keys may vouch for as written — confirm it again as the \
                 person's link",
                doc.display()
            ),
            Finding::BareActor {
                doc,
                field,
                actor,
                persons,
                ..
            } => match persons.as_slice() {
                [] => write!(
                    f,
                    "{}: {field} names {actor:?}, which no person document lists in \
                     its `handles:` — declare the person, then `prov check --fix`",
                    doc.display()
                ),
                [person] => write!(
                    f,
                    "{}: {field} names {actor:?} by a bare string — it is {}'s handle \
                     (`prov check --fix` links it)",
                    doc.display(),
                    person.display()
                ),
                several => write!(
                    f,
                    "{}: {field} names {actor:?}, which {} person documents list in \
                     their `handles:` ({}) — say which one it is",
                    doc.display(),
                    several.len(),
                    several
                        .iter()
                        .map(|p| p.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            },
            Finding::FieldScopeUnresolved {
                doc,
                field,
                under,
                why,
            } => write!(
                f,
                "{}: `fields.{field}` is declared under `{under}`, but {why} — the declaration governs nothing until that index exists",
                doc.display()
            ),
            Finding::ViewScopeUnresolved {
                doc,
                view,
                under,
                why,
            } => write!(
                f,
                "{}: `views.{view}` reads `under('{under}')`, but {why} — the view covers nothing under it until that index exists",
                doc.display()
            ),
            Finding::ManifestConflict { doc } => write!(
                f,
                "{}: declares both content and manifest — a node covers one payload or a directory, not both",
                doc.display()
            ),
            Finding::ManifestMalformed { doc, error } => {
                write!(f, "{}: not a readable manifest: {error}", doc.display())
            }
            Finding::AlbumMalformed { doc, error } => {
                write!(f, "{}: not a readable album: {error}", doc.display())
            }
            Finding::AlbumPickMissing {
                album,
                source,
                hash,
            } => write!(
                f,
                "{}: picks {hash}, which {} no longer lists",
                album.display(),
                source.display()
            ),
            Finding::ManifestDrift {
                manifest,
                missing,
                extra,
                ..
            } => {
                let mut parts = Vec::new();
                if !missing.is_empty() {
                    parts.push(format!("{} listed but gone", missing.len()));
                }
                if !extra.is_empty() {
                    parts.push(format!("{} unlisted", extra.len()));
                }
                write!(
                    f,
                    "{}: the directory it covers has drifted ({}) — `prov manifest` names them",
                    manifest.display(),
                    parts.join(", ")
                )
            }
            Finding::ManifestMismatch { manifest, path, .. } => write!(
                f,
                "{}: bytes no longer match the checksum recorded in {}",
                path.display(),
                manifest.display()
            ),
        }
    }
}

/// What an operation did to the workspace's integrity: the difference between a
/// [`check`](Workspace::check) taken before it and one taken after.
///
/// The reason this exists rather than a bare post-operation list: the operations
/// that most need to report their effect on integrity are the ones you run
/// *because something is already wrong* — an autofix sweep, a restore. A list
/// of findings afterwards cannot distinguish the damage the operation repaired
/// from the damage it caused from the damage it merely inherited, and those
/// three call for entirely different responses. Only
/// [`introduced`](CheckDiff::introduced) is a reason to stop; only
/// [`fixed`](CheckDiff::fixed) is a reason to celebrate;
/// [`pre_existing`](CheckDiff::pre_existing) is a count, not a reprint.
///
/// [`Finding`] is `Eq`, so this is set arithmetic over values. A finding carries
/// the document, the site and the target, so two findings that compare equal
/// *are* the same problem — there is nothing to key on beyond the value itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CheckDiff {
    /// Present before, gone after — what the operation repaired.
    pub fixed: Vec<Finding>,
    /// Absent before, present after — what the operation broke. The bucket that
    /// matters, and the one that should drive an exit code.
    pub introduced: Vec<Finding>,
    /// Present before and still present after — untouched, and not this
    /// operation's doing.
    pub pre_existing: Vec<Finding>,
}

impl CheckDiff {
    /// Bucket two `check` runs against each other.
    pub fn between(before: &[Finding], after: &[Finding]) -> Self {
        Self {
            fixed: before
                .iter()
                .filter(|f| !after.contains(f))
                .cloned()
                .collect(),
            introduced: after
                .iter()
                .filter(|f| !before.contains(f))
                .cloned()
                .collect(),
            // Drawn from `after`, so this reads "still there" rather than "was
            // there" — the two differ once anything has been fixed.
            pre_existing: after
                .iter()
                .filter(|f| before.contains(f))
                .cloned()
                .collect(),
        }
    }

    /// Whether the operation broke nothing — the question an exit code asks.
    /// True even when the workspace is still dirty: findings this operation
    /// inherited are not its verdict.
    pub fn is_clean(&self) -> bool {
        self.introduced.is_empty()
    }

    /// Whether the operation changed nothing about the workspace's integrity —
    /// it neither fixed nor broke anything.
    pub fn is_empty(&self) -> bool {
        self.fixed.is_empty() && self.introduced.is_empty()
    }
}

impl<FS: Storage, IdP, Ix: IndexStore> Workspace<FS, IdP, Ix> {
    /// Whether `root_doc`, at `path`, declares a spanning parent that resolves
    /// in this workspace — the contradiction a root cannot carry.
    ///
    /// Asked of the resolved target, not the spelling: a foreign
    /// `id:<workspace>/<id>` parent names a document this workspace does not
    /// hold, which is how a sub-workspace says what contains it without ceasing
    /// to be one. A self-qualified reference resolves *locally* (see
    /// `resolve_link_with`), so it is a real parent and still reported.
    fn declares_local_parent(
        &self,
        path: &Path,
        root_doc: &prov_graph::document::Document,
    ) -> bool {
        // The workspace's *own* spelling of the parent field, not the default:
        // `is_root_candidate` hardcodes `part_of` because discovery runs before
        // any config is known, and here it is known.
        let parent_field = self
            .spanning_pair()
            .map(|(_, inverse)| inverse)
            .unwrap_or_else(|_| "part_of".to_string());
        root_doc.meta.get(&parent_field).is_some_and(|value| {
            match value.link_strings().into_iter().next() {
                Some(raw) => !matches!(
                    self.resolve_link(path, &Link::parse(&raw)),
                    Target::Foreign { .. }
                ),
                // The key is there and names nothing — a declaration of
                // containment either way, and not a foreign one.
                None => true,
            }
        })
    }

    /// Check the workspace reachable from `start`, returning every finding.
    /// An empty result means the reachable graph holds its invariants. This is
    /// the findings view over [`census`](Workspace::census): each forward link
    /// that fails to resolve becomes a finding, joined with the structural
    /// findings (unreadable document, duplicate containment, missing inverse)
    /// the walk raises from traversal state.
    /// Many passes follow, most of them over the same documents: the walk loads
    /// every reachable document to build the census, and the fixity, orphan,
    /// vocabulary and label passes each go back for their own reasons. A
    /// [`read_scope`](Self::read_scope) makes that composition cost one read
    /// per document instead of one per pass — and ends here, so nothing
    /// survives into whatever the caller does next.
    pub async fn check(&self, start: impl AsRef<Path>) -> Result<Vec<Finding>> {
        let _scope = self.read_scope();
        let start = start.as_ref();
        let Walk {
            census,
            facts,
            content_bodies,
        } = self.walk(start).await?;
        // What the walk reached, and the documents among it — derived once
        // here rather than once per pass. The census holds an entry per link,
        // so deriving the set once per pass would be most of what `check`
        // costs on a large workspace.
        let reachable = reachable_set(start, &census, &content_bodies);
        let documents = self.graph().documents_among(&reachable).await?;
        let mut findings: Vec<Finding> = facts.into_iter().map(Finding::from).collect();
        for entry in &census {
            // An `about` pointer at a page that is not there is not a broken
            // link. The page is *derived* (spec §4, generated prose — "a pure
            // function of configuration, therefore discardable"), so an absent
            // one is a page waiting to be written, not a reference to something
            // lost. Reporting it here would also duplicate
            // [`Finding::AboutStale`], which says the same thing and names the
            // repair; and a generic broken-link fix would invite the wrong one.
            if matches!(entry.resolution, Resolution::Broken)
                && entry.site.relation().is_some()
                && entry.site.relation() == self.relations().about_relation()
            {
                continue;
            }
            findings.extend(finding_for(entry));
        }
        // Islands first: what it finds is what the (reachability-bounded) orphan
        // sweep must not report a second time under a vaguer name.
        let (islands, island_members) = self.missing_containment(start, &reachable).await?;
        findings.extend(islands);
        findings.extend(self.orphans(start, &reachable, &island_members).await?);
        findings.extend(self.fixity_findings(start, &documents).await?);
        findings.extend(self.payload_findings(&documents).await?);
        findings.extend(self.manifest_findings(&documents).await?);
        findings.extend(self.album_findings(&documents).await?);
        findings.extend(self.config_findings(start).await?);
        findings.extend(self.store_findings(start).await?);
        findings.extend(self.deletions_findings(start).await?);
        findings.extend(self.vocabulary_findings(start, &documents).await?);
        findings.extend(self.view_scope_findings(start).await?);
        findings.extend(self.date_findings(start, &documents).await?);
        findings.extend(self.stale_label_findings(&census).await?);
        findings.extend(self.confirmation_findings(&documents).await?);
        findings.extend(self.actor_findings(&documents).await?);
        findings.extend(self.nested_findings(&census).await?);
        Ok(findings)
    }

    /// Report every census link that lands inside a nested workspace
    /// ([`Finding::LinkIntoNestedWorkspace`]), and every name two nested
    /// workspaces both declare ([`Finding::NestedWorkspaceNameShared`]).
    ///
    /// One ancestor test per resolved link, against the directories
    /// [`nested_workspaces`](prov_graph::graph::Graph::nested_workspaces)
    /// found — which is nothing at all in a workspace that nests none.
    async fn nested_findings(&self, census: &[CensusEntry]) -> Result<Vec<Finding>> {
        let nested = self.graph().nested_workspaces().await?;
        if nested.is_empty() {
            return Ok(Vec::new());
        }
        let mut findings = Vec::new();
        for entry in census {
            let to = match &entry.resolution {
                Resolution::Path(to) | Resolution::Id { to, .. } => to,
                Resolution::CaseMismatch { got, .. } => got,
                _ => continue,
            };
            if let Some(workspace) = nested.iter().find(|dir| to.starts_with(dir)) {
                findings.push(Finding::LinkIntoNestedWorkspace {
                    doc: entry.source.clone(),
                    site: entry.site.clone(),
                    target: entry.target_text.clone(),
                    workspace: workspace.clone(),
                });
            }
        }
        let peers = self.nested_peers().await?;
        for (name, roots) in peers.ambiguous() {
            findings.push(Finding::NestedWorkspaceNameShared {
                name: name.to_owned(),
                roots: roots
                    .iter()
                    .map(|root| root.strip_prefix(self.root()).unwrap_or(root).to_path_buf())
                    .collect(),
            });
        }
        Ok(findings)
    }

    /// Report every reachable document whose newest confirmation the document
    /// has moved out from under, with nothing confirmed since —
    /// [`Finding::ConfirmationStale`], one per document.
    ///
    /// Reads each document's `confirmed` list against its own `updated` stamp
    /// (under the field this workspace configures — none configured, nothing
    /// compared) and its `content_hash`, and in a workspace that sets
    /// `confirmations: content` against its content digest; see
    /// [`Confirmations::read_against`](crate::provenance::Confirmations::read_against)
    /// for the rule. Nothing here consults any other finding, and no other finding
    /// consults this list: a confirmation is a claim about meaning, a finding
    /// is a claim about state, and neither is evidence for the other.
    async fn confirmation_findings(&self, documents: &BTreeSet<PathBuf>) -> Result<Vec<Finding>> {
        let mut findings = Vec::new();
        for path in documents {
            // A reached payload file will not parse as a document — nothing to
            // read, and not this pass's business.
            let Ok(read) = self.read(path).await else {
                continue;
            };
            let doc = &read.doc;
            let text = read.text.as_str();
            let standing = self.standing(text, doc);
            // A live entry is one made after the last change, so the document
            // has been confirmed since and its older entries are history. Only
            // a document nothing stands for is reported, naming the newest
            // assurance that no longer holds.
            if !standing.live.is_empty() {
                continue;
            }
            let Some(newest) = standing.stale.iter().max_by(|a, b| a.at.cmp(&b.at)) else {
                continue;
            };
            findings.push(Finding::ConfirmationStale {
                doc: path.clone(),
                by: newest.by.clone(),
                at: newest.at.clone(),
            });
        }
        Ok(findings)
    }

    /// Report every bare person string in an actor field, in a workspace that
    /// sets `actors: declared` — [`Finding::BareActor`], one per value.
    ///
    /// Two passes over the same documents: the first collects every person
    /// document's `handles:`, the second reads every actor field against them.
    /// A value written as a link (`[Adam](id:4kq20b1)`, `[[adam]]`, `id:4kq20b1`)
    /// is a reference and is not judged here; a prefixed actor (`agent:`,
    /// `process:`) is not a person and is never judged at all.
    async fn actor_findings(&self, documents: &BTreeSet<PathBuf>) -> Result<Vec<Finding>> {
        if self.actor_binding() != crate::config::ActorBinding::Declared {
            return Ok(Vec::new());
        }
        let mut loaded = Vec::new();
        let mut handles: std::collections::BTreeMap<String, Vec<PathBuf>> =
            std::collections::BTreeMap::new();
        for path in documents {
            let Ok(read) = self.read(path).await else {
                continue;
            };
            let doc = &read.doc;
            for handle in crate::provenance::handles_of(&doc.meta) {
                handles.entry(handle).or_default().push(path.clone());
            }
            loaded.push((path.clone(), std::sync::Arc::clone(&read)));
        }

        let mut findings = Vec::new();
        for (path, read) in &loaded {
            let doc = &read.doc;
            for (field, actor, sealed) in crate::provenance::actors_of(&doc.meta) {
                if !crate::provenance::is_bare_person(&actor) {
                    continue;
                }
                findings.push(Finding::BareActor {
                    doc: path.clone(),
                    field: field.to_string(),
                    persons: handles.get(actor.trim()).cloned().unwrap_or_default(),
                    actor,
                    sealed,
                });
            }
        }
        Ok(findings)
    }

    /// Flag every **id-addressed** link whose display label has drifted from the
    /// current title of the document it resolves to — a target retitled out of
    /// band. Only id links are checked: their label is decorative (the id is the
    /// reference), so divergence is staleness, where a path link's label may be an
    /// intentional custom name. Bounded to the census already walked; each target
    /// title is read once and cached.
    async fn stale_label_findings(&self, census: &[CensusEntry]) -> Result<Vec<Finding>> {
        let mut titles: std::collections::BTreeMap<PathBuf, Option<String>> =
            std::collections::BTreeMap::new();
        let mut findings = Vec::new();
        for entry in census {
            // Only id-addressed links with a label: `Resolution::Id` marks the
            // id form (its `to` is the live target path), and a label is what
            // there is to keep fresh.
            let Some(label) = &entry.label else { continue };
            let Resolution::Id { to: target, .. } = &entry.resolution else {
                continue;
            };
            if !titles.contains_key(target) {
                let title = self.title_of(target).await?;
                titles.insert(target.clone(), title);
            }
            if let Some(Some(current)) = titles.get(target)
                && label != current
            {
                findings.push(Finding::StaleLabel {
                    doc: entry.source.clone(),
                    site: entry.site.clone(),
                    target: entry.target_text.clone(),
                    expected: current.clone(),
                    actual: label.clone(),
                });
            }
        }
        Ok(findings)
    }

    /// The `title` a document declares, or `None` when it is missing or the file
    /// cannot be read.
    pub(crate) async fn title_of(&self, path: &Path) -> Result<Option<String>> {
        let text = match self.read_text(path).await {
            Ok(text) => text,
            Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let doc = prov_graph::document::Document::parse(path, &text)?;
        Ok(doc
            .meta
            .get("title")
            .and_then(prov_graph::title::title_text))
    }

    /// Verify every **record store** the workspace reaches — the id registry, the
    /// deletion log, and each `fields` vocabulary — is a whole-file config
    /// document, emitting a [`Finding::MalformedStore`] for any found in a markdown
    /// carrier (DESIGN §5, the whole-file rule). This *reports* rather than aborts:
    /// the loaders themselves hard-error on a markdown store, but `check` surfaces
    /// the same problem as a finding so a diagnosis run lists it alongside the rest.
    async fn store_findings(&self, start: &Path) -> Result<Vec<Finding>> {
        let mut stores: Vec<(&'static str, PathBuf)> = Vec::new();
        if let Some(p) = self.registry_path(start).await? {
            stores.push(("registry", p));
        }
        if let Some((p, relation)) = self.deletions_pointer(start).await? {
            // Named by the relation that found it, so a workspace still on the
            // old spelling reads its own key back in the finding.
            let label: &'static str =
                if Some(relation.as_str()) == self.relations().deletions_relation() {
                    "deletions"
                } else {
                    "recycle_bin"
                };
            stores.push((label, p));
        }
        let config = self.effective_config(start).await?;
        for (_, spec) in config.field_declarations() {
            // A type-only field declares no vocabulary, so it has no store. A
            // *reified* one declares content rather than machinery — an index node
            // whose children are term documents — so the whole-file rule does not
            // reach it, and demanding a config carrier of it would report the
            // markdown it is supposed to be. What it gets in exchange is the thing
            // a machinery store deliberately gives up: its terms are in the
            // reachable set, inverse-checked and orphan-checked like any content.
            if let Some(pointer) = &spec.vocabulary
                && self.vocabulary_shape(start, pointer).await?
                    != Some(crate::workspace::VocabularyShape::Reified)
                && let Some(p) = self.vocabulary_path(start, pointer)
            {
                stores.push(("vocabulary", p));
            }
        }
        let mut findings = Vec::new();
        for (pointer, path) in stores {
            if let Ok((_, doc)) = self.load(&path).await
                && let Some(carrier) = doc.carrier
                && prov_graph::document::require_whole_file(&path, carrier).is_err()
            {
                findings.push(Finding::MalformedStore {
                    doc: path,
                    pointer: pointer.to_string(),
                });
            }
        }
        Ok(findings)
    }

    /// Report a root that reaches its deletion log through the legacy
    /// `recycle_bin` pointer — one [`Finding::LegacyDeletionsPointer`], or none.
    ///
    /// The old spelling resolves everywhere, so this is not a repair prov is
    /// withholding for want of information: it is one the workspace has to make
    /// in the right order, because whatever the bin parked under `items/` is
    /// still parked on the strength of that pointer and stops being so the
    /// moment it is renamed.
    ///
    /// Nothing here reads the log's *records*. There is nothing left to check in
    /// them: a record names no bytes prov is keeping, so the only way for one to
    /// be wrong is for a caller to have hand-edited it, and `store_findings`
    /// already establishes the document itself.
    async fn deletions_findings(&self, start: &Path) -> Result<Vec<Finding>> {
        let Some((log, relation)) = self.deletions_pointer(start).await? else {
            return Ok(Vec::new());
        };
        if Some(relation.as_str()) == self.relations().deletions_relation() {
            return Ok(Vec::new());
        }
        Ok(vec![Finding::LegacyDeletionsPointer {
            root: start.to_path_buf(),
            relation,
            log,
        }])
    }

    /// Report every view whose `under('…')` anchor names no document, or
    /// several — see [`Finding::ViewScopeUnresolved`]. Only a literal anchor
    /// is checked; one computed per document (`under(doc.title)`) has nothing
    /// to resolve until it runs.
    async fn view_scope_findings(&self, start: &Path) -> Result<Vec<Finding>> {
        let config = self.effective_config(start).await?;
        let mut findings = Vec::new();
        let mut titles = None;
        let mut surface: Option<PathBuf> = None;
        for view in &config.views {
            let mut anchors = view
                .filter
                .as_ref()
                .map(prov_views::Expression::anchors)
                .unwrap_or_default();
            for anchor in view.key.anchors() {
                if !anchors.contains(&anchor) {
                    anchors.push(anchor);
                }
            }
            for under in anchors {
                let Err(why) = self.resolve_anchor(start, &under, &mut titles).await? else {
                    continue;
                };
                let doc = match &surface {
                    Some(doc) => doc.clone(),
                    None => surface
                        .insert(
                            self.config_path(start)
                                .await?
                                .unwrap_or_else(|| link::normalize(start)),
                        )
                        .clone(),
                };
                findings.push(Finding::ViewScopeUnresolved {
                    doc,
                    view: view.name.clone(),
                    under,
                    why,
                });
            }
        }
        Ok(findings)
    }

    /// Check every controlled `fields` value against its vocabulary over the
    /// reachable document set (§8's reachability bound, the same set
    /// [`fixity_findings`](Self::fixity_findings) walks). A **closed** field emits
    /// a [`Finding::UnknownTerm`] for any value not a known term; an **open** field
    /// emits a [`Finding::TermNearMiss`] only when an unknown value closely
    /// resembles a known term (typo/casing drift). A field whose vocabulary cannot
    /// be loaded contributes no term findings — its store is reported separately by
    /// [`store_findings`](Self::store_findings).
    async fn vocabulary_findings(
        &self,
        start: &Path,
        documents: &BTreeSet<PathBuf>,
    ) -> Result<Vec<Finding>> {
        let config = self.effective_config(start).await?;
        if config.fields.is_empty() {
            return Ok(Vec::new());
        }
        // Load each declaration's vocabulary once, keyed by the field and the
        // declaration's position, since a scoped field has one per scope. A
        // store that fails to load (missing, markdown) simply drops out — its
        // own finding comes from `store_findings`.
        let mut vocabs: Vec<(
            String,
            usize,
            crate::config::OpenClosed,
            crate::vocabulary::Vocabulary,
        )> = Vec::new();
        let mut cycle_stores: BTreeSet<PathBuf> = BTreeSet::new();
        let mut cycles: Vec<Finding> = Vec::new();
        for (field, declarations) in &config.fields {
            for (index, spec) in declarations.iter().enumerate() {
                // Membership is only checkable for a declaration that names a
                // vocabulary; a type-only one has nothing to be a member of.
                // `load_field_vocabulary` is where flat and reified are told
                // apart — both yield the same term set, so everything below
                // reads one shape.
                if let Ok(Some(vocab)) = self.load_field_vocabulary(start, field, spec).await {
                    // A cycle among the terms' `also_reads` is the
                    // vocabulary's own finding, raised once per store.
                    if let Some(store) = spec
                        .vocabulary
                        .as_deref()
                        .and_then(|pointer| self.vocabulary_path(start, pointer))
                        && cycle_stores.insert(store.clone())
                    {
                        cycles.extend(vocab.reads_cycles().into_iter().map(|terms| {
                            Finding::ReadsCycle {
                                doc: store.clone(),
                                field: field.clone(),
                                terms,
                            }
                        }));
                    }
                    vocabs.push((field.clone(), index, spec.values, vocab));
                }
            }
        }
        if vocabs.is_empty() {
            return Ok(Vec::new());
        }
        // Which declaration governs which document is a question about the
        // tree, asked once here and answered per document below. A scope
        // whose anchor resolved to nothing is a finding of its own: a
        // declaration nobody is held to is a rule that silently stopped
        // applying.
        let scopes = self.field_scopes_of(start, &config).await?;
        let mut findings = cycles;
        if !scopes.unresolved().is_empty() {
            let surface = self
                .config_path(start)
                .await?
                .unwrap_or_else(|| link::normalize(start));
            for unresolved in scopes.unresolved() {
                findings.push(Finding::FieldScopeUnresolved {
                    doc: surface.clone(),
                    field: unresolved.field.clone(),
                    under: unresolved.under.clone(),
                    why: unresolved.why.clone(),
                });
            }
        }

        let settings = self.settings_documents(start).await?;

        // `documents` is the reachable set minus any shadowed attachment
        // payload — its `fields` values are an exhibit's, not this
        // workspace's, and `attach --opaque` promises never to read them (see
        // `reachable_documents`).
        for path in documents {
            // The config document's keys are settings, not a record's
            // values: its `created: ""` is the stamping policy switched
            // off, and a field declared under the same name has nothing
            // to say about it.
            if settings.contains(path) {
                continue;
            }
            let Ok(read) = self.read(path).await else {
                continue;
            };
            let doc = &read.doc;
            for (field, index, values, vocab) in &vocabs {
                // A declaration names a top-level key, a dotted path into a
                // mapping (`generated.how`), or a path through every item of
                // a list (`confirmed[].by`), and governs every value it
                // reaches. Nothing there: held to nothing.
                let terms = strings_at(&doc.meta, &FieldPath::parse(field));
                if terms.is_empty() {
                    continue;
                }
                // A vocabulary judges only the documents its declaration
                // governs: a task's `status` is not held to the proposals'
                // terms, and a document in neither scope is held to nothing.
                if scopes.index_for(&config, field, path) != Some(*index) {
                    continue;
                }
                for (_, term) in terms {
                    if vocab.accepts(&term) {
                        continue;
                    }
                    match values {
                        crate::config::OpenClosed::Closed => findings.push(Finding::UnknownTerm {
                            doc: path.clone(),
                            field: field.clone(),
                            value: term.clone(),
                            retired: vocab.is_retired(&term),
                        }),
                        crate::config::OpenClosed::Open => {
                            if let Some(suggestion) = prov_config::nearest_vocabulary_term(
                                &term,
                                &vocab.live_term_names(),
                            ) {
                                findings.push(Finding::TermNearMiss {
                                    doc: path.clone(),
                                    field: field.clone(),
                                    value: term.clone(),
                                    suggestion,
                                });
                            }
                        }
                    }
                }
            }
        }
        Ok(findings)
    }

    /// The documents whose keys are settings rather than a record's values:
    /// the config document the root points at and the workspace node, which
    /// in the ordinary case are the same file.
    async fn settings_documents(&self, start: &Path) -> Result<BTreeSet<PathBuf>> {
        let mut settings: BTreeSet<PathBuf> = self.config_path(start).await?.into_iter().collect();
        settings.extend(self.workspace_node().await.node);
        Ok(settings)
    }

    /// Check every value of a field declared `type: date` over the reachable
    /// document set — the same set and the same scoping as
    /// [`vocabulary_findings`](Self::vocabulary_findings), with a parse in
    /// place of a vocabulary. A value that is neither a calendar date, an
    /// instant, nor EDTF is a [`Finding::MalformedDate`].
    ///
    /// `date` is the one declared type `check` holds a value to. The others are
    /// carried uninterpreted: a `datetime` is what a machine stamps and a `str`
    /// is anything, but a `date` is what an archive files by, and a date view
    /// leaves a value it cannot read silently ungrouped — which is the failure
    /// this exists to name.
    async fn date_findings(
        &self,
        start: &Path,
        documents: &BTreeSet<PathBuf>,
    ) -> Result<Vec<Finding>> {
        let config = self.effective_config(start).await?;
        let dated: Vec<(String, usize)> = config
            .fields
            .iter()
            .flat_map(|(field, declarations)| {
                declarations
                    .iter()
                    .enumerate()
                    .filter(|(_, spec)| spec.ty == Some(FieldType::Extended(ExtKind::LocalDate)))
                    .map(move |(index, _)| (field.clone(), index))
            })
            .collect();
        if dated.is_empty() {
            return Ok(Vec::new());
        }
        // Unresolved scopes are `vocabulary_findings`'s to report; here a
        // declaration that governs nothing simply judges nothing.
        let scopes = self.field_scopes_of(start, &config).await?;
        let settings = self.settings_documents(start).await?;
        let mut findings = Vec::new();
        for path in documents {
            // Settings, not values — see `vocabulary_findings`.
            if settings.contains(path) {
                continue;
            }
            let Ok(read) = self.read(path).await else {
                continue;
            };
            let doc = &read.doc;
            for (field, index) in &dated {
                if scopes.index_for(&config, field, path) != Some(*index) {
                    continue;
                }
                // Only what is written as text is judged: YAML hands a bare
                // `1943` back as an integer, which is a year and needs no
                // saying, and an absent or null field is not a bad value.
                for (_, value) in strings_at(&doc.meta, &FieldPath::parse(field)) {
                    if let Err(err) = crate::grain::date::parse(&value) {
                        findings.push(Finding::MalformedDate {
                            doc: path.clone(),
                            field: field.clone(),
                            value: value.clone(),
                            why: err.message.to_string(),
                        });
                    }
                }
            }
        }
        Ok(findings)
    }

    /// Lint both config surfaces the workspace reads — the root's `prov:`
    /// frontmatter block and the dedicated config document — one
    /// [`Finding::ConfigIssue`] per key [`WorkspaceConfig::apply`] would silently
    /// ignore (a typo'd key, or a recognized axis with a value prov doesn't
    /// understand). Both are closed policy namespaces (the block is nested under
    /// one key; the config document is wholly policy), so `diagnose` runs fully on
    /// each without mistaking a user field for a setting. A no-op surface — no
    /// `prov:` block, no config document — contributes nothing.
    ///
    /// [`WorkspaceConfig::apply`]: crate::config::WorkspaceConfig::apply
    async fn config_findings(&self, start: &Path) -> Result<Vec<Finding>> {
        let mut findings = Vec::new();
        // The root's inline `prov:` block (the description home).
        if let Ok((_, root)) = self.load(start).await
            && let Some(block) = root.meta.get(crate::config::ROOT_CONFIG_KEY)
        {
            let doc = start.to_path_buf();
            findings.extend(crate::config::diagnose(block).into_iter().map(|issue| {
                Finding::ConfigIssue {
                    doc: doc.clone(),
                    issue,
                }
            }));
            if let Some(declared) = crate::config::spec_ahead(block) {
                findings.push(Finding::ConfigSpecAhead { doc, declared });
            }
        }
        // The workspace node, found by convention (spec §1 rule 1). Diagnosed
        // like any other policy home, plus the three things only a node can get
        // wrong: being shadowed, disagreeing with the pointed config document,
        // and naming a root that is not one.
        let located = self.workspace_node().await;
        // Resolved once, up front: the node and the pointed config document are
        // the *same file* in the ordinary case — a root that says
        // `config: prov.yaml` beside a `prov.yaml` — and diagnosing one file
        // twice would report every misspelled key in it twice.
        let pointed = self.config_path(start).await?;
        if let Some(node) = &located.node {
            for shadowed in &located.shadowed {
                findings.push(Finding::ShadowedWorkspaceNode {
                    node: node.clone(),
                    shadowed: shadowed.clone(),
                });
            }
            if let Ok((_, doc)) = self.load(node).await {
                // The generic policy diagnosis belongs to whichever pass reads
                // this file; when it is also the pointed config document, that
                // pass is the one below.
                if pointed.as_ref() != Some(node) {
                    findings.extend(crate::config::diagnose(&doc.meta).into_iter().map(|issue| {
                        Finding::ConfigIssue {
                            doc: node.clone(),
                            issue,
                        }
                    }));
                    if let Some(declared) = crate::config::spec_ahead(&doc.meta) {
                        findings.push(Finding::ConfigSpecAhead {
                            doc: node.clone(),
                            declared,
                        });
                    }
                }
                let mut config = crate::config::WorkspaceConfig::default();
                config.apply(&doc.meta);
                if let Some(named) = &config.root {
                    let named_path = PathBuf::from(named);
                    match self.load(&named_path).await {
                        Ok((_, root_doc)) => {
                            // A root that says something *here* contains it.
                            // Discovery honors the name anyway — a stated root
                            // is not a guess to be overruled — so the
                            // contradiction is only ever visible here.
                            if self.declares_local_parent(&named_path, &root_doc) {
                                findings.push(Finding::NamedRootContained {
                                    node: node.clone(),
                                    named: named_path,
                                });
                            }
                        }
                        Err(_) => findings.push(Finding::NamedRootMissing {
                            node: node.clone(),
                            named: named.clone(),
                        }),
                    }
                } else if let Some(root) = self.root_document().await?
                    && let Ok((_, root_doc)) = self.load(&root).await
                    // Only the root the node implies: a candidate the scan
                    // chose carries no `part_of` by construction.
                    && crate::discovery::is_contained_root_shape(&root_doc)
                    && self.declares_local_parent(&root, &root_doc)
                {
                    // The same contradiction with nothing named: discovery
                    // stops at the node and takes its `index`/`readme` as the
                    // root, `part_of` and all, so it is as invisible.
                    findings.push(Finding::ImpliedRootContained {
                        node: node.clone(),
                        root,
                    });
                }
            }
        }

        // The dedicated config document (the `config`-relation target).
        if let Some(config_doc) = pointed {
            // Two policy homes that are not the same file. The named one wins in
            // `build`; the disagreement is what nobody would otherwise see.
            if let Some(node) = &located.node
                && *node != config_doc
            {
                findings.push(Finding::ConfigHomesDisagree {
                    node: node.clone(),
                    named: config_doc.clone(),
                });
            }
            let (_, doc) = self.load(&config_doc).await?;
            findings.extend(crate::config::diagnose(&doc.meta).into_iter().map(|issue| {
                Finding::ConfigIssue {
                    doc: config_doc.clone(),
                    issue,
                }
            }));
            if let Some(declared) = crate::config::spec_ahead(&doc.meta) {
                findings.push(Finding::ConfigSpecAhead {
                    doc: config_doc.clone(),
                    declared,
                });
            }
        }
        Ok(findings)
    }

    /// A [`Finding::PayloadFixityMismatch`] per owned payload whose bytes no
    /// longer hash to the `content_hash` beside its value, and a
    /// [`Finding::PayloadOwnedTwice`] per value naming a file another value
    /// already owns — see [`crate::inline`]. Over the documents the census
    /// reached, as [`fixity_findings`](Self::fixity_findings) is.
    async fn payload_findings(&self, documents: &BTreeSet<PathBuf>) -> Result<Vec<Finding>> {
        if self.payloads().is_empty() {
            return Ok(Vec::new());
        }
        let mut findings = Vec::new();
        let mut owners: std::collections::BTreeMap<PathBuf, (PathBuf, String)> =
            std::collections::BTreeMap::new();
        for path in documents {
            let Ok(read) = self.read(path).await else {
                continue;
            };
            let doc = &read.doc;
            let meta = fig::Value::from(&doc.meta);
            for owned in crate::inline::owned_payloads(self.payloads(), path, &meta) {
                let address = owned.address.to_string();
                match owners.get(&owned.target) {
                    Some((owner, owner_address)) => {
                        findings.push(Finding::PayloadOwnedTwice {
                            doc: path.clone(),
                            address,
                            payload: owned.target.clone(),
                            owner: owner.clone(),
                            owner_address: owner_address.clone(),
                        });
                    }
                    None => {
                        owners.insert(owned.target.clone(), (path.clone(), address));
                    }
                }
                // A hash on record is always verified, as a sidecar's is; one
                // this build cannot compute is left alone, and a missing file
                // is the broken link the census already reports.
                let Some((at, recorded)) = owned.hash else {
                    continue;
                };
                if !crate::fixity::is_recognized(&recorded) {
                    continue;
                }
                let Ok(bytes) = self.read_bytes(&owned.target).await else {
                    continue;
                };
                let actual = crate::fixity::digest(&bytes);
                if actual != recorded {
                    findings.push(Finding::PayloadFixityMismatch {
                        doc: path.clone(),
                        address: at.to_string(),
                        payload: owned.target,
                        recorded,
                        actual,
                    });
                }
            }
        }
        Ok(findings)
    }

    /// Verify every recorded content checksum reachable from `start` — one
    /// [`Finding::FixityMismatch`] per document whose bytes no longer hash to what
    /// it recorded. This is the bit-rot pass, the integrity question link
    /// validation cannot answer: *are the bytes still the bytes?*
    ///
    /// It honors whatever hash is on record, independent of the workspace's
    /// fixity *setting* — the setting governs what is written, never what is
    /// checked, so a hash present on disk is always verified. A document with no
    /// recorded hash is skipped (a document predating fixity is not "corrupt"),
    /// and a digest prov does not recognize (a future algorithm) is left
    /// unverified rather than flagged. The reachable set is exactly the one
    /// [`orphans`](Self::orphans) uses.
    ///
    /// The bytes a document's hash covers depend on its shape: a document that
    /// points `content` at a sibling (an attachment payload, or a separated prose
    /// body) hashes *that file*; a combined document hashes its own body.
    ///
    /// A **shadowed** payload (`attach --opaque`) is excluded from the loop below
    /// via [`reachable_documents`](Self::reachable_documents) — it is never
    /// parsed for a `content_hash` of its *own*, because that field, if present,
    /// belongs to the exhibit, not this workspace. Its actual fixity is still
    /// checked: the sidecar beside it is an ordinary (unshadowed) document whose
    /// own `content_hash` covers the payload's bytes via `content_attr`, so that
    /// check runs the normal way, through the sidecar.
    async fn fixity_findings(
        &self,
        start: &Path,
        documents: &BTreeSet<PathBuf>,
    ) -> Result<Vec<Finding>> {
        let mut findings = Vec::new();
        // Documents whose recorded hash covers their own body — see
        // [`Finding::LegacyBodyHash`]. Counted here rather than in a pass of its
        // own because this loop already has the two facts it takes, so the
        // report costs no read that `check` was not making anyway.
        let mut body_hashed: (usize, Option<PathBuf>) = (0, None);
        // The recorded hashes, in document order. The bytes each covers go to
        // `Digests`, which hashes them while the loop reads on — on every core,
        // with the `parallel` feature — and hands the digests back in the same
        // order once the loop is done.
        let mut recorded_hashes: Vec<(&PathBuf, String)> = Vec::new();
        let mut digests = crate::fixity::Digests::new();
        for path in documents {
            // A reached payload file (a `.png`) will not parse as a document —
            // skip it; it is verified through its sidecar, not on its own.
            let Ok(read) = self.read(path).await else {
                continue;
            };
            let doc = &read.doc;
            let meta = fig::Value::from(&doc.meta);
            let Some(recorded) = meta.get("content_hash").and_then(fig::Value::as_str) else {
                continue;
            };
            if !crate::fixity::is_recognized(recorded) {
                continue;
            }
            // What the hash covers: the `content` sibling if this document points
            // at one, the `manifest` document if it stands for a directory, else
            // the document's own body. A manifest node pinning its manifest is
            // the same relationship an attachment sidecar has with its payload —
            // and it is what makes the per-row digests inside worth anything,
            // since a rewritten row is then a rewritten file the node has hashed.
            match doc.content_attr().or_else(|| doc.manifest_attr()) {
                Some(raw) => {
                    let dir = path.parent().unwrap_or(Path::new(""));
                    let target = link::normalize(dir.join(raw));
                    // A missing payload is a broken-`content` matter, not a
                    // fixity one — leave it for that check, don't double-report.
                    if self.push_file_digest(&mut digests, &target).await.is_err() {
                        continue;
                    }
                }
                // Neither pointer: the hash covers this document's own parsed
                // body. Still verified — a hash on record is always checked —
                // but it is a hash nothing maintains, so note the document and
                // report the population once the walk is done.
                None => {
                    body_hashed.0 += 1;
                    body_hashed.1.get_or_insert_with(|| path.clone());
                    digests.push(doc.body.as_bytes().to_vec());
                }
            }
            recorded_hashes.push((path, recorded.to_string()));
        }
        for ((path, recorded), actual) in recorded_hashes.into_iter().zip(digests.finish()) {
            if actual != recorded {
                findings.push(Finding::FixityMismatch {
                    doc: path.clone(),
                    recorded,
                    actual,
                });
            }
        }
        if let (count, Some(example)) = body_hashed {
            findings.push(Finding::LegacyBodyHash {
                root: start.to_path_buf(),
                count,
                example,
            });
        }
        Ok(findings)
    }

    /// Compare every reachable manifest against the directory it covers —
    /// [`Finding::ManifestDrift`] for a disagreement, and
    /// [`Finding::ManifestMalformed`] for a manifest that will not parse as one.
    ///
    /// The bulk-attachment counterpart of the orphan pass, and it exists for the
    /// same reason: a file nothing accounts for should be visible. The covered
    /// files are *not* documents, so the orphan walk cannot see them, and they
    /// are not in the census, so nothing else can either — which is why a
    /// manifest claims its root **completely**. Anything opaque under it that no
    /// row names is drift, and any row whose file is gone is drift the other way.
    ///
    /// **One directory walk, no file reads.** That bound is the reason this can
    /// run in every `check` over an archive of ten thousand photographs. What it
    /// cannot see — a file still present, still listed, with different bytes —
    /// costs a full read of the archive and is
    /// [`verify_manifest`](Workspace::verify_manifest), run on purpose.
    ///
    /// A malformed manifest yields *only* that finding for its directory: with
    /// no trustworthy row set there is nothing to compare a listing against, and
    /// reporting every file in the directory as unlisted would bury the one
    /// finding that matters under ten thousand that do not.
    async fn manifest_findings(&self, documents: &BTreeSet<PathBuf>) -> Result<Vec<Finding>> {
        let mut findings = Vec::new();
        for path in documents {
            let Ok(read) = self.read(path).await else {
                continue;
            };
            let doc = &read.doc;
            let Some(raw) = doc.manifest_attr() else {
                continue;
            };
            let manifest_doc = link::resolve(path, raw);
            // An absent manifest is the census's broken-link finding, already
            // raised against the node; saying it twice in different words helps
            // nobody.
            if !self.exists(&manifest_doc).await? {
                continue;
            }
            let manifest = match self.graph().read_manifest(&manifest_doc).await {
                Ok(manifest) => manifest,
                Err(error) => {
                    findings.push(Finding::ManifestMalformed {
                        doc: manifest_doc,
                        error: error.to_string(),
                    });
                    continue;
                }
            };
            let root = manifest.covered_root(&manifest_doc);
            if !self.is_dir_here(&root).await {
                // Its files are kept somewhere else, and this device was told
                // so: nothing here to compare, and nothing broken.
                if manifest.held.is_some() {
                    continue;
                }
                findings.push(Finding::BrokenLink {
                    doc: manifest_doc,
                    site: LinkSite::field(prov_graph::manifest::ROOT_KEY),
                    target: manifest.root.clone(),
                });
                continue;
            }

            let on_disk = self
                .graph()
                .scan_excluding(&root, manifest.verbatim, &manifest.exclude)
                .await?;
            let (missing, extra) = prov_graph::manifest::diff(&manifest.files, &on_disk);
            if !missing.is_empty() || !extra.is_empty() {
                findings.push(Finding::ManifestDrift {
                    node: path.clone(),
                    manifest: manifest_doc,
                    missing,
                    extra,
                });
            }
        }
        Ok(findings)
    }

    /// [`Finding::AlbumMalformed`] for an album that cannot be read as one, and
    /// [`Finding::AlbumPickMissing`] for each pick its source no longer lists.
    ///
    /// Reads each album's source manifest once, and no photograph: whether a
    /// pick is still in the archive is a question about the rows, which is
    /// what makes it cheap enough for every `check`, held archive or not.
    async fn album_findings(&self, documents: &BTreeSet<PathBuf>) -> Result<Vec<Finding>> {
        use prov_graph::graph::album::SourceError;
        let mut findings = Vec::new();
        for path in documents {
            let album = match self.graph().album_of(path).await {
                Ok(Some(album)) => album,
                Ok(None) => continue,
                Err(error) => {
                    // Unreadable as a document is another finding's business.
                    if self.read(path).await.is_ok() {
                        findings.push(Finding::AlbumMalformed {
                            doc: path.clone(),
                            error: error.to_string(),
                        });
                    }
                    continue;
                }
            };
            let source = match self.graph().album_source(path, &album).await {
                Ok(source) => source,
                // The census reports a link to nothing, once.
                Err(SourceError::Unresolved) => continue,
                Err(SourceError::Malformed(error)) => {
                    findings.push(Finding::AlbumMalformed {
                        doc: path.clone(),
                        error: error.to_string(),
                    });
                    continue;
                }
            };
            let listed: std::collections::HashSet<&str> = source
                .manifest
                .files
                .iter()
                .filter_map(|row| row.hash.as_deref())
                .collect();
            for pick in &album.picks {
                if !listed.contains(pick.hash.as_str()) {
                    findings.push(Finding::AlbumPickMissing {
                        album: path.clone(),
                        source: source.node.clone(),
                        hash: pick.hash.clone(),
                    });
                }
            }
        }
        Ok(findings)
    }

    /// The content documents in the workspace's *reached* directories that
    /// nothing reachable from `start` links to — [`Finding::Orphan`] for each. The
    /// reachable set is `start` itself plus every path a census link resolves to
    /// (any relation, a body wikilink, or an id through the registry); a
    /// case-mismatched link counts its *actual* on-disk file as reached, so a file
    /// is never both case-mismatched and orphaned. Findings are sorted by path for
    /// a stable report.
    ///
    /// Scope is **reachability-bounded** (DESIGN §8): only directories a linked
    /// document already occupies are scanned, and never recursively — a
    /// subdirectory nothing links into (a vendored tree, a nested prov
    /// workspace, a `scratch/` folder) is not read and yields no orphans. A new
    /// directory enters scope by an explicit act that links into it (`new`,
    /// `adopt`, `attach`, a `mirror` import); `check` then keeps it honest. The
    /// deliberate trade: a document dropped into a not-yet-linked folder is
    /// invisible here rather than flagged — with one exception, which is
    /// [`missing_containment`](Self::missing_containment): a document that names
    /// its own parent has said it belongs here, and that claim is evidence a
    /// reachability bound cannot reach past. `island` is what that pass found,
    /// and it is excluded here so one broken forward link is one finding: an
    /// island member is unreachable *through its island*, and repairing the
    /// island's entry point brings the whole of it back into the tree.
    ///
    /// Orphanhood is relative to `start`: run from the workspace root (the usual
    /// case) it means "on disk in a known directory but unlinked."
    async fn orphans(
        &self,
        start: &Path,
        reachable: &BTreeSet<PathBuf>,
        island: &BTreeSet<PathBuf>,
    ) -> Result<Vec<Finding>> {
        // Scan only the directories the reachable set occupies (their direct
        // children), never descending into unreached subdirectories.
        let reached_dirs = Self::reached_dirs(reachable);
        // A verbatim manifest claims the documents under its root, so a link
        // into that directory must not turn its `index.html` into an orphan.
        let verbatim = self.graph().verbatim_roots_reached(reachable).await;
        let mut docs: Vec<PathBuf> = Vec::new();
        let mut payloads: BTreeSet<PathBuf> = BTreeSet::new();
        let reached: FastSet<&std::ffi::OsStr> = reachable.iter().map(|p| p.as_os_str()).collect();
        for path in self.direct_child_files(&reached_dirs).await? {
            if reached.contains(path.as_os_str()) || island.contains(&path) {
                continue;
            }
            if verbatim.iter().any(|root| path.starts_with(root)) {
                continue;
            }
            if ContentFormat::from_extension(&path).is_some() {
                docs.push(path);
            } else if let Some(payload) = self.attachment_payload(&path).await {
                // An attachment sidecar is a content node (spec §4), so it is
                // orphaned like a document. Any other whole-file document here
                // — a config, the registry, a vocabulary, a manifest store — is
                // machinery, which nothing is expected to link. The read that
                // tells them apart is paid only for the unreached ones.
                payloads.insert(payload);
                docs.push(path);
            }
        }
        // A payload prov can parse (`attach --opaque` on a `.md`) goes with its
        // card: adopting the card brings it back, so it is not a second orphan.
        docs.retain(|doc| !payloads.contains(doc));
        docs.sort();
        Ok(docs
            .into_iter()
            .map(|doc| Finding::Orphan {
                doc,
                root: link::normalize(start),
            })
            .collect())
    }

    /// The **disconnected islands**: every document outside the reachable graph
    /// whose `part_of` chain lands inside it, and the
    /// [`Finding::MissingContainment`] for each one whose named parent does not
    /// list it back. Also returns the island's full membership, which
    /// [`orphans`](Self::orphans) excludes so one broken link is one finding.
    ///
    /// This is the one pass in `check` whose scan is **not** reachability-bounded,
    /// and it has to be: "what does the workspace fail to reach?" is precisely the
    /// question a reachability bound cannot answer, so the bounded orphan sweep
    /// finds only the orphans *adjacent* to the tree and a whole unlinked subtree
    /// stays silent (see [`Finding::MissingContainment`]). The scan reads every
    /// content document on disk that nothing reaches; what keeps that from
    /// becoming a report about someone else's files is the claim itself. A
    /// vendored tree, a nested prov workspace, a `scratch/` folder — none of them
    /// name a parent in *this* workspace, so none of them appear here, and DESIGN
    /// §8's trade is preserved where it was actually protecting something.
    ///
    /// prov's own parked bytes are skipped outright: a recycled document keeps
    /// the `part_of` it had when it was binned, and reading that as a claim would
    /// report every deleted file as an island the moment it was deleted.
    ///
    /// Membership is a closure, not a single step: an island's interior claims
    /// the island, not the tree, so the set grows until it stops growing. That is
    /// what makes a stack of unlinked years — `Daily/2025`, then `Daily/2025/10`
    /// beneath it — resolve in one run instead of one run per layer.
    async fn missing_containment(
        &self,
        start: &Path,
        reachable: &BTreeSet<PathBuf>,
    ) -> Result<(Vec<Finding>, BTreeSet<PathBuf>)> {
        let empty = BTreeSet::new();
        // No spanning relation, no containment to be missing from.
        let Ok((spanning, inverse)) = self.spanning_pair() else {
            return Ok((Vec::new(), empty));
        };
        let parked = self.parked_dirs(start).await?;

        // Every unreached content node that names a parent, in path order so the
        // closure below and the findings it produces are deterministic. That is
        // every prose document, and every whole-file document that turns out to
        // be an attachment sidecar (spec §4: "an ordinary content node"); the
        // rest of the whole-file documents are machinery and claim nothing.
        let mut claims: Vec<(PathBuf, PathBuf)> = Vec::new();
        let mut payloads: Vec<(PathBuf, PathBuf)> = Vec::new();
        // Asked once per document on disk: a hash lookup, not an ordered one.
        let reached: FastSet<&std::ffi::OsStr> = reachable.iter().map(|p| p.as_os_str()).collect();
        for doc in self.all_documents().await? {
            if reached.contains(doc.as_os_str()) || parked.iter().any(|dir| doc.starts_with(dir)) {
                continue;
            }
            let Ok(read) = self.read(&doc).await else {
                continue;
            };
            let parsed = &read.doc;
            if ContentFormat::from_extension(&doc).is_none() {
                let Some(payload) = parsed
                    .is_attachment()
                    .then(|| parsed.content_path(&doc))
                    .flatten()
                else {
                    continue;
                };
                payloads.push((doc.clone(), payload));
            }
            if let Some(parent) = self.single_target(parsed, &inverse, &doc) {
                claims.push((doc, parent));
            }
        }

        // A claim on the tree makes an island member; a claim on a member does
        // too. Repeat until nothing new joins.
        let mut island: BTreeSet<PathBuf> = BTreeSet::new();
        loop {
            let before = island.len();
            for (doc, parent) in &claims {
                if !island.contains(doc)
                    && (reached.contains(parent.as_os_str()) || island.contains(parent))
                {
                    island.insert(doc.clone());
                }
            }
            if island.len() == before {
                break;
            }
        }

        // The entry points: a member whose parent does not list it. Its
        // neighbours further in are already accounted for by their own parents,
        // and become reachable the moment this entry is written.
        let mut findings = Vec::new();
        for (doc, parent) in &claims {
            if !island.contains(doc) {
                continue;
            }
            let Ok(read) = self.read(parent).await else {
                continue;
            };
            let parent_doc = &read.doc;
            if self
                .entry_index(parent_doc, &spanning, parent, doc)
                .is_some()
            {
                continue;
            }
            // An archive claimed in bulk is accounted for by its manifest, and
            // its rows are pinned in a document the tree does reach — the same
            // exclusion `attach --all` makes.
            if self.graph().under_manifest(doc).await? {
                continue;
            }
            findings.push(Finding::MissingContainment {
                doc: doc.clone(),
                parent: parent.clone(),
            });
        }
        // A member card's payload comes back with the card, so the orphan sweep
        // must not report it either.
        for (card, payload) in payloads {
            if island.contains(&card) {
                island.insert(payload);
            }
        }
        Ok((findings, island))
    }
}

/// A block of YAML indented to sit under a finding's line.
fn indent(yaml: &str) -> String {
    yaml.lines()
        .map(|line| format!("    {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::Minter;
    use prov_graph::exec::block_on;
    use prov_graph::fs::StdFs;
    use prov_graph::link::LinkStyle;
    use prov_store::index::FileIndex;
    // The three id round-trips below assert that the repair *clears the
    // finding*, so they name a `Fix` from the module downstream of this one.
    use crate::remedy::{Fix, Warrant};

    pub(super) use prov_testkit::write;
    pub(super) fn tempdir(tag: &str) -> prov_testkit::Scratch {
        prov_testkit::scratch("check", tag)
    }

    #[test]
    fn a_shadowed_workspace_node_is_reported_not_refused() {
        let dir = tempdir("shadowed-node");
        write(&dir, "index.md", "---\ntitle: Home\n---\n");
        write(&dir, "prov.yaml", "workspace_id: notes\n");
        write(&dir, "config/prov.yaml", "workspace_id: stale\n");
        let ws = Workspace::builder(StdFs).root(&dir).build();

        let findings = block_on(ws.check("index.md")).unwrap();
        assert!(
            findings.iter().any(|f| matches!(
                f,
                Finding::ShadowedWorkspaceNode { node, shadowed }
                    if node == Path::new("prov.yaml")
                        && shadowed == Path::new("config/prov.yaml")
            )),
            "{findings:?}"
        );
        // Still discoverable — the whole point of a finding over a refusal.
        assert!(matches!(
            block_on(crate::discovery::discover(&StdFs, &dir)).unwrap(),
            crate::discovery::Discovery::Found(_)
        ));
    }

    #[test]
    fn two_policy_homes_that_are_not_the_same_file_are_reported() {
        let dir = tempdir("homes-disagree");
        write(
            &dir,
            "index.md",
            "---\ntitle: Home\nconfig: settings.yaml\n---\n",
        );
        write(&dir, "prov.yaml", "workspace_id: from_node\n");
        write(&dir, "settings.yaml", "workspace_id: from_pointer\n");
        let ws = Workspace::builder(StdFs).root(&dir).build();

        let findings = block_on(ws.check("index.md")).unwrap();
        assert!(
            findings.iter().any(|f| matches!(
                f,
                Finding::ConfigHomesDisagree { node, named }
                    if node == Path::new("prov.yaml") && named == Path::new("settings.yaml")
            )),
            "{findings:?}"
        );
    }

    #[test]
    fn one_file_serving_as_both_policy_homes_is_no_finding_and_is_diagnosed_once() {
        // The ordinary shape, and this repository's own: a `prov.yaml` the root
        // also names through `config:`. It must not disagree with itself, and a
        // misspelling in it must be reported once rather than once per pass.
        let dir = tempdir("homes-agree");
        write(
            &dir,
            "index.md",
            "---\ntitle: Home\nconfig: prov.yaml\n---\n",
        );
        write(&dir, "prov.yaml", "references:\n  notaton: markdown\n");
        let ws = Workspace::builder(StdFs).root(&dir).build();

        let findings = block_on(ws.check("index.md")).unwrap();
        assert!(
            !findings
                .iter()
                .any(|f| matches!(f, Finding::ConfigHomesDisagree { .. })),
            "{findings:?}"
        );
        assert_eq!(
            findings
                .iter()
                .filter(|f| matches!(f, Finding::ConfigIssue { .. }))
                .count(),
            1,
            "the one file is diagnosed once: {findings:?}"
        );
    }

    /// A library linking into the book it holds by path has bridged two
    /// workspaces; the same reference spelled `id:book/<id>` is the foreign
    /// edge the boundary is made of, and is not reported.
    #[test]
    fn a_path_link_into_a_nested_workspace_is_reported() {
        let dir = tempdir("nested-link");
        write(
            &dir,
            "index.md",
            "---\ntitle: Home\n---\nSee [the book](book/README.md) and [chapter one](id:book/ch1).\n",
        );
        write(
            &dir,
            "book/prov.yaml",
            "workspace_id: book\nroot: README.md\n",
        );
        write(&dir, "book/README.md", "---\ntitle: The Book\n---\n");
        let ws = Workspace::builder(StdFs).root(&dir).build();

        let findings = block_on(ws.check("index.md")).unwrap();
        let bridged: Vec<_> = findings
            .iter()
            .filter(|f| matches!(f, Finding::LinkIntoNestedWorkspace { .. }))
            .collect();
        assert!(
            matches!(
                bridged.as_slice(),
                [Finding::LinkIntoNestedWorkspace { doc, target, workspace, .. }]
                    if doc == Path::new("index.md")
                        && target == "book/README.md"
                        && workspace == Path::new("book")
            ),
            "{findings:?}"
        );
    }

    /// A preset directory is laid out like a workspace's root — a node and the
    /// stores beside it — but holds no root document, so it is configuration
    /// to be applied and not a workspace. A link to its node is an ordinary
    /// local link, as `docs/config-vocab.md`'s to `/presets/tasks/prov.yaml`
    /// is in prov's own repository.
    #[test]
    fn a_link_into_a_preset_directory_is_not_reported() {
        let dir = tempdir("preset-not-nested");
        write(
            &dir,
            "index.md",
            "---\ntitle: Home\n---\nSee [the preset](presets/tasks/prov.yaml).\n",
        );
        write(
            &dir,
            "presets/tasks/prov.yaml",
            "fields:\n  status:\n    values: closed\n    vocabulary: '[Statuses](/vocab/statuses.yaml)'\n",
        );
        write(
            &dir,
            "presets/tasks/vocab/statuses.yaml",
            "terms:\n  open: {}\n  done: {}\n",
        );
        let ws = Workspace::builder(StdFs).root(&dir).build();

        let findings = block_on(ws.check("index.md")).unwrap();
        assert!(
            !findings
                .iter()
                .any(|f| matches!(f, Finding::LinkIntoNestedWorkspace { .. })),
            "{findings:?}"
        );
    }

    #[test]
    fn two_nested_workspaces_declaring_one_name_are_reported() {
        let dir = tempdir("nested-shared-name");
        write(&dir, "index.md", "---\ntitle: Home\n---\n");
        for at in ["shelf/book", "attic/book"] {
            write(
                &dir,
                &format!("{at}/prov.yaml"),
                "workspace_id: book\nroot: README.md\n",
            );
            write(
                &dir,
                &format!("{at}/README.md"),
                "---\ntitle: The Book\n---\n",
            );
        }
        let ws = Workspace::builder(StdFs).root(&dir).build();

        let findings = block_on(ws.check("index.md")).unwrap();
        assert!(
            findings.iter().any(|f| matches!(
                f,
                Finding::NestedWorkspaceNameShared { name, roots }
                    if name == "book"
                        && roots == &[PathBuf::from("attic/book"), PathBuf::from("shelf/book")]
            )),
            "{findings:?}"
        );
    }

    #[test]
    fn a_named_root_that_is_not_there_is_reported() {
        let dir = tempdir("named-root-missing");
        write(&dir, "index.md", "---\ntitle: Home\n---\n");
        write(&dir, "prov.yaml", "root: hoem.md\n");
        let ws = Workspace::builder(StdFs).root(&dir).build();

        let findings = block_on(ws.check("index.md")).unwrap();
        assert!(
            findings.iter().any(|f| matches!(
                f,
                Finding::NamedRootMissing { node, named }
                    if node == Path::new("prov.yaml") && named == "hoem.md"
            )),
            "{findings:?}"
        );
    }

    #[test]
    fn a_named_root_that_says_it_is_contained_is_reported() {
        // Discovery honors the name — a stated root is not a guess to overrule —
        // so the contradiction is visible only here.
        let dir = tempdir("named-root-contained");
        write(
            &dir,
            "index.md",
            "---\ntitle: Home\ncontents:\n- home.md\n---\n",
        );
        write(
            &dir,
            "home.md",
            "---\ntitle: Home\npart_of: index.md\n---\n",
        );
        write(&dir, "prov.yaml", "root: home.md\n");
        let ws = Workspace::builder(StdFs).root(&dir).build();

        let findings = block_on(ws.check("index.md")).unwrap();
        assert!(
            findings.iter().any(|f| matches!(
                f,
                Finding::NamedRootContained { node, named }
                    if node == Path::new("prov.yaml") && named == Path::new("home.md")
            )),
            "{findings:?}"
        );
    }

    #[test]
    fn a_named_root_that_says_what_contains_it_elsewhere_is_not_reported() {
        // A workspace inside a workspace: the node names the root, and the root
        // says `part_of` an id in *another* workspace. That names nothing here —
        // no census entry, no spanning parent, no link to break — so `check`
        // must be silent about the whole shape, not merely about this finding.
        let dir = tempdir("named-root-foreign-parent");
        write(
            &dir,
            "README.md",
            "---\ntitle: Inner\npart_of: id:outer/abc123\ncontents:\n- '[Note](/note.md)'\n---\n",
        );
        write(
            &dir,
            "note.md",
            "---\ntitle: Note\npart_of: '[Inner](/README.md)'\n---\n",
        );
        write(&dir, "prov.yaml", "workspace_id: inner\nroot: README.md\n");
        let ws = Workspace::builder(StdFs)
            .root(&dir)
            .workspace_id("inner")
            .build();

        assert_eq!(
            block_on(ws.check("README.md")).unwrap(),
            vec![],
            "a foreign parent on the named root costs the workspace nothing"
        );
    }

    #[test]
    fn a_named_root_whose_parent_resolves_locally_is_still_reported() {
        // The two spellings that look foreign and are not. A reference qualified
        // with the workspace's *own* name is local (`resolve_link_with`), so
        // such a root has a real parent, and so does one whose parent is a
        // plain path.
        for (tag, parent) in [
            ("named-root-self-qualified", "id:inner/abc123"),
            ("named-root-local-path", "'[Home](/index.md)'"),
        ] {
            let dir = tempdir(tag);
            write(
                &dir,
                "index.md",
                "---\ntitle: Home\ncontents:\n- '[Home](/home.md)'\n---\n",
            );
            write(
                &dir,
                "home.md",
                format!("---\ntitle: Home\npart_of: {parent}\n---\n"),
            );
            write(&dir, "prov.yaml", "workspace_id: inner\nroot: home.md\n");
            let ws = Workspace::builder(StdFs)
                .root(&dir)
                .workspace_id("inner")
                .build();

            let findings = block_on(ws.check("index.md")).unwrap();
            assert!(
                findings.iter().any(|f| matches!(
                    f,
                    Finding::NamedRootContained { node, named }
                        if node == Path::new("prov.yaml") && named == Path::new("home.md")
                )),
                "{tag}: {findings:?}"
            );
        }
    }

    #[test]
    fn an_implied_root_whose_parent_resolves_locally_is_reported() {
        // No `root` key: the node implies `index.md` (discovery's last resort
        // for a directory with a node and no candidate). A parent here is the
        // same contradiction a named root's is, and as invisible without this.
        for (tag, parent, reported) in [
            ("implied-root-self-qualified", "id:inner/abc123", true),
            ("implied-root-local-path", "'[Notes](/notes.md)'", true),
            ("implied-root-foreign", "id:outer/abc123", false),
        ] {
            let dir = tempdir(tag);
            write(
                &dir,
                "index.md",
                format!(
                    "---\ntitle: Home\npart_of: {parent}\ncontents:\n- '[Notes](/notes.md)'\n---\n"
                ),
            );
            write(
                &dir,
                "notes.md",
                "---\ntitle: Notes\npart_of: '[Home](/index.md)'\n---\n",
            );
            write(&dir, "prov.yaml", "workspace_id: inner\n");
            let ws = Workspace::builder(StdFs)
                .root(&dir)
                .workspace_id("inner")
                .build();
            assert_eq!(
                block_on(ws.root_document()).unwrap(),
                Some(PathBuf::from("index.md")),
                "{tag}: the node implies the root"
            );

            let findings = block_on(ws.check("index.md")).unwrap();
            assert_eq!(
                findings.iter().any(|f| matches!(
                    f,
                    Finding::ImpliedRootContained { node, root }
                        if node == Path::new("prov.yaml") && root == Path::new("index.md")
                )),
                reported,
                "{tag}: {findings:?}"
            );
            assert!(
                !findings
                    .iter()
                    .any(|f| matches!(f, Finding::NamedRootContained { .. })),
                "{tag}: nothing is named — {findings:?}"
            );
        }
    }

    #[test]
    fn a_malformed_root_key_is_diagnosed_like_any_other_config_value() {
        let dir = tempdir("named-root-malformed");
        write(&dir, "index.md", "---\ntitle: Home\n---\n");
        write(&dir, "prov.yaml", "root: docs/index.md\n");
        let ws = Workspace::builder(StdFs).root(&dir).build();

        let findings = block_on(ws.check("index.md")).unwrap();
        assert!(
            findings.iter().any(|f| matches!(
                f,
                Finding::ConfigIssue { doc, issue }
                    if doc == Path::new("prov.yaml")
                        && matches!(
                            issue.kind,
                            crate::config::ConfigIssueKind::MalformedRoot { .. }
                        )
            )),
            "{findings:?}"
        );
        // Ignored, not half-honored: no dangling-name finding follows, because
        // `apply` never took the value.
        assert!(
            !findings
                .iter()
                .any(|f| matches!(f, Finding::NamedRootMissing { .. })),
            "{findings:?}"
        );
    }

    #[test]
    fn a_body_hash_a_workspace_kept_from_the_retired_tier_is_reported_once() {
        // A workspace that ran the retired `fixity: all` tier has a
        // `content_hash` in every combined document. They are still *verified*
        // — a hash on record is always checked — but nothing restamps one after
        // an edit, so the population is reported so the author can settle it.
        let dir = tempdir("legacy-body-hash");
        write(&dir, "index.md", "---\ncontents:\n- a.md\n- b.md\n---\n");
        for (name, body) in [("a.md", "alpha\n"), ("b.md", "beta\n")] {
            write(
                &dir,
                name,
                format!(
                    "---\npart_of: index.md\ncontent_hash: {}\n---\n{body}",
                    crate::fixity::digest(body.as_bytes())
                ),
            );
        }
        let ws = Workspace::builder(StdFs).root(&dir).build();

        // One finding for two documents: reporting each would mean one per
        // document in exactly the workspaces that have the problem.
        let findings = block_on(ws.check("index.md")).unwrap();
        assert!(
            matches!(
                findings.as_slice(),
                [Finding::LegacyBodyHash { count: 2, .. }]
            ),
            "{findings:?}"
        );

        // Diagnosis only: unsetting the field and keeping it are both
        // defensible, and prov does not pick.
        assert_eq!(block_on(ws.remedies(&findings[0])).unwrap().len(), 0);

        // The checksums still do their job in the meantime — corrupt one body
        // and the mismatch is raised alongside.
        std::fs::write(dir.join("a.md"), "---\npart_of: index.md\ncontent_hash: sha256:0000000000000000000000000000000000000000000000000000000000000000\n---\nalpha\n").unwrap();
        let findings = block_on(ws.check("index.md")).unwrap();
        assert!(
            findings.iter().any(
                |f| matches!(f, Finding::FixityMismatch { doc, .. } if doc == Path::new("a.md"))
            ),
            "a recorded hash is verified whatever the setting says: {findings:?}"
        );

        // Unsetting the field is what clears it, and nothing else has to move.
        for name in ["a.md", "b.md"] {
            let text = std::fs::read_to_string(dir.join(name)).unwrap();
            let kept: String = text
                .lines()
                .filter(|l| !l.starts_with("content_hash:"))
                .map(|l| format!("{l}\n"))
                .collect();
            std::fs::write(dir.join(name), kept).unwrap();
        }
        assert_eq!(block_on(ws.check("index.md")).unwrap(), vec![]);
    }

    #[test]
    fn a_clean_workspace_has_no_findings() {
        let dir = tempdir("clean");
        write(&dir, "index.md", "---\ncontents:\n- a.md\n---\n");
        write(&dir, "a.md", "---\npart_of: index.md\n---\n");
        let ws = Workspace::builder(StdFs).root(&dir).build();
        assert_eq!(block_on(ws.check("index.md")).unwrap(), vec![]);
    }

    /// `check` is many passes over one graph, and several of them want the same
    /// documents. The read scope it opens is what makes that composition cost
    /// one read per document instead of one per pass.
    #[test]
    fn check_reads_each_document_once() {
        let dir = tempdir("memo");
        write(&dir, "index.md", "---\ncontents:\n- a.yaml\n---\n");
        write(
            &dir,
            "a.yaml",
            format!(
                "part_of: index.md\ncontent: a.md\ncontent_hash: {}\n",
                crate::fixity::digest(b"alpha\n")
            ),
        );
        write(&dir, "a.md", "alpha\n");
        let fs = crate::fs_faults::CountingFs::default();
        let ws = Workspace::builder(fs.clone()).root(&dir).build();

        assert_eq!(block_on(ws.check("index.md")).unwrap(), vec![]);
        // `a.yaml` is wanted by the walk (for the census) and again by the
        // fixity pass (for the hash it records) at the very least.
        assert_eq!(
            fs.doc_reads(&dir, "a.yaml"),
            1,
            "a document was read more than once inside one `check`"
        );
        assert_eq!(fs.doc_reads(&dir, "index.md"), 1);
    }

    /// A bare walk — no `check`, no verb, nothing composed on top — still reads
    /// each document three times without a scope: once to descend into it, once
    /// as the inverse check reads every spanning child to see whether it points
    /// back, and once more when a `[[alias]]` link sends the title index over
    /// the reached directories. So the walk opens its own scope rather than
    /// waiting for a caller to think of it.
    #[test]
    fn a_walk_reads_each_document_once() {
        let dir = tempdir("memo-walk");
        write(
            &dir,
            "index.md",
            "---\ntitle: Root\ncontents:\n- a.md\n---\nsee [[A]]\n",
        );
        write(&dir, "a.md", "---\ntitle: A\npart_of: index.md\n---\n");
        let fs = crate::fs_faults::CountingFs::default();
        let ws = Workspace::builder(fs.clone()).root(&dir).build();

        block_on(ws.backlinks_to("index.md", "a.md")).unwrap();
        assert_eq!(
            fs.doc_reads(&dir, "a.md"),
            1,
            "a document was read more than once inside one walk"
        );
        assert_eq!(fs.doc_reads(&dir, "index.md"), 1);
    }

    /// The scope is bounded by the operation, so a second `check` re-reads
    /// everything. That is the property that lets the memo have no invalidation
    /// policy at all: it never outlives the operation that opened it.
    #[test]
    fn a_second_check_reads_the_documents_again() {
        let dir = tempdir("memo-scope");
        write(&dir, "index.md", "---\ncontents:\n- a.md\n---\n");
        write(&dir, "a.md", "---\npart_of: index.md\n---\n");
        let fs = crate::fs_faults::CountingFs::default();
        let ws = Workspace::builder(fs.clone()).root(&dir).build();

        block_on(ws.check("index.md")).unwrap();
        block_on(ws.check("index.md")).unwrap();
        assert_eq!(
            fs.doc_reads(&dir, "a.md"),
            2,
            "a memo outlived the operation that opened it"
        );
    }

    #[test]
    fn check_flags_and_fixes_a_stale_id_link_label() {
        use prov_graph::link::{Addressing, ReferenceStyle, Wrapper};
        use prov_graph::relation::{Relation, RelationSet};

        let by_id_labeled = ReferenceStyle {
            wrapper: Wrapper::Markdown,
            addressing: Addressing::Id,
            label: true,
            path_style: LinkStyle::default(),
        };
        let relations = RelationSet::new()
            .with(Relation::many("contents").inverse("part_of"))
            .with(
                Relation::one("part_of")
                    .inverse("contents")
                    .style(by_id_labeled),
            )
            .spanning("contents");

        let dir = tempdir("stale-label");
        write(&dir, "index.md", "---\ntitle: Root\n---\n");
        let mut w = Workspace::builder(StdFs)
            .root(&dir)
            .relations(relations)
            .identity(Minter::eager(7))
            .index(FileIndex::new(prov_graph::MetaFormat::Yaml))
            .build();
        block_on(w.create_with_title(Path::new("child.md"), Path::new("index.md"), "Child"))
            .unwrap();

        // Retitle the parent OUT OF BAND — edit its `title` directly, so the
        // inbound label on the child is never refreshed (the merge/other-editor
        // case `retitle` cannot catch).
        let idx = std::fs::read_to_string(dir.join("index.md")).unwrap();
        std::fs::write(
            dir.join("index.md"),
            idx.replace("title: Root", "title: Renamed"),
        )
        .unwrap();

        // check flags the drift…
        let findings = block_on(w.check("index.md")).unwrap();
        let stale = findings
            .iter()
            .find(|f| matches!(f, Finding::StaleLabel { .. }));
        assert!(
            stale.is_some(),
            "expected a StaleLabel finding, got {findings:?}"
        );

        // …and the suggested fix relabels the child to the parent's new title.
        let fix = block_on(w.suggest_fix(stale.unwrap()))
            .unwrap()
            .expect("stale label is auto-fixable");
        block_on(w.apply_fix(&fix)).unwrap();
        let child = std::fs::read_to_string(dir.join("child.md")).unwrap();
        assert!(child.contains("[Renamed](id:"), "relabeled: {child}");

        // Clean afterward.
        assert!(
            !block_on(w.check("index.md"))
                .unwrap()
                .iter()
                .any(|f| matches!(f, Finding::StaleLabel { .. })),
            "no stale labels remain"
        );
    }

    /// A workspace whose root still declares the pointer `deletions` replaced,
    /// with one document binned by it and its bytes parked under `items/` —
    /// exactly what an unmigrated workspace looks like on disk.
    fn with_a_legacy_bin(tag: &str) -> prov_testkit::Scratch {
        let dir = tempdir(tag);
        write(
            &dir,
            "index.md",
            "---\ntitle: Home\nrecycle_bin: recyclebin/index.yaml\ncontents:\n- note.md\n---\n",
        );
        write(
            &dir,
            "note.md",
            "---\ntitle: My Note\npart_of: index.md\n---\nbody\n",
        );
        write(
            &dir,
            "recyclebin/index.yaml",
            "title: Recycle Bin\ndeleted:\n- from: gone.md\n  title: Gone\n  bin: recyclebin/items/gone.md\n  parent: index.md\n",
        );
        write(&dir, "recyclebin/items/gone.md", "---\ntitle: Gone\n---\n");
        dir
    }

    #[test]
    fn a_root_on_the_old_pointer_spelling_is_reported_once() {
        let dir = with_a_legacy_bin("legacy-pointer");
        let ws = Workspace::builder(StdFs).root(&dir).build();
        let findings: Vec<Finding> = block_on(ws.check("index.md"))
            .unwrap()
            .into_iter()
            .filter(|f| matches!(f, Finding::LegacyDeletionsPointer { .. }))
            .collect();

        assert_eq!(
            findings,
            vec![Finding::LegacyDeletionsPointer {
                root: PathBuf::from("index.md"),
                relation: "recycle_bin".to_string(),
                log: PathBuf::from("recyclebin/index.yaml"),
            }],
        );
        // The message has to say what to do *before* renaming, since renaming is
        // what un-parks the bytes the old store is still holding.
        let text = findings[0].to_string();
        assert!(text.contains("`recycle_bin`"), "{text}");
        assert!(text.contains("rename the key"), "{text}");
        // Diagnosis only: the parked bytes are prov's to report, not to judge.
        assert!(block_on(ws.suggest_fix(&findings[0])).unwrap().is_none());
    }

    #[test]
    fn a_root_on_the_current_pointer_spelling_is_not_reported() {
        // The load-bearing negative: every workspace that has been through a
        // recorded delete declares `deletions`, and none of them wants a finding.
        let dir = tempdir("current-pointer");
        write(
            &dir,
            "index.md",
            "---\ntitle: Home\ncontents:\n- note.md\n---\n",
        );
        write(
            &dir,
            "note.md",
            "---\ntitle: My Note\npart_of: index.md\n---\nbody\n",
        );
        let mut w = Workspace::builder(StdFs).root(&dir).build();
        block_on(w.delete(Path::new("note.md"), false)).unwrap();
        assert!(
            std::fs::read_to_string(dir.join("index.md"))
                .unwrap()
                .contains("deletions")
        );

        let findings = block_on(
            Workspace::builder(StdFs)
                .root(&dir)
                .build()
                .check("index.md"),
        )
        .unwrap();
        assert!(
            findings.is_empty(),
            "a recorded delete leaves check clean: {findings:?}"
        );
    }

    #[test]
    fn the_legacy_bin_still_parks_its_items_out_of_the_orphan_walk() {
        // The reason the finding is diagnosis-only. `items/` is unreached by
        // design, and it is the old pointer that keeps it parked — so as long as
        // the workspace declares one, a binned document must not surface as an
        // orphan on top of the rename notice.
        let dir = with_a_legacy_bin("legacy-parked");
        let ws = Workspace::builder(StdFs).root(&dir).build();
        let findings = block_on(ws.check("index.md")).unwrap();
        assert!(
            findings
                .iter()
                .all(|f| matches!(f, Finding::LegacyDeletionsPointer { .. })),
            "the parked bytes were walked: {findings:?}"
        );
    }

    #[test]
    fn a_closed_vocabulary_flags_an_unknown_term() {
        let dir = tempdir("vocab-closed");
        write(
            &dir,
            "index.md",
            "---\n\
             contents:\n- a.md\n\
             audience: public\n\
             prov:\n  fields:\n    audience:\n      values: closed\n      vocabulary: vocab/audiences.yaml\n\
             ---\n",
        );
        // a.md carries a typo'd audience — in a closed vocabulary that is a hard finding.
        write(
            &dir,
            "a.md",
            "---\npart_of: index.md\naudience: freinds\n---\n",
        );
        write(
            &dir,
            "vocab/audiences.yaml",
            "title: Audiences\npart_of: /index.md\nvocabulary:\n  field: audience\n  values: closed\nterms:\n  public: {}\n  friends: {}\n",
        );
        let ws = Workspace::builder(StdFs).root(&dir).build();
        let findings = block_on(ws.check("index.md")).unwrap();
        assert!(
            findings.iter().any(|f| matches!(
                f,
                Finding::UnknownTerm { field, value, .. } if field == "audience" && value == "freinds"
            )),
            "{findings:?}"
        );
        // The valid `audience: public` on the root raises nothing.
        assert!(
            !findings
                .iter()
                .any(|f| matches!(f, Finding::UnknownTerm { value, .. } if value == "public")),
            "{findings:?}"
        );
    }

    /// A `type: date` field is held to what a date view can read: a calendar
    /// date, an instant, or EDTF. Prose in it is a finding naming the field,
    /// so `May 1943` is not a silent undated record.
    #[test]
    fn a_date_field_flags_prose_and_accepts_edtf() {
        let dir = tempdir("date-field");
        write(
            &dir,
            "index.md",
            "---\n\
             contents:\n- letter.md\n- photo.md\n- birth.md\n- scan.md\n- typo.md\n\
             updated: 2026-09-17T00:00:00.000000Z\n\
             prov:\n  fields:\n    date_of_document:\n      type: date\n    updated:\n      type: date\n\
             ---\n",
        );
        write(
            &dir,
            "letter.md",
            "---\npart_of: index.md\ndate_of_document: 1943-05\n---\n",
        );
        write(
            &dir,
            "photo.md",
            "---\npart_of: index.md\ndate_of_document: 1913~\n---\n",
        );
        write(
            &dir,
            "birth.md",
            "---\npart_of: index.md\ndate_of_document: 1918/1922\n---\n",
        );
        write(
            &dir,
            "scan.md",
            "---\npart_of: index.md\ndate_of_document: XXXX\n---\n",
        );
        write(
            &dir,
            "typo.md",
            "---\npart_of: index.md\ndate_of_document: May 1943\n---\n",
        );
        let ws = Workspace::builder(StdFs).root(&dir).build();
        let findings = block_on(ws.check("index.md")).unwrap();
        let dates: Vec<_> = findings
            .iter()
            .filter(|f| matches!(f, Finding::MalformedDate { .. }))
            .collect();
        assert!(
            matches!(
                dates.as_slice(),
                [Finding::MalformedDate { doc, field, value, .. }]
                    if doc == Path::new("typo.md") && field == "date_of_document" && value == "May 1943"
            ),
            "{findings:?}"
        );
        assert_eq!(
            dates[0].kind(),
            "malformed_date",
            "the instant with fractional seconds on the root, and every EDTF value, passed"
        );
    }

    /// The workspace node is policy whether or not the root points at it
    /// (spec §1 rule 3): a `type: date` declared in a `prov.yaml` the root
    /// names no `config:` for still holds the values to a date, and the node's
    /// own keys are settings, as the pointed config document's are.
    #[test]
    fn a_date_field_declared_in_an_unpointed_node_is_held() {
        let dir = tempdir("date-field-node");
        write(
            &dir,
            "index.md",
            "---\ncontents:\n- typo.md\n- prov.yaml\n---\n",
        );
        write(
            &dir,
            "prov.yaml",
            "spec: 1\ncreated: ''\nfields:\n  created:\n    type: date\n  date_of_document:\n    type: date\n",
        );
        write(
            &dir,
            "typo.md",
            "---\npart_of: index.md\ndate_of_document: not-a-date\n---\n",
        );
        let ws = Workspace::builder(StdFs).root(&dir).build();
        let findings = block_on(ws.check("index.md")).unwrap();
        let dates: Vec<_> = findings
            .iter()
            .filter(|f| matches!(f, Finding::MalformedDate { .. }))
            .collect();
        assert!(
            matches!(
                dates.as_slice(),
                [Finding::MalformedDate { doc, field, value, .. }]
                    if doc == Path::new("typo.md") && field == "date_of_document" && value == "not-a-date"
            ),
            "{findings:?}"
        );
    }
    /// The config document carries settings under names a field may share:
    /// `created: ""` is the stamping policy switched off, and a workspace
    /// that declares a `created` date field — diaryx does — must not be told
    /// its own config holds a malformed date. Nor is a setting a term.
    #[test]
    fn the_config_documents_own_keys_are_not_field_values() {
        let dir = tempdir("config-keys-are-settings");
        write(
            &dir,
            "index.md",
            "---\ncontents:\n- letter.md\nconfig: ./config.yaml\n---\n",
        );
        write(
            &dir,
            "config.yaml",
            "title: prov config\nspec: 1\ncreated: ''\nupdated: updated\n\
             fields:\n  created:\n    type: date\n  title:\n    values: closed\n    vocabulary: vocab/titles.yaml\n",
        );
        write(&dir, "vocab/titles.yaml", "terms:\n  - name: Letter\n");
        write(
            &dir,
            "letter.md",
            "---\npart_of: index.md\ntitle: Letter\ncreated: 2026-09-18\n---\n",
        );
        let ws = Workspace::builder(StdFs).root(&dir).build();
        let findings = block_on(ws.check("index.md")).unwrap();
        assert!(
            !findings.iter().any(|f| matches!(
                f,
                Finding::MalformedDate { doc, .. } | Finding::UnknownTerm { doc, .. }
                    if doc == Path::new("config.yaml")
            )),
            "{findings:?}"
        );
    }

    #[test]
    fn a_closed_vocabulary_reaches_the_act_inside_a_generated_mapping() {
        // The `how` of a `generated` mapping is a key one level down, and a
        // `fields` declaration reaches it by dotted path. A mapping without one
        // is held to nothing.
        let dir = tempdir("vocab-generated-how");
        write(
            &dir,
            "index.md",
            "---\n\
             contents:\n- drafted.md\n- copied.md\n- silent.md\n\
             prov:\n  fields:\n    generated.how:\n      values: closed\n      vocabulary: vocab/acts.yaml\n\
             ---\n",
        );
        write(
            &dir,
            "drafted.md",
            "---\npart_of: index.md\ngenerated:\n  by: agent:claude-opus-5\n  at: 2026-09-11T09:15:22.481093Z\n  how: drafted\n---\n",
        );
        write(
            &dir,
            "copied.md",
            "---\npart_of: index.md\ngenerated:\n  by: agent:claude-opus-5\n  at: 2026-09-11T09:15:22.481093Z\n  how: copied\n---\n",
        );
        write(
            &dir,
            "silent.md",
            "---\npart_of: index.md\ngenerated:\n  by: amh\n  at: 2026-09-11T09:15:22.481093Z\n---\n",
        );
        write(
            &dir,
            "vocab/acts.yaml",
            "title: Generating acts\nvocabulary:\n  field: generated.how\n  values: closed\nterms:\n  drafted: {}\n  transcribed: {}\n  imported: {}\n",
        );
        let ws = Workspace::builder(StdFs).root(&dir).build();
        let findings = block_on(ws.check("index.md")).unwrap();
        let unknown: Vec<_> = findings
            .iter()
            .filter(|f| matches!(f, Finding::UnknownTerm { .. }))
            .collect();
        assert!(
            matches!(
                unknown.as_slice(),
                [Finding::UnknownTerm { doc, field, value, retired: false }]
                    if doc == Path::new("copied.md") && field == "generated.how" && value == "copied"
            ),
            "{findings:?}"
        );
    }

    #[test]
    fn a_closed_vocabulary_reaches_the_actor_of_every_confirmation() {
        // `confirmed` is a list of mappings, and `confirmed[].by` reaches the
        // `by` of each item: two confirmations, one by an actor the vocabulary
        // has never heard of, is one finding naming that one. A repair
        // respells the value where it was found.
        let dir = tempdir("vocab-confirmed-by");
        write(
            &dir,
            "index.md",
            "---\n\
             contents:\n- reviewed.md\n\
             prov:\n  fields:\n    confirmed[].by:\n      values: closed\n      vocabulary: vocab/actors.yaml\n\
             ---\n",
        );
        write(
            &dir,
            "reviewed.md",
            "---\npart_of: index.md\nconfirmed:\n- by: amh\n  at: 2026-09-11T09:20:00Z\n- by: ahm\n  at: 2026-09-12T09:20:00Z\n---\n",
        );
        write(
            &dir,
            "vocab/actors.yaml",
            "title: Actors\nvocabulary:\n  field: confirmed[].by\n  values: closed\nterms:\n  amh: {}\n",
        );
        let ws = Workspace::builder(StdFs).root(&dir).build();
        let findings = block_on(ws.check("index.md")).unwrap();
        let unknown: Vec<_> = findings
            .iter()
            .filter(|f| matches!(f, Finding::UnknownTerm { .. }))
            .collect();
        assert!(
            matches!(
                unknown.as_slice(),
                [Finding::UnknownTerm { doc, field, value, retired: false }]
                    if doc == Path::new("reviewed.md") && field == "confirmed[].by" && value == "ahm"
            ),
            "{findings:?}"
        );
        // The respelling repair edits the second item's `by`, and nothing else.
        let (text, doc) = block_on(ws.load(Path::new("reviewed.md"))).unwrap();
        let fixed = crate::mutate::maintain::replace_written_entry(
            &text,
            &doc,
            "confirmed[].by",
            "ahm",
            "amh",
        )
        .unwrap()
        .expect("the entry is found by its written value");
        assert!(
            fixed.contains("- by: amh\n  at: 2026-09-11T09:20:00Z\n- by: amh\n  at: 2026-09-12"),
            "{fixed}"
        );
    }

    #[test]
    fn an_open_vocabulary_only_warns_on_a_near_miss() {
        let dir = tempdir("vocab-open");
        write(
            &dir,
            "index.md",
            "---\n\
             contents:\n- near.md\n- novel.md\n\
             prov:\n  fields:\n    tags:\n      values: open\n      vocabulary: vocab/tags.yaml\n\
             ---\n",
        );
        // `todi` ~ `todo` (near miss → warn); `research` is genuinely new (allowed).
        write(&dir, "near.md", "---\npart_of: index.md\ntags: todi\n---\n");
        write(
            &dir,
            "novel.md",
            "---\npart_of: index.md\ntags: research\n---\n",
        );
        write(
            &dir,
            "vocab/tags.yaml",
            "vocabulary:\n  field: tags\n  values: open\nterms:\n  todo: {}\n  idea: {}\n",
        );
        let ws = Workspace::builder(StdFs).root(&dir).build();
        let findings = block_on(ws.check("index.md")).unwrap();
        assert!(
            findings.iter().any(|f| matches!(
                f,
                Finding::TermNearMiss { value, suggestion, .. } if value == "todi" && suggestion == "todo"
            )),
            "{findings:?}"
        );
        // An unrelated new value in an open vocabulary is allowed silently.
        assert!(
            !findings
                .iter()
                .any(|f| matches!(f, Finding::TermNearMiss { value, .. } if value == "research")),
            "{findings:?}"
        );
    }

    /// A reified vocabulary in the shape `check` has to accept: a markdown index
    /// node under the spine, its `contents` the term documents, each with a
    /// `part_of` back — content all the way down, which is what makes the
    /// whole-file store rule inapplicable.
    fn a_workspace_with_reified_audiences(
        tag: &str,
        values: &str,
        note: &str,
    ) -> prov_testkit::Scratch {
        let dir = tempdir(tag);
        write(
            &dir,
            "index.md",
            format!(
                "---\n\
                 title: Root\n\
                 contents:\n- note.md\n- vocab/index.md\n\
                 prov:\n  fields:\n    audience:\n      values: {values}\n      \
                 vocabulary: vocab/index.md\n\
                 ---\n"
            ),
        );
        write(&dir, "note.md", note);
        write(
            &dir,
            "vocab/index.md",
            "---\ntitle: Audiences\npart_of: /index.md\ncontents:\n- public.md\n- friends.md\n---\nWho may read what.\n",
        );
        write(
            &dir,
            "vocab/public.md",
            "---\ntitle: public\npart_of: index.md\n---\nAnyone.\n",
        );
        write(
            &dir,
            "vocab/friends.md",
            "---\ntitle: friends\npart_of: index.md\n---\nPeople I know.\n",
        );
        dir
    }

    #[test]
    fn a_closed_reified_vocabulary_flags_a_value_naming_no_term_node() {
        let dir = a_workspace_with_reified_audiences(
            "reified-closed",
            "closed",
            "---\ntitle: Note\npart_of: index.md\naudience: freinds\n---\n",
        );
        let ws = Workspace::builder(StdFs).root(&dir).build();
        let findings = block_on(ws.check("index.md")).unwrap();
        assert!(
            findings.iter().any(|f| matches!(
                f,
                Finding::UnknownTerm { field, value, .. } if field == "audience" && value == "freinds"
            )),
            "{findings:?}"
        );
        // The load-bearing negative: the index node is a markdown *content*
        // document on purpose, so demanding a whole-file carrier of it would
        // report the shape the declaration asked for.
        assert!(
            !findings
                .iter()
                .any(|f| matches!(f, Finding::MalformedStore { .. })),
            "a reified vocabulary is content, not machinery: {findings:?}"
        );
    }

    #[test]
    fn a_reified_vocabulary_whose_values_all_name_term_nodes_is_quiet() {
        let dir = a_workspace_with_reified_audiences(
            "reified-clean",
            "closed",
            "---\ntitle: Note\npart_of: index.md\naudience: friends\n---\n",
        );
        let ws = Workspace::builder(StdFs).root(&dir).build();
        assert_eq!(block_on(ws.check("index.md")).unwrap(), vec![]);
    }

    #[test]
    fn an_open_reified_vocabulary_only_warns_on_a_near_miss() {
        let dir = a_workspace_with_reified_audiences(
            "reified-open",
            "open",
            "---\ntitle: Note\npart_of: index.md\naudience:\n- publik\n- strangers\n---\n",
        );
        let ws = Workspace::builder(StdFs).root(&dir).build();
        let findings = block_on(ws.check("index.md")).unwrap();
        assert!(
            findings.iter().any(|f| matches!(
                f,
                Finding::TermNearMiss { value, suggestion, .. } if value == "publik" && suggestion == "public"
            )),
            "{findings:?}"
        );
        // A genuinely new value in an open vocabulary is allowed silently, term
        // nodes or not.
        assert!(
            !findings
                .iter()
                .any(|f| matches!(f, Finding::TermNearMiss { value, .. } if value == "strangers")),
            "{findings:?}"
        );
    }

    #[test]
    fn a_markdown_registry_store_is_flagged() {
        let dir = tempdir("vocab-store");
        write(
            &dir,
            "index.md",
            "---\ncontents:\n- a.md\nregistry: registry.md\n---\n",
        );
        write(&dir, "a.md", "---\npart_of: index.md\n---\n");
        // A registry in a markdown carrier — refused as a record store.
        write(
            &dir,
            "registry.md",
            "---\ntitle: Registry\nregistry:\n  bcdfghj: a.md\n---\nprose\n",
        );
        let ws = Workspace::builder(StdFs).root(&dir).build();
        let findings = block_on(ws.check("index.md")).unwrap();
        assert!(
            findings.iter().any(|f| matches!(
                f,
                Finding::MalformedStore { pointer, .. } if pointer == "registry"
            )),
            "{findings:?}"
        );
    }

    #[test]
    fn broken_case_mismatched_and_uninversed_links_are_found() {
        let dir = tempdir("dirty");
        write(
            &dir,
            "index.md",
            "---\ncontents:\n- gone.md\n- '[D](docs/design.md)'\n- b.md\n---\n",
        );
        write(&dir, "docs/DESIGN.md", "---\npart_of: ../index.md\n---\n");
        write(&dir, "b.md", "---\ntitle: no part_of here\n---\n");

        let ws = Workspace::builder(StdFs).root(&dir).build();
        let findings = block_on(ws.check("index.md")).unwrap();
        assert!(
            findings
                .iter()
                .any(|f| matches!(f, Finding::BrokenLink { target, .. } if target == "gone.md")),
            "{findings:?}"
        );
        assert!(
            findings.iter().any(|f| matches!(
                f,
                Finding::CaseMismatch { target, actual, .. } if target == "docs/design.md" && actual == "DESIGN.md"
            )),
            "{findings:?}"
        );
        assert!(
            findings.iter().any(|f| matches!(
                f,
                Finding::MissingInverse { child, .. } if child == &PathBuf::from("b.md")
            )),
            "{findings:?}"
        );
    }

    /// The item index is what tells two findings apart when a list names the
    /// same missing target twice: the target text is the same, the relation
    /// is the same, and without the position nothing in either says which
    /// row is which. A scalar field has no position and says so.
    #[test]
    fn a_relation_site_carries_the_item_index_that_the_target_alone_cannot_recover() {
        let dir = tempdir("site-index");
        write(
            &dir,
            "index.md",
            "---\ncontents:\n- a.md\n- gone.md\n- b.md\n- gone.md\n---\n",
        );
        write(&dir, "a.md", "---\npart_of: index.md\n---\n");
        write(&dir, "b.md", "---\npart_of: nowhere.md\n---\n");

        let ws = Workspace::builder(StdFs).root(&dir).build();
        let findings = block_on(ws.check("index.md")).unwrap();
        let mut broken: Vec<(String, Option<usize>)> = findings
            .iter()
            .filter_map(|f| match f {
                Finding::BrokenLink {
                    target,
                    site: LinkSite::Relation { field, index },
                    ..
                } if target == "gone.md" => Some((field.clone(), *index)),
                _ => None,
            })
            .collect();
        broken.sort();
        assert_eq!(
            broken,
            vec![("contents".into(), Some(1)), ("contents".into(), Some(3))],
            "{findings:?}"
        );
        // `b.md`'s parent is a scalar: the site names the field and no item.
        assert!(
            findings.iter().any(|f| matches!(
                f,
                Finding::BrokenLink {
                    doc,
                    site: LinkSite::Relation { field, index: None },
                    target,
                } if doc == &PathBuf::from("b.md") && field == "part_of" && target == "nowhere.md"
            )),
            "{findings:?}"
        );
        // And the human line says where, so a reader with twelve entries does
        // not count them.
        let lines: Vec<String> = findings.iter().map(ToString::to_string).collect();
        assert!(
            lines
                .iter()
                .any(|l| l == "index.md: broken contents[3] link: gone.md"),
            "{lines:?}"
        );
    }

    /// Severity is the library's judgement, not a consumer's list: a broken
    /// claim is an error, drift from a kept one is a warning, and the same
    /// walk raises both.
    #[test]
    fn a_broken_link_is_an_error_and_a_case_mismatch_a_warning() {
        let dir = tempdir("severity");
        write(
            &dir,
            "index.md",
            "---\ncontents:\n- gone.md\n- '[D](docs/design.md)'\n---\n",
        );
        write(&dir, "docs/DESIGN.md", "---\npart_of: ../index.md\n---\n");

        let ws = Workspace::builder(StdFs).root(&dir).build();
        let findings = block_on(ws.check("index.md")).unwrap();
        let of = |kind: &str| {
            findings
                .iter()
                .find(|f| f.kind() == kind)
                .unwrap_or_else(|| panic!("no {kind} in {findings:?}"))
                .severity()
        };
        assert_eq!(of("broken_link"), Severity::Error);
        assert_eq!(of("case_mismatch"), Severity::Warning);
        assert!(
            Severity::Warning < Severity::Error,
            "orderable, warning first"
        );
        assert_eq!(Severity::Error.to_string(), "error");
    }

    #[test]
    fn a_cross_workspace_reference_is_carried_not_reported() {
        // The claim the whole design rests on: `check` has no evidence about a
        // workspace it cannot see, so it says nothing. A finding here would be a
        // false positive on every reference, which every host would then have to
        // filter back out.
        let dir = tempdir("foreign-check");
        write(
            &dir,
            "index.md",
            "---\ntitle: Root\nlinks:\n- id:notes/ajp7eq\n---\nAlso [[id:diaryx/xk4m2p]].\n",
        );
        let ws = Workspace::builder(StdFs).root(&dir).build();

        let census = block_on(ws.census("index.md")).unwrap();
        assert!(
            census.iter().any(|e| matches!(
                &e.resolution,
                Resolution::Foreign { workspace, id }
                    if workspace == "notes" && id.as_str() == "ajp7eq"
            )),
            "frontmatter reference resolved foreign: {census:?}"
        );
        assert!(
            census.iter().any(|e| matches!(e.site, LinkSite::Body(_))
                && matches!(&e.resolution, Resolution::Foreign { workspace, .. } if workspace == "diaryx")),
            "body reference resolved foreign: {census:?}"
        );

        let findings = block_on(ws.check("index.md")).unwrap();
        assert!(
            !findings.iter().any(|f| matches!(
                f,
                Finding::BrokenLink { .. }
                    | Finding::DanglingId { .. }
                    | Finding::MalformedId { .. }
            )),
            "no link finding for a workspace check cannot see: {findings:?}"
        );
    }

    #[test]
    fn a_self_qualified_reference_is_checked_like_a_local_one() {
        // The other side of the invariant: once the workspace claims the name,
        // a reference qualified with it stops being foreign — including when it
        // dangles, which is a real finding rather than a silent pass.
        let dir = tempdir("self-qualified-check");
        write(
            &dir,
            "index.md",
            "---\ntitle: Root\nworkspace_id: notes\nlinks:\n- id:notes/0vn4182\n---\n",
        );
        let ws = Workspace::builder(StdFs)
            .root(&dir)
            .workspace_id("notes")
            .build();

        let findings = block_on(ws.check("index.md")).unwrap();
        assert!(
            findings.iter().any(|f| matches!(
                f,
                Finding::DanglingId { id, .. } if id.as_str() == "0vn4182"
            )),
            "the id is ours, and it resolves to nothing: {findings:?}"
        );
    }

    #[test]
    fn a_dangling_id_message_shows_the_target_as_written() {
        // The message is what a reader searches the file for, so it names the
        // reference as the file spells it, never one rebuilt from the id.
        for written in ["id:0vn4182", "colophon:0vn4182", "id:notes/0vn4182"] {
            let dir = tempdir("dangling-message");
            write(
                &dir,
                "index.md",
                format!("---\ntitle: Root\nlinks:\n- {written}\n---\n"),
            );
            let ws = Workspace::builder(StdFs)
                .root(&dir)
                .workspace_id("notes")
                .build();

            let findings = block_on(ws.check("index.md")).unwrap();
            let message = findings
                .iter()
                .find(|f| matches!(f, Finding::DanglingId { .. }))
                .unwrap_or_else(|| panic!("{written}: {findings:?}"))
                .to_string();
            assert!(
                message.contains(&format!(" ID: {written} (")),
                "{written}: {message}"
            );
        }
    }

    #[test]
    fn check_flags_a_broken_body_wikilink() {
        let dir = tempdir("body-broken");
        write(
            &dir,
            "index.md",
            "---\ntitle: Root\n---\nSee [[gone.md]] for more.\n",
        );
        let ws = Workspace::builder(StdFs).root(&dir).build();
        let findings = block_on(ws.check("index.md")).unwrap();
        assert!(
            findings.iter().any(|f| matches!(
                f,
                Finding::BrokenLink { site: LinkSite::Body(_), target, .. } if target == "gone.md"
            )),
            "{findings:?}"
        );
    }

    #[test]
    fn check_says_nothing_about_a_same_document_anchor() {
        // The ordinary shape of a long markdown document: headings, and links
        // down to them. None of it names a file, so none of it is prov's to
        // check — reporting it broken would make `check` a thing to be
        // filtered.
        let dir = tempdir("anchor-check");
        write(
            &dir,
            "index.md",
            "---\ntitle: Root\ncontents:\n- a.md\n---\n## Section One\n\n\
             See [Section One](#section-one), [[#section-one]], and [nothing](#no-such-heading).\n",
        );
        write(&dir, "a.md", "---\npart_of: index.md\n---\n");

        let ws = Workspace::builder(StdFs).root(&dir).build();
        let findings = block_on(ws.check("index.md")).unwrap();
        assert!(findings.is_empty(), "{findings:?}");
    }

    #[test]
    fn check_reports_a_view_anchored_on_nothing_or_on_a_shared_title() {
        // `under('Tasks')` resolves as a scoped `fields` anchor does: one
        // document, by title, stem, id or path. A misspelling reads as an
        // empty view and two indexes titled alike as a view of both, so each
        // is named rather than left to look like an answer.
        let dir = tempdir("view-anchor-check");
        write(
            &dir,
            "index.md",
            "---\ntitle: Root\nconfig: prov.yaml\ncontents:\n- tasks.md\n- notes/a.md\n- notes/b.md\n---\n",
        );
        write(
            &dir,
            "tasks.md",
            "---\ntitle: Tasks\npart_of: index.md\n---\n",
        );
        write(
            &dir,
            "notes/a.md",
            "---\ntitle: Notes\npart_of: ../index.md\n---\n",
        );
        write(
            &dir,
            "notes/b.md",
            "---\ntitle: Notes\npart_of: ../index.md\n---\n",
        );
        write(
            &dir,
            "prov.yaml",
            "title: prov config\nviews:\n  ok:\n    where: under('[[Tasks]]') && under('/tasks.md') || under('tasks')\n    key: status\n  typo:\n    where: under('Taks')\n    key: status\n  shared:\n    where: present(x)\n    key: \"under('Notes') ? 'n' : 'o'\"\n",
        );

        let ws = Workspace::builder(StdFs).root(&dir).build();
        let findings = block_on(ws.check("index.md")).unwrap();
        let scopes: Vec<(&str, &str, &str)> = findings
            .iter()
            .filter_map(|f| match f {
                Finding::ViewScopeUnresolved {
                    view, under, why, ..
                } => Some((view.as_str(), under.as_str(), why.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(
            scopes,
            [
                ("typo", "Taks", "no document exists there"),
                ("shared", "Notes", "several documents are titled `Notes`"),
            ],
            "{findings:?}"
        );
        assert_eq!(
            findings
                .iter()
                .find(|f| matches!(f, Finding::ViewScopeUnresolved { .. }))
                .map(|f| f.kind()),
            Some("view_scope_unresolved")
        );
    }

    #[test]
    fn check_diagnoses_a_broken_markdown_body_link() {
        // A markdown body link to a missing file is a broken-link finding — the
        // diagnosis half of body-link ownership. A wikilink to nowhere is one
        // the same way.
        let dir = tempdir("md-body-check");
        write(
            &dir,
            "index.md",
            "---\ntitle: Root\ncontents:\n- a.md\n---\n",
        );
        write(
            &dir,
            "a.md",
            "---\npart_of: index.md\n---\nSee [gone](nope.md).\n",
        );

        let ws = Workspace::builder(StdFs).root(&dir).build();
        let findings = block_on(ws.check("index.md")).unwrap();
        assert!(
            findings.iter().any(|f| matches!(f,
                Finding::BrokenLink { doc, site: LinkSite::Body(_), target }
                    if doc == &PathBuf::from("a.md") && target == "nope.md")),
            "expected a broken markdown body link, got {findings:?}"
        );
    }

    #[test]
    fn check_diagnoses_a_dangling_image_and_says_nothing_about_a_present_one() {
        // An image names a payload rather than a document, and is an edge all
        // the same: it is censused by path — a missing one is a broken body
        // link, a present one is nothing, an external one is nothing, and the
        // picture itself joins the reachable set (so an ignore list does not
        // file an embedded picture as unreached). Inside a code fence it is
        // code.
        let dir = tempdir("image-check");
        write(
            &dir,
            "index.md",
            "---\ntitle: Root\ncontents:\n- a.md\n---\n",
        );
        write(
            &dir,
            "a.md",
            "---\npart_of: index.md\n---\n\
             ![here](attachments/here.jpg)\n![gone](attachments/gone.jpg)\n\
             ![remote](https://ex.com/p.jpg)\n\n```\n![fake](attachments/fake.jpg)\n```\n",
        );
        std::fs::create_dir_all(dir.join("attachments")).unwrap();
        std::fs::write(dir.join("attachments/here.jpg"), b"jpeg").unwrap();

        let ws = Workspace::builder(StdFs).root(&dir).build();
        let findings = block_on(ws.check("index.md")).unwrap();
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert!(
            matches!(&findings[0],
                Finding::BrokenLink { doc, site: LinkSite::Body(_), target }
                    if doc == &PathBuf::from("a.md") && target == "attachments/gone.jpg"),
            "{findings:?}"
        );
        let reachable = block_on(ws.reachable_files("index.md")).unwrap();
        assert!(
            reachable.contains(Path::new("attachments/here.jpg")),
            "{reachable:?}"
        );
    }

    #[test]
    fn an_image_is_a_path_and_never_a_title() {
        // A bare name in a `[[…]]` is a nominal reference, resolved through the
        // title index. A bare name in an image is a file that is not there: no
        // picture is a document, so nothing about a title could make it
        // resolve, and building the index for one would read the whole
        // workspace to say so.
        let dir = tempdir("image-not-alias");
        write(
            &dir,
            "index.md",
            "---\ntitle: Root\ncontents:\n- photo.md\n---\n![](Photo)\n",
        );
        write(
            &dir,
            "photo.md",
            "---\ntitle: Photo\npart_of: index.md\n---\n",
        );
        let ws = Workspace::builder(StdFs).root(&dir).build();
        let findings = block_on(ws.check("index.md")).unwrap();
        assert!(
            findings.iter().any(|f| matches!(f,
                Finding::BrokenLink { site: LinkSite::Body(_), target, .. } if target == "Photo")),
            "{findings:?}"
        );
    }

    #[test]
    fn check_resolves_a_unique_alias_and_flags_an_ambiguous_one() {
        let dir = tempdir("alias-check");
        // Body aliases: `[[Alpha]]` is unique (clean), `[[Dup]]` is claimed by
        // two documents (ambiguous → a finding).
        write(
            &dir,
            "index.md",
            "---\ntitle: Root\n---\nSee [[Alpha]] and [[Dup]].\n",
        );
        write(&dir, "alpha.md", "---\ntitle: Alpha\n---\n");
        write(&dir, "one.md", "---\ntitle: Dup\n---\n");
        write(&dir, "two.md", "---\ntitle: Dup\n---\n");
        let ws = Workspace::builder(StdFs).root(&dir).build();

        let findings = block_on(ws.check("index.md")).unwrap();
        // The unique alias produced no finding; the ambiguous one did.
        assert!(
            !findings
                .iter()
                .any(|f| matches!(f, Finding::AmbiguousAlias { name, .. } if name == "Alpha")),
            "unique alias must resolve cleanly: {findings:?}"
        );
        assert!(
            findings.iter().any(|f| matches!(
                f,
                Finding::AmbiguousAlias { name, candidates, .. }
                    if name == "Dup" && candidates.len() == 2
            )),
            "ambiguous alias must be flagged: {findings:?}"
        );
    }

    #[test]
    fn alias_resolution_is_scoped_to_reached_directories() {
        // The title index is bounded to directories the workspace reaches
        // (DESIGN §8), so a document in an *unreached* subtree — a vendored copy,
        // a nested workspace — cannot collide with a workspace title. Here two
        // documents are titled "Target": one in the reached tree, one in an
        // unlinked `vendor/`. A whole-repo scan would make `[[Target]]` ambiguous;
        // the scoped scan resolves it to the one in the workspace.
        let dir = tempdir("alias-scope");
        write(
            &dir,
            "index.md",
            "---\ntitle: Root\ncontents:\n- notes/a.md\n- notes/target.md\n---\n",
        );
        write(
            &dir,
            "notes/a.md",
            "---\ntitle: A\npart_of: ../index.md\n---\nSee [[Target]].\n",
        );
        write(
            &dir,
            "notes/target.md",
            "---\ntitle: Target\npart_of: ../index.md\n---\n",
        );
        // A same-titled document in an unreached directory — never linked.
        write(&dir, "vendor/dup.md", "---\ntitle: Target\n---\n");
        let ws = Workspace::builder(StdFs).root(&dir).build();

        let findings = block_on(ws.check("index.md")).unwrap();
        // `[[Target]]` resolves to the workspace document, not flagged ambiguous…
        assert!(
            !findings
                .iter()
                .any(|f| matches!(f, Finding::AmbiguousAlias { name, .. } if name == "Target")),
            "the vendored duplicate must not make the alias ambiguous: {findings:?}"
        );
        // …and the unreached `vendor/` is invisible — no orphan for its document.
        assert_eq!(
            findings,
            vec![],
            "clean: vendored subtree neither collides nor orphans: {findings:?}"
        );
    }

    /// An `id:` link resolves through the registry, so it never builds the
    /// title index, and a walk over a library whose links are all ids reads
    /// nothing outside what it reaches.
    ///
    /// The hazard: `id:abc` has no separator and no extension, so it looks
    /// "alias-shaped", and a spanning link of that shape makes the bounded
    /// title scope give up and scan every directory under the root. The copy
    /// below stands for another tool's store inside the library (historica's
    /// `history/operations/` in a diaryx library), which nothing links and the
    /// workspace has not declared out of scope; taken as an alias, each walk
    /// would read every document in it.
    #[test]
    fn an_id_linked_walk_reads_nothing_it_does_not_reach() {
        use crate::fs_faults::CountingFs;
        use prov_graph::index::IdIndex;
        use prov_testkit::read;

        let dir = tempdir("id-link-no-title-scan");
        write(&dir, "index.md", "---\ntitle: Root\n---\n");
        let fs = CountingFs::default();
        let mut w = Workspace::builder(fs.clone())
            .root(&dir)
            .identity(Minter::lazy(7))
            .index(FileIndex::new(prov_graph::MetaFormat::Yaml))
            .id_links(true)
            .build();
        block_on(w.create(Path::new("notes/a.md"), Path::new("index.md"))).unwrap();
        block_on(w.create(Path::new("notes/b.md"), Path::new("index.md"))).unwrap();
        let b = w.index().id_for_path(Path::new("notes/b.md")).unwrap();
        // A body link by id too, the `[x](id:abc)` shape a publish follows.
        let a = read(&dir, "notes/a.md");
        write(&dir, "notes/a.md", format!("{a}\nSee [b](id:{b}).\n"));
        // A copy titled like `notes/a.md`'s stem, in a store nothing links.
        write(&dir, "history/operations/0001/a.md", "---\ntitle: a\n---\n");
        let copy = "history/operations/0001/a.md";
        let index = read(&dir, "index.md");
        assert!(index.contains("id:"), "contents are id links: {index}");

        block_on(w.census("index.md")).unwrap();
        assert_eq!(fs.doc_reads(&dir, copy), 0, "census read the store");
        block_on(w.tree("index.md")).unwrap();
        assert_eq!(fs.doc_reads(&dir, copy), 0, "tree read the store");
        // `check` does read it, once: its island sweep looks at every
        // unreached document for a claim on the tree, by design, and that is
        // what `out_of_scope` exists to stop. The title index adds nothing.
        let findings = block_on(w.check("index.md")).unwrap();
        assert_eq!(fs.doc_reads(&dir, copy), 1, "check read the store twice");
        assert_eq!(findings, vec![], "{findings:?}");
    }

    /// The walks a caller makes through the bare graph — the census every view
    /// narrows, an export plan, the term holds — are bounded by the
    /// workspace's parking as the workspace's own walks are.
    ///
    /// A walk that parked nothing would, at a spanning `[[alias]]`, be forced
    /// into a full title scan that reads every revision in a
    /// declared-out-of-scope store (historica's `history/operations/` in a
    /// diaryx library, on every publish) and every item in a legacy recycle bin
    /// — and then finds each document twice, so the alias it is building the
    /// index for comes out ambiguous.
    #[test]
    fn a_walk_through_the_graph_reads_nothing_the_workspace_parks() {
        use crate::fs_faults::CountingFs;

        let dir = tempdir("graph-walk-parked");
        write(
            &dir,
            "index.md",
            "---\ntitle: Root\nconfig: prov.yaml\nrecycle_bin: bin/index.md\ncontents:\n- '[[Tasks]]'\n---\n",
        );
        write(
            &dir,
            "prov.yaml",
            "title: prov config\nfields:\n  status:\n    - values: closed\n      vocabulary: /statuses.yaml\n",
        );
        write(
            &dir,
            "statuses.yaml",
            "title: Statuses\nvocabulary: { field: status, values: closed }\nterms:\n  draft: { holds: true }\n  done: {}\n",
        );
        write(
            &dir,
            "tasks.md",
            "---\ntitle: Tasks\npart_of: index.md\ncontents:\n- '[[Sketch]]'\n- '[[Shipped]]'\n---\n",
        );
        write(
            &dir,
            "sketch.md",
            "---\ntitle: Sketch\npart_of: tasks.md\naudience: public\nstatus: draft\n---\n",
        );
        write(
            &dir,
            "shipped.md",
            "---\ntitle: Shipped\npart_of: tasks.md\naudience: public\nstatus: done\n---\n",
        );
        // Another tool's store, declared out of scope, holding an old revision
        // under the same title.
        let revision = "history/operations/0001/sketch.md";
        write(&dir, revision, "---\ntitle: Sketch\n---\n");
        // A legacy recycle bin, parked by the pointer on the root, holding a
        // binned copy under the same title.
        write(&dir, "bin/index.md", "---\ntitle: Recycle bin\n---\n");
        let binned = "bin/items/0001/shipped.md";
        write(&dir, binned, "---\ntitle: Shipped\n---\n");

        let fs = CountingFs::default();
        let ws = Workspace::builder(fs.clone())
            .root(&dir)
            .out_of_scope([PathBuf::from("history")])
            .build();
        let root = Path::new("index.md");
        let reads = |what: &str| {
            assert_eq!(fs.doc_reads(&dir, revision), 0, "{what} read the history");
            assert_eq!(fs.doc_reads(&dir, binned), 0, "{what} read the bin");
        };

        let rows = block_on(prov_views::documents(ws.graph(), root)).unwrap();
        reads("prov_views::documents");
        let paths: Vec<_> = rows.iter().map(|r| r.path.to_str().unwrap()).collect();
        assert_eq!(
            paths,
            ["index.md", "shipped.md", "sketch.md", "tasks.md"],
            "each alias names one document"
        );

        let spec = prov_exports::ExportSpec {
            name: "www".into(),
            label: None,
            gate: prov_exports::Gate {
                field: "audience".into(),
                value: "public".into(),
            },
            hold: Some("status".into()),
            withhold: None,
            view: None,
        };
        let holds = block_on(ws.term_holds(root, &spec)).unwrap();
        reads("term_holds");
        assert!(holds.contains(Path::new("sketch.md")));

        let plan = block_on(ws.export_plan(root, &spec, &[])).unwrap();
        reads("export_plan");
        let held: Vec<_> = plan.held.iter().map(|d| d.path.to_str().unwrap()).collect();
        let entries: Vec<_> = plan
            .entries
            .iter()
            .map(|d| d.path.to_str().unwrap())
            .collect();
        assert_eq!(held, ["sketch.md"]);
        assert_eq!(entries, ["shipped.md"]);

        // The bare graph's census and its own title index, for good measure.
        block_on(ws.graph().census(root)).unwrap();
        reads("Graph::census");
        block_on(ws.graph().title_index()).unwrap();
        assert_eq!(
            fs.doc_reads(&dir, revision),
            0,
            "the full title index read the declared store"
        );
    }

    // A fenced code block containing Python list comprehensions
    // (`[[float('inf')] * width ...]`) must never be mistaken for a `[[…]]`
    // wikilink — DESIGN §8's motivating example, life-sized.
    #[test]
    fn check_does_not_flag_python_list_comprehensions_in_a_code_block_as_broken_links() {
        let dir = tempdir("code-brackets");
        write(
            &dir,
            "index.md",
            "---\ntitle: Root\n---\n\n\
             ```python\n\
             dp_matrix = [[float('inf')] * width for _ in range(m + 1)]\n\
             ptr_matrix = [[None] * width for _ in range(m + 1)]\n\
             ```\n\n\
             See [[gone.md]] for the real broken link.\n",
        );
        let ws = Workspace::builder(StdFs).root(&dir).build();
        let findings = block_on(ws.check("index.md")).unwrap();

        let broken: Vec<_> = findings
            .iter()
            .filter(|f| matches!(f, Finding::BrokenLink { .. }))
            .collect();
        assert_eq!(broken.len(), 1, "{findings:?}");
        assert!(matches!(broken[0], Finding::BrokenLink { target, .. } if target == "gone.md"));
    }

    #[test]
    fn a_resolving_body_wikilink_is_not_a_finding() {
        let dir = tempdir("body-clean");
        write(
            &dir,
            "index.md",
            "---\ncontents:\n- a.md\n---\nSee [[a.md]].\n",
        );
        write(&dir, "a.md", "---\npart_of: index.md\n---\n");
        let ws = Workspace::builder(StdFs).root(&dir).build();
        assert_eq!(block_on(ws.check("index.md")).unwrap(), vec![]);
    }

    #[test]
    fn angle_bracketed_and_absolute_links_resolve_in_the_graph() {
        // The root links a spaced child by an angle-bracketed,
        // workspace-absolute path, and the child points back by an absolute
        // path. Everything must resolve — no missing/broken.
        let dir = tempdir("archive-links");
        write(
            &dir,
            "index.md",
            "---\ncontents:\n- '[Notes](</My Notes/notes.md>)'\n---\n",
        );
        write(&dir, "My Notes/notes.md", "---\npart_of: /index.md\n---\n");
        let ws = Workspace::builder(StdFs).root(&dir).build();

        // The child resolves (the tree would show it, not "(missing)").
        let census = block_on(ws.census("index.md")).unwrap();
        assert!(
            census.iter().any(|e| matches!(&e.resolution,
                Resolution::Path(p) if p == &PathBuf::from("My Notes/notes.md"))),
            "{census:?}"
        );
        // And the whole graph validates: absolute inverse links back cleanly.
        assert_eq!(block_on(ws.check("index.md")).unwrap(), vec![]);
    }

    #[test]
    fn id_mismatch_flags_a_frontmatter_id_disagreeing_with_the_registry() {
        use prov_graph::identity::Id;

        // A document that carries its own `id` (frontmatter storage, DESIGN §5).
        let dir = tempdir("id-mismatch");
        write(&dir, "index.md", "---\ntitle: Home\nid: aaaaaaa\n---\n");
        let build = || {
            Workspace::builder(StdFs)
                .root(&dir)
                .identity(Minter::lazy(9))
                .index(FileIndex::new(prov_graph::MetaFormat::Yaml))
                .build()
        };

        // Registry agrees with the frontmatter → nothing to reconcile.
        let mut ws = build();
        ws.index_mut()
            .register(&Id("aaaaaaa".into()), Path::new("index.md"));
        let clean = block_on(ws.check("index.md")).unwrap();
        assert!(
            !clean
                .iter()
                .any(|f| matches!(f, Finding::IdMismatch { .. })),
            "agreeing id should not flag: {clean:?}"
        );

        // Registry records a *different* id for this path → mismatch surfaced.
        let mut ws = build();
        ws.index_mut()
            .register(&Id("bbbbbbb".into()), Path::new("index.md"));
        let findings = block_on(ws.check("index.md")).unwrap();
        assert!(
            findings.iter().any(|f| matches!(f,
                Finding::IdMismatch { frontmatter, registry: Some(reg), .. }
                if frontmatter.0 == "aaaaaaa" && reg.0 == "bbbbbbb")),
            "expected an IdMismatch: {findings:?}"
        );

        // Trust-the-registry fix rewrites the frontmatter to the registry's id.
        let mi = findings
            .iter()
            .find(|f| matches!(f, Finding::IdMismatch { .. }))
            .unwrap()
            .clone();
        let fix = block_on(ws.suggest_fix(&mi)).unwrap().unwrap();
        assert!(matches!(&fix, Fix::SetId { id, .. } if id.0 == "bbbbbbb"));
        block_on(ws.apply_fix(&fix)).unwrap();
        assert!(
            std::fs::read_to_string(dir.join("index.md"))
                .unwrap()
                .contains("id: bbbbbbb")
        );
        assert!(
            block_on(ws.check("index.md")).unwrap().is_empty(),
            "reconciled → clean"
        );
    }

    #[test]
    fn unregistered_id_is_found_and_adopted_into_the_registry() {
        use prov_graph::identity::Id;
        use prov_graph::index::IdIndex;

        // A document carries an `id` the (empty) registry has never seen.
        let dir = tempdir("unregistered-id");
        write(&dir, "index.md", "---\ntitle: Home\nid: aaaaaaa\n---\n");
        let mut ws = Workspace::builder(StdFs)
            .root(&dir)
            .identity(Minter::lazy(9))
            .index(FileIndex::new(prov_graph::MetaFormat::Yaml))
            .build();

        let findings = block_on(ws.check("index.md")).unwrap();
        let f = findings
            .iter()
            .find(|f| matches!(f, Finding::UnregisteredId { frontmatter, .. } if frontmatter.0 == "aaaaaaa"))
            .expect("expected an UnregisteredId")
            .clone();

        // The fix adopts the self-stored id into the registry.
        let fix = block_on(ws.suggest_fix(&f)).unwrap().unwrap();
        assert!(matches!(&fix, Fix::RegisterId { id, .. } if id.0 == "aaaaaaa"));
        block_on(ws.apply_fix(&fix)).unwrap();
        assert_eq!(
            ws.index().id_for_path(Path::new("index.md")),
            Some(Id("aaaaaaa".into()))
        );
        assert!(
            block_on(ws.check("index.md")).unwrap().is_empty(),
            "adopted → clean"
        );
    }

    #[test]
    fn unstamped_id_is_found_and_written_into_the_document() {
        use crate::config::IdStorage;
        use prov_graph::identity::Id;
        use prov_graph::index::IdIndex;

        // A registry-only workspace: the id lives in the registry and the
        // document carries nothing — exactly the state a vault is in the moment
        // it converts to stamping storage.
        let dir = tempdir("unstamped-id");
        write(&dir, "index.md", "---\ntitle: Home\n---\n");
        let build = |storage| {
            let mut ws = Workspace::builder(StdFs)
                .root(&dir)
                .identity(Minter::lazy(9))
                .index(FileIndex::new(prov_graph::MetaFormat::Yaml))
                .id_storage(storage)
                .build();
            ws.index_mut()
                .register(&Id("aaaaaaa".into()), Path::new("index.md"));
            ws
        };

        // Registry-only storage does not expect a stamp, so it raises nothing.
        let ws = build(IdStorage::Registry);
        assert!(
            block_on(ws.check("index.md")).unwrap().is_empty(),
            "registry-only storage should not ask for a stamp"
        );

        // Stamping storage names the gap.
        let mut ws = build(IdStorage::Frontmatter);
        let findings = block_on(ws.check("index.md")).unwrap();
        let f = findings
            .iter()
            .find(|f| matches!(f, Finding::UnstampedId { registry, .. } if registry.0 == "aaaaaaa"))
            .expect("expected an UnstampedId")
            .clone();

        // And the fix writes the registry's id down into the document, leaving
        // the registry itself untouched.
        let fix = block_on(ws.suggest_fix(&f)).unwrap().unwrap();
        assert!(matches!(&fix, Fix::SetId { id, .. } if id.0 == "aaaaaaa"));
        block_on(ws.apply_fix(&fix)).unwrap();
        assert!(
            std::fs::read_to_string(dir.join("index.md"))
                .unwrap()
                .contains("id: aaaaaaa")
        );
        assert_eq!(
            ws.index().id_for_path(Path::new("index.md")),
            Some(Id("aaaaaaa".into()))
        );
        assert!(
            block_on(ws.check("index.md")).unwrap().is_empty(),
            "stamped → clean"
        );
    }

    #[test]
    fn an_unlinked_document_in_a_known_directory_is_reported_as_an_orphan() {
        let dir = tempdir("orphan");
        // index links a.md; a.md links back. loose.md sits in the *root*
        // directory (which is reached) but nobody points at it — the onboarding
        // signal.
        write(&dir, "index.md", "---\ncontents:\n- a.md\n---\n");
        write(&dir, "a.md", "---\npart_of: index.md\n---\n");
        write(
            &dir,
            "loose.md",
            "---\ntitle: Loose\n---\njust sitting here\n",
        );
        let ws = Workspace::builder(StdFs).root(&dir).build();
        let findings = block_on(ws.check("index.md")).unwrap();

        // loose.md is flagged…
        assert!(
            findings.iter().any(
                |f| matches!(f, Finding::Orphan { doc, .. } if doc == &PathBuf::from("loose.md"))
            ),
            "{findings:?}"
        );
        // …but the linked files (root + reachable child) are not.
        assert!(
            !findings
                .iter()
                .any(|f| matches!(f, Finding::Orphan { doc, .. }
                if doc == &PathBuf::from("index.md") || doc == &PathBuf::from("a.md"))),
            "linked files must not be orphans: {findings:?}"
        );
    }

    #[test]
    fn a_document_in_an_unreached_directory_is_not_an_orphan() {
        // Reachability-bounded discovery (DESIGN §8): a subdirectory nothing links
        // into — a nested workspace, a vendored tree, a scratch folder — is never
        // scanned, so its documents are invisible to `check` rather than orphaned.
        let dir = tempdir("orphan-bounded");
        write(&dir, "index.md", "---\ncontents:\n- a.md\n---\n");
        write(&dir, "a.md", "---\npart_of: index.md\n---\n");
        write(&dir, "vendor/other.md", "---\ntitle: Vendored\n---\n");
        let ws = Workspace::builder(StdFs).root(&dir).build();
        let findings = block_on(ws.check("index.md")).unwrap();
        assert_eq!(
            findings,
            vec![],
            "an unlinked subdirectory yields no findings: {findings:?}"
        );
    }

    /// The declared scope bounds `check` the way prov's own parked stores do.
    ///
    /// The case the axis exists for: another tool's store sits beside the root,
    /// its documents internally well-linked and claiming each other as parents.
    /// Undeclared, that claim reaches `missing_containment` and the store's
    /// interior becomes this workspace's findings. Declared, the walk never
    /// enters it.
    #[test]
    fn a_declared_directory_keeps_its_interior_out_of_check() {
        let dir = tempdir("scope-check");
        write(&dir, "index.md", "---\ncontents:\n- a.md\n---\n");
        write(&dir, "a.md", "---\npart_of: index.md\n---\n");
        // A store whose top document claims the tree — the shape a bounded
        // sweep cannot ignore, because the claim is what survives the bound.
        write(&dir, "history/rev.md", "---\npart_of: ../index.md\n---\n");

        let bare = Workspace::builder(StdFs).root(&dir).build();
        let unbounded = block_on(bare.check("index.md")).unwrap();
        assert!(
            !unbounded.is_empty(),
            "undeclared, the store's claim is this workspace's problem"
        );

        let scoped = Workspace::builder(StdFs)
            .root(&dir)
            .out_of_scope([PathBuf::from("history")])
            .build();
        let findings = block_on(scoped.check("index.md")).unwrap();
        assert_eq!(
            findings,
            vec![],
            "declared out of scope, nothing in it is reported: {findings:?}"
        );
    }

    #[test]
    fn a_disconnected_island_is_reported_once_at_the_link_it_is_missing() {
        // The failure the bounded sweep cannot see: a whole subtree, internally
        // well-linked, that no `contents` anywhere points into. Every document
        // in it is unreachable, and the bounded sweep alone would report
        // **clean** — precisely *because* it never scans the directory. What
        // survives the bound is the island's own claim: its top document names
        // a parent in the tree, and that parent does not list it.
        //
        // One finding, at that one link. The interior is left alone: writing the
        // entry makes the whole subtree reachable, so reporting its members too
        // would be four findings for one broken link.
        let dir = tempdir("island");
        write(&dir, "index.md", "---\ntitle: Home\n---\n");
        write(
            &dir,
            "daily/index.md",
            "---\ntitle: Daily\npart_of: /index.md\ncontents:\n- '[Oct](/daily/oct/index.md)'\n---\n",
        );
        write(
            &dir,
            "daily/oct/index.md",
            "---\ntitle: Oct\npart_of: /daily/index.md\ncontents:\n- '[D1](/daily/oct/d1.md)'\n---\n",
        );
        write(
            &dir,
            "daily/oct/d1.md",
            "---\ntitle: D1\npart_of: /daily/oct/index.md\n---\n",
        );
        // Never claimed anything, so it is still none of prov's business.
        write(&dir, "vendor/dup.md", "---\ntitle: Vendored\n---\n");

        let mut ws = Workspace::builder(StdFs).root(&dir).build();
        let findings = block_on(ws.check("index.md")).unwrap();
        assert_eq!(
            findings,
            vec![Finding::MissingContainment {
                doc: PathBuf::from("daily/index.md"),
                parent: PathBuf::from("index.md"),
            }],
            "one island, one finding, and the vendored tree still invisible: {findings:?}"
        );

        // And the repair is derived — the document already said where it goes —
        // so it needs no answer from anyone, and it brings the subtree back whole.
        let remedies = block_on(ws.remedies(&findings[0])).unwrap();
        assert_eq!(remedies.len(), 1);
        assert_eq!(remedies[0].warrant, Warrant::Derived);
        block_on(ws.apply_fix(&remedies[0].fix)).unwrap();
        assert_eq!(block_on(ws.check("index.md")).unwrap(), vec![]);
    }

    #[test]
    fn stacked_islands_are_all_reported_in_one_run() {
        // An island whose own parent is an island: `2025` claims `daily`, which
        // claims the root, and neither is listed. Membership is a closure for
        // exactly this reason — settling for "claims something *reachable*"
        // would report one layer per run and make a five-deep vault five runs of
        // `check --fix`.
        let dir = tempdir("island-stacked");
        write(&dir, "index.md", "---\ntitle: Home\n---\n");
        write(
            &dir,
            "d/index.md",
            "---\ntitle: Daily\npart_of: /index.md\n---\n",
        );
        write(
            &dir,
            "d/y/index.md",
            "---\ntitle: Year\npart_of: /d/index.md\n---\n",
        );

        let ws = Workspace::builder(StdFs).root(&dir).build();
        let findings = block_on(ws.check("index.md")).unwrap();
        assert_eq!(
            findings,
            vec![
                Finding::MissingContainment {
                    doc: PathBuf::from("d/index.md"),
                    parent: PathBuf::from("index.md"),
                },
                Finding::MissingContainment {
                    doc: PathBuf::from("d/y/index.md"),
                    parent: PathBuf::from("d/index.md"),
                },
            ],
            "both layers, one run: {findings:?}"
        );
    }

    #[test]
    fn an_unlinked_document_that_claims_its_parent_is_not_also_an_orphan() {
        // The same document, seen by two passes. `loose.md` sits in a reached
        // directory, so the bounded sweep calls it an orphan ("adopt it — where?"),
        // while its own `part_of` already answers the question. The specific
        // finding wins and the vague one stands down: one broken link, one finding,
        // one repair with nothing to choose.
        let dir = tempdir("orphan-claims-parent");
        write(&dir, "index.md", "---\ntitle: Home\n---\n");
        write(
            &dir,
            "loose.md",
            "---\ntitle: Loose\npart_of: /index.md\n---\n",
        );

        let findings = block_on(
            Workspace::builder(StdFs)
                .root(&dir)
                .build()
                .check("index.md"),
        )
        .unwrap();
        assert_eq!(
            findings,
            vec![Finding::MissingContainment {
                doc: PathBuf::from("loose.md"),
                parent: PathBuf::from("index.md"),
            }],
            "reported as the missing link it is, and not twice: {findings:?}"
        );
    }

    /// The attachment card `prov attach photo.jpg` writes, minus its hash.
    const PHOTO_CARD: &str = "title: Photo\npart_of: '[Home](/index.md)'\n\
        content: photo.jpg\nattachment: true\n";

    #[test]
    fn a_sidecar_its_parent_dropped_is_missing_containment() {
        // spec §4 calls a sidecar "an ordinary content node", and a `.md` in the
        // same place is reported — so a card the parent stopped listing must be
        // too, with the same derived repair. Neither pass may choose its
        // population by prose extension: `photo.jpg.yaml` is not prose.
        let dir = tempdir("sidecar-dropped");
        write(&dir, "index.md", "---\ntitle: Home\n---\n");
        std::fs::write(dir.join("photo.jpg"), b"\xff\xd8\x01").unwrap();
        write(&dir, "photo.jpg.yaml", PHOTO_CARD);

        let mut ws = Workspace::builder(StdFs).root(&dir).build();
        let findings = block_on(ws.check("index.md")).unwrap();
        assert_eq!(
            findings,
            vec![Finding::MissingContainment {
                doc: PathBuf::from("photo.jpg.yaml"),
                parent: PathBuf::from("index.md"),
            }],
            "the card, once, and not its payload: {findings:?}"
        );

        let remedies = block_on(ws.remedies(&findings[0])).unwrap();
        assert_eq!(remedies.len(), 1);
        assert_eq!(remedies[0].warrant, Warrant::Derived);
        block_on(ws.apply_fix(&remedies[0].fix)).unwrap();
        assert_eq!(block_on(ws.check("index.md")).unwrap(), vec![]);
    }

    #[test]
    fn a_sidecar_nothing_links_is_an_orphan_and_machinery_is_not() {
        // A card that names no parent is an orphan like any document. The
        // whole-file documents around it that are *not* cards — a config, a
        // manifest store, a vocabulary — are machinery, unlinked by design, and
        // stay out of both passes.
        let dir = tempdir("sidecar-orphan");
        write(&dir, "index.md", "---\ntitle: Home\n---\n");
        std::fs::write(dir.join("photo.jpg"), b"\xff\xd8\x01").unwrap();
        write(
            &dir,
            "photo.jpg.yaml",
            "title: Photo\ncontent: photo.jpg\nattachment: true\n",
        );
        write(&dir, "prov.yaml", "workspace_id: notes\n");
        write(
            &dir,
            "photos.manifest.yaml",
            "title: Photos\nroot: photos/\nfiles: []\n",
        );
        write(&dir, "sub/terms.yaml", "- term: draft\n");

        let findings = block_on(
            Workspace::builder(StdFs)
                .root(&dir)
                .build()
                .check("index.md"),
        )
        .unwrap();
        assert_eq!(
            findings,
            vec![Finding::Orphan {
                doc: PathBuf::from("photo.jpg.yaml"),
                root: PathBuf::from("index.md"),
            }],
            "{findings:?}"
        );
    }

    #[test]
    fn an_orphan_in_a_reached_subdirectory_is_still_flagged() {
        // Scope grows with the links: once a directory is reached (a document in
        // it is linked), its *other* unlinked files become orphans.
        let dir = tempdir("orphan-reached-sub");
        write(&dir, "index.md", "---\ncontents:\n- notes/one.md\n---\n");
        write(&dir, "notes/one.md", "---\npart_of: ../index.md\n---\n");
        write(&dir, "notes/stray.md", "---\ntitle: Stray\n---\n");
        let ws = Workspace::builder(StdFs).root(&dir).build();
        let findings = block_on(ws.check("index.md")).unwrap();
        assert!(
            findings.iter().any(
                |f| matches!(f, Finding::Orphan { doc, .. } if doc == &PathBuf::from("notes/stray.md"))
            ),
            "a stray file in a reached directory is an orphan: {findings:?}"
        );
    }

    #[test]
    fn a_case_mismatched_link_target_is_not_also_an_orphan() {
        // docs/DESIGN.md is linked, but by the wrong case (docs/design.md). It
        // must surface as a CaseMismatch, never doubly as an Orphan.
        let dir = tempdir("orphan-case");
        write(&dir, "index.md", "---\ncontents:\n- docs/design.md\n---\n");
        write(&dir, "docs/DESIGN.md", "---\npart_of: ../index.md\n---\n");
        let ws = Workspace::builder(StdFs).root(&dir).build();
        let findings = block_on(ws.check("index.md")).unwrap();

        assert!(
            findings
                .iter()
                .any(|f| matches!(f, Finding::CaseMismatch { .. })),
            "{findings:?}"
        );
        assert!(
            !findings.iter().any(|f| matches!(f, Finding::Orphan { .. })),
            "the case-mismatched file's real name is reached, so it is not an orphan: {findings:?}"
        );
    }

    #[test]
    fn duplicate_containment_is_found() {
        let dir = tempdir("dup");
        write(&dir, "index.md", "---\ncontents:\n- a.md\n- b.md\n---\n");
        write(
            &dir,
            "a.md",
            "---\npart_of: index.md\ncontents:\n- b.md\n---\n",
        );
        write(&dir, "b.md", "---\npart_of: index.md\n---\n");
        let ws = Workspace::builder(StdFs).root(&dir).build();
        let findings = block_on(ws.check("index.md")).unwrap();
        assert!(
            findings
                .iter()
                .any(|f| matches!(f, Finding::DuplicateContainment { .. })),
            "{findings:?}"
        );
    }

    #[test]
    fn a_check_diff_separates_what_an_operation_fixed_broke_and_inherited() {
        let orphan = |name: &str| Finding::Orphan {
            doc: PathBuf::from(name),
            root: PathBuf::from("index.md"),
        };
        let (repaired, inherited, broken) = (orphan("a.md"), orphan("b.md"), orphan("c.md"));

        let diff = CheckDiff::between(
            &[repaired.clone(), inherited.clone()],
            &[inherited.clone(), broken.clone()],
        );
        assert_eq!(diff.fixed, vec![repaired]);
        assert_eq!(diff.introduced, vec![broken]);
        assert_eq!(diff.pre_existing, vec![inherited]);
        // The verdict is about what this operation *did* — a workspace still
        // dirty from problems it inherited is not this operation's failure.
        assert!(!diff.is_clean());
        assert!(!diff.is_empty());
    }

    #[test]
    fn a_check_diff_over_an_unchanged_workspace_is_empty_but_not_clean_of_findings() {
        let standing = Finding::Orphan {
            doc: PathBuf::from("a.md"),
            root: PathBuf::from("index.md"),
        };
        let same = std::slice::from_ref(&standing);
        let diff = CheckDiff::between(same, same);
        assert!(diff.fixed.is_empty() && diff.introduced.is_empty());
        assert_eq!(diff.pre_existing, vec![standing]);
        // Broke nothing, so clean — even though the workspace is not.
        assert!(diff.is_clean());
        assert!(diff.is_empty());

        // And two clean runs agree on everything.
        assert_eq!(CheckDiff::between(&[], &[]), CheckDiff::default());
    }
}
