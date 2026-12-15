//! The census types, the spanning-tree walker that fills them in, and the
//! reachability views built over the result. See the module doc at
//! [`crate::graph`] for why the census is ground truth.

use std::collections::{BTreeMap, BTreeSet};

use crate::hash::FastSet;
use std::fmt;
use std::ops::Range;
use std::path::{Path, PathBuf};

use super::Graph;
use crate::document::is_opaque_payload;
use crate::error::Result;
use crate::fs::ReadStorage;
use crate::identity::{self, Id};
use crate::index::IdIndex;
use crate::link::{self, Link};
use crate::title::{self, TitleIndex, TitleMatch};

use super::Target;

/// Where in a document a forward link is written — a frontmatter relation
/// field or a body wikilink. Carried by every link-resolution finding
/// (`prov`'s `Finding`, derived in `validate` — see
/// [`StructuralFact`]) and every [`CensusEntry`] so a report can point at the
/// exact site.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkSite {
    /// A frontmatter relation field, by name (e.g. `contents`, `links`) and,
    /// where the field is a list, by the item's position in it.
    ///
    /// The index is what lets a consumer point at *the* item rather than the
    /// key: a `contents` list that names the same missing target twice is two
    /// findings, and without it nothing in either says which row is which.
    /// `None` for a scalar field (`part_of`, `content`) — see
    /// [`Edge::index`](crate::relation::Edge::index) for how a list is counted.
    Relation { field: String, index: Option<usize> },
    /// A value of a path-valued field — a `fields` declaration of `type: ref`
    /// — at its concrete address: `sources[2].resource`, the declared
    /// `sources[].resource` with the list position filled in, or
    /// `sources[2].resource[1]` when the value there is itself a list. The
    /// address is the whole of the site: it is what a finding prints and
    /// what a repair edits, and it parses back as a
    /// [`Address`](crate::field::Address). Not a relation — no inverse, never
    /// spanning — which is why [`relation`](Self::relation) is `None` for it.
    Field { path: String },
    /// A link in the body, at this byte span: a `[[…]]` wikilink, a
    /// markdown/djot `[label](target)`, or the `[alt](target)` of an
    /// `![alt](target)` image (the span starts after the `!`, as
    /// [`BodyLink`](crate::link::BodyLink) reports it).
    Body(Range<usize>),
}

impl LinkSite {
    /// A relation site for a scalar field — the form every field that is not
    /// a list takes (`content`, `manifest`, `root`).
    pub fn field(name: impl Into<String>) -> Self {
        LinkSite::Relation {
            field: name.into(),
            index: None,
        }
    }

    /// The relation field this site is in, if it is a frontmatter site.
    pub fn relation(&self) -> Option<&str> {
        match self {
            LinkSite::Relation { field, .. } => Some(field),
            LinkSite::Field { .. } | LinkSite::Body(_) => None,
        }
    }

    /// The concrete address of a frontmatter site — the editor path a rewrite
    /// addresses. `None` for a body site.
    pub fn address(&self) -> Option<crate::field::Address> {
        match self {
            LinkSite::Relation { field, index } => {
                let address = crate::field::Address::key(field);
                Some(match index {
                    Some(i) => address.item(*i),
                    None => address,
                })
            }
            LinkSite::Field { path } => crate::field::Address::parse(path),
            LinkSite::Body(_) => None,
        }
    }
}

/// One frontmatter link site as [`Graph::frontmatter_links`] enumerates it:
/// where it is, as a [`LinkSite`] and as the [`Address`](crate::field::Address)
/// an editor takes, and the target exactly as written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrontmatterLink {
    pub site: LinkSite,
    pub address: crate::field::Address,
    pub raw: String,
}

impl fmt::Display for LinkSite {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LinkSite::Relation {
                field,
                index: Some(i),
            } => write!(f, "{field}[{i}]"),
            LinkSite::Relation { field, index: None } => f.write_str(field),
            LinkSite::Field { path } => f.write_str(path),
            LinkSite::Body(_) => f.write_str("body"),
        }
    }
}

/// How a forward link resolves against the workspace. Path and id forms stay
/// distinct on purpose: the registry owns id resolution (location-independent,
/// stable across moves), while a path is checked against the on-disk name — so
/// a caller can tell which links a rename must rewrite (paths) from which it
/// must leave alone (ids).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution {
    /// A path target that resolves to an existing file (exact name).
    Path(PathBuf),
    /// A path target that only matches case-insensitively; `got` is the target
    /// as resolved, `actual` the exact on-disk name.
    CaseMismatch { got: PathBuf, actual: String },
    /// A path target with nothing on disk.
    Broken,
    /// A `id:<id>` target the registry resolves to the live path `to`.
    Id { id: Id, to: PathBuf },
    /// A well-formed `id:<id>` target with no live registry entry;
    /// `tombstoned` separates "deleted" from "never issued here" (§4 hazard).
    DanglingId { id: Id, tombstoned: bool },
    /// A `id:<id>` target failing its check character — a typo.
    MalformedId,
    /// A nominal (alias) target several documents claim — unresolvable.
    /// `candidates` are the sharers, sorted.
    AmbiguousAlias {
        name: String,
        candidates: Vec<PathBuf>,
    },
    /// A URL / mail address — off-workspace, never resolved or rewritten.
    External,
    /// A target that is *only* a locator (`#3`) — a place inside the document
    /// the link is written in.
    ///
    /// A clean resolution, not a finding, on the same grounds as any other
    /// locator: prov does not read a document's internal address space, so it
    /// has no evidence about whether `#3` names anything. See
    /// [`Target::SameDocument`] for why this is its own case rather than a
    /// [`Resolution::Path`] of the citing document.
    SameDocument,
    /// An `id:<workspace>/<id>` target naming a document in another workspace.
    ///
    /// A clean resolution, not a finding: prov holds no map from a workspace
    /// name to a location (see
    /// [`Target::Foreign`]), so it has no
    /// evidence either way about whether the target exists. Reporting a link it
    /// cannot check as broken would be a false positive every host would then
    /// have to suppress — and a `check` that must be filtered is one nobody
    /// reads. The id is deliberately **not** check-verified: the foreign
    /// workspace owns its id space and need not be a prov workspace.
    Foreign { workspace: String, id: Id },
}

impl Resolution {
    /// The workspace path this link reaches, if it resolves to one (by path or
    /// through the registry) — what the spanning walk descends into and what a
    /// backlink map keys on. `None` for broken, dangling, malformed, external.
    pub fn resolved_path(&self) -> Option<&PathBuf> {
        match self {
            Resolution::Path(p)
            | Resolution::CaseMismatch { got: p, .. }
            | Resolution::Id { to: p, .. } => Some(p),
            _ => None,
        }
    }
}

/// One forward link as found in a document: where it is written and how it
/// resolves. The unit of the
/// [`census`](Graph::census).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CensusEntry {
    /// The document that declares the link (workspace-relative).
    pub source: PathBuf,
    /// Where in `source` the link is written.
    pub site: LinkSite,
    /// The target exactly as written (bare — the `[label](…)` wrapper stripped).
    pub target_text: String,
    /// The display label the link carried, when written `[label](target)` /
    /// `[[target|label]]` — `None` for a bare target. Kept so a caller can check
    /// a label against the target's current title (stale-label detection) without
    /// re-reading the source.
    pub label: Option<String>,
    /// How the target resolves.
    pub resolution: Resolution,
}

/// An inbound reference to a document, as discovered by the census: which
/// document links here ([`source`](Backlink::source)), where in it
/// ([`site`](Backlink::site)), and whether the link is by stable id (survives
/// moves) or by path (rewritten on a move). The inverse of a forward
/// [`CensusEntry`] — the marquee payoff of the identity layer (DESIGN §6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Backlink {
    /// The document that links to the target.
    pub source: PathBuf,
    /// Where in `source` the link is written.
    pub site: LinkSite,
    /// `true` when the link is a `id:<id>` reference (location-independent),
    /// `false` when it is a path.
    pub by_id: bool,
    /// `true` when the reference names an attachment's **payload** rather
    /// than its sidecar — a `![](photo.jpg)` embed rather than a `contents`
    /// entry or an `id:` reference to `photo.jpg.yaml`. Only
    /// [`backlinks_to_node`](Graph::backlinks_to_node) asks about both handles
    /// at once, so only it sets this; the per-path
    /// [`backlinks`](Graph::backlinks) and [`backlinks_to`](Graph::backlinks_to)
    /// answer for the one path they were given and leave it `false`.
    pub via_payload: bool,
}

enum NameMatch {
    Exact,
    CaseOnly(String),
    None,
}

/// A structural observation the walk makes as it traverses — not a verdict,
/// just what it saw: a document that would not load, a self-stored id
/// disagreeing with (or absent from) the registry, a spanning edge that
/// revisits an already-reached node, a spanning child whose inverse field
/// does not point back, or a `content` pointer that failed to resolve.
///
/// These are facts about *traversal state* — they need the queue, the
/// visited set, the inverse lookup — so only the walk can raise them; a
/// single [`CensusEntry`]'s [`Resolution`] is not enough (that half of the
/// story is `validate`'s [`CensusEntry`]-keyed
/// `prov`'s `validate` instead, since a resolution *is* already the
/// fact). `validate::check` turns each variant here into the
/// `prov`'s `Finding` that names it — one to one, since
/// the walk already knows exactly what happened and there is nothing left to
/// infer. Keeping the enum here rather than importing `Finding` is what
/// keeps `graph` a pure "plain text → walkable graph" layer: it reports what
/// it found, never how that should be judged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StructuralFact {
    /// A document that exists but could not be read or parsed.
    Unreadable { doc: PathBuf, error: String },
    /// A document's self-stored `id` frontmatter disagrees with the registry
    /// (or claims an id the registry hands to a different document).
    /// `registry` is `None` when the registry has no record of the path at
    /// all under this id.
    IdMismatch {
        doc: PathBuf,
        frontmatter: Id,
        registry: Option<Id>,
    },
    /// A document carries a self-stored `id` the registry has no record of.
    UnregisteredId { doc: PathBuf, frontmatter: Id },
    /// A stamping workspace's registered document does not carry its own
    /// `id` frontmatter.
    UnstampedId { doc: PathBuf, registry: Id },
    /// A spanning target already reached by the walk — a cycle or a second
    /// parent.
    DuplicateContainment { doc: PathBuf, target: String },
    /// A spanning child whose inverse field does not link back to `doc`.
    MissingInverse {
        doc: PathBuf,
        child: PathBuf,
        inverse: String,
    },
    /// A `content` pointer resolving only case-insensitively.
    CaseMismatch {
        doc: PathBuf,
        site: LinkSite,
        target: String,
        actual: String,
    },
    /// A `content` pointer resolving to nothing on disk.
    BrokenLink {
        doc: PathBuf,
        site: LinkSite,
        target: String,
    },
    /// A node declaring both `content` and `manifest` — a sidecar for one
    /// payload and for a whole directory at once. The two are mutually
    /// exclusive ([`crate::manifest`]), and neither reading is safe to pick.
    ManifestConflict { doc: PathBuf },
}

/// The result of one spanning-tree
/// [`walk`](Graph::census): the forward-link census,
/// the structural facts observed from traversal state, and the prose body
/// files reached through separated nodes' `content` pointers (tracked for
/// the orphan check, deliberately absent from the census).
pub struct Walk {
    pub census: Vec<CensusEntry>,
    pub facts: Vec<StructuralFact>,
    pub content_bodies: Vec<PathBuf>,
}

/// The set of workspace-relative paths a walk from `start` reaches: `start`
/// itself, every path a census link resolves to (any relation, a body link or
/// image, or an id through the registry), and every `content` target.
///
/// A **case-mismatched** link counts its *actual* on-disk file as reached, so a
/// file is never both case-mismatched and orphaned. Prose bodies (and attachment
/// payloads) arrive through `content_bodies` rather than the census, because a
/// `content` pointer is not a graph edge — but it does reach a file, which is
/// what every caller here cares about.
///
/// The one definition of "reachable" that the orphan check, the fixity pass, the
/// vocabulary pass, and the history capture set all share (DESIGN §8).
///
/// A census holds one entry per *link*, and a workspace links the same few
/// documents over and over: twenty thousand notes with sixty links each is a
/// million entries naming twenty thousand paths. Ordered insertion compares
/// paths component by component, so sending every entry through the tree costs
/// a dozen of those comparisons each, for an answer the first sighting settled.
/// The census is thinned through a hash set first, and only the distinct
/// targets pay for the ordering.
pub fn reachable_set(
    start: &Path,
    census: &[CensusEntry],
    content_bodies: &[PathBuf],
) -> BTreeSet<PathBuf> {
    let mut reachable: Vec<PathBuf> = Vec::with_capacity(census.len() + 1);
    reachable.push(link::normalize(start));
    reachable.extend(content_bodies.iter().cloned());
    // By the paths' bytes: `Path`'s hash is a hasher call per component, and
    // this runs once per link in the workspace.
    let mut seen: FastSet<&std::ffi::OsStr> = FastSet::default();
    for entry in census {
        match &entry.resolution {
            Resolution::Path(p) | Resolution::Id { to: p, .. } => {
                if seen.insert(p.as_os_str()) {
                    reachable.push(p.clone());
                }
            }
            Resolution::CaseMismatch { got, actual } => {
                reachable.push(got.with_file_name(actual));
            }
            _ => {}
        }
    }
    path_set(reachable)
}

/// `paths` as an ordered set, built for less than inserting them one by one.
///
/// [`Path`]'s order compares component by component, which is several times
/// the cost of comparing bytes, and inserting ten thousand paths costs a
/// dozen comparisons each. So the paths are sorted by their bytes first: that
/// order is [`Path`]'s except where a name holds a byte below `/` (`a-b`
/// sorts before `a/b` by bytes, after it by components), so the stable sort
/// that collecting into the set performs finds them almost in order, and
/// costs about one comparison each.
pub(crate) fn path_set(mut paths: Vec<PathBuf>) -> BTreeSet<PathBuf> {
    paths.sort_unstable_by(|a, b| {
        a.as_os_str()
            .as_encoded_bytes()
            .cmp(b.as_os_str().as_encoded_bytes())
    });
    paths.dedup();
    paths.into_iter().collect()
}

impl<FS: ReadStorage, Ix: IdIndex> Graph<FS, Ix> {
    /// [`reachable_set`], minus any **shadowed attachment payload**
    /// (`attach --opaque`) and any **covered payload** (an opaque file under a
    /// manifest's root) — the population a pass may parse *as a document*.
    ///
    /// A shadowed payload is still reachable (it must not be reported as an
    /// orphan, and it is still fixity-checked *through its sidecar*), but its
    /// bytes are an exhibit prov promised never to interpret. That is the same
    /// bound [`is_shadowed_payload`](Graph::is_shadowed_payload) already
    /// holds the flat title and id scans to; this is its reachability-walk
    /// counterpart, for `prov`'s `vocabulary_findings` and
    /// `prov`'s `fixity_findings` — the two passes that load
    /// every reachable path and read its frontmatter.
    ///
    /// The listing `is_shadowed_payload` needs is built the same way
    /// `prov`'s `orphans` builds one: the direct children of every
    /// directory the reachable set occupies, so a shadow check costs a set
    /// lookup per candidate extension rather than a stat.
    ///
    /// A covered payload arrives here when a document links it from its body.
    /// It is still reached — the link resolves, and a missing file is still
    /// broken — but `manifests.md` §3 says it is not a document, so whatever
    /// metadata block its bytes happen to hold (a captured HTML page's data
    /// island, `content_hash` and all) is never taken as its own. Its fixity is
    /// the manifest's row, checked by `check`'s manifest pass.
    pub async fn reachable_documents(
        &self,
        start: &Path,
        census: &[CensusEntry],
        content_bodies: &[PathBuf],
    ) -> Result<BTreeSet<PathBuf>> {
        self.documents_among(&reachable_set(start, census, content_bodies))
            .await
    }

    /// [`reachable_documents`](Self::reachable_documents) over a reachable set
    /// the caller already holds — for a caller that wants both halves, the
    /// file set and the document set, and should not have to derive the first
    /// twice to get the second.
    pub async fn documents_among(
        &self,
        reachable: &BTreeSet<PathBuf>,
    ) -> Result<BTreeSet<PathBuf>> {
        let reached_dirs = Self::reached_dirs(reachable);
        let probe = super::ShadowProbe::over(self.direct_child_files(&reached_dirs).await?.iter());
        // The covered roots, asked only of the paths that can be documents: a
        // payload's own bytes must not get to declare a manifest either. Asked
        // at all only when an opaque path was reached, which is rare.
        //
        // A verbatim manifest claims the documents under its root as well. A
        // reached document can only be one of those when the node beside its
        // directory was reached too, so that is probed first, by the
        // `<dir>.<ext>` convention against the reached set alone — the same
        // bound `under_manifest` accepts.
        let readable: BTreeSet<PathBuf> = reachable
            .iter()
            .filter(|p| !is_opaque_payload(p))
            .cloned()
            .collect();
        // The convention read backwards, as `ShadowProbe` reads it: every
        // reached `<dir>.<ext>` names a directory that has a node beside it, so
        // the per-ancestor question is one hash lookup rather than a candidate
        // per extension probed against an ordered set.
        let node_dirs: FastSet<PathBuf> = readable
            .iter()
            .filter(|c| {
                c.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|ext| super::shadow::SIDECAR_EXTENSIONS.contains(&ext))
            })
            .map(|c| c.with_extension(""))
            .collect();
        let beside_a_node = |path: &PathBuf| {
            path.ancestors()
                .skip(1)
                .any(|dir| !dir.as_os_str().is_empty() && node_dirs.contains(dir))
        };
        let covered = if reachable.iter().any(|p| is_opaque_payload(p))
            || readable.iter().any(beside_a_node)
        {
            self.manifest_roots_claiming(&readable).await
        } else {
            Vec::new()
        };
        // Kept in `reachable`'s order, so collecting them is a bulk build
        // rather than an insert, and its comparisons, per document.
        let mut documents = Vec::with_capacity(reachable.len());
        for path in reachable {
            if covered.iter().any(|(root, verbatim)| {
                path.starts_with(root) && (*verbatim || is_opaque_payload(path))
            }) {
                continue;
            }
            if !self.is_shadowed_payload(path, &probe).await {
                documents.push(path.clone());
            }
        }
        Ok(documents.into_iter().collect())
    }

    /// Every file the workspace reaches from `start` that actually exists on
    /// disk — [`reachable_set`] over a fresh walk, filtered to real files.
    ///
    /// This is §8's bounded walk expressed as a *file set* rather than a findings
    /// list: the same population `check` validates. `prov`'s `Workspace::ignore_list`
    /// subtracts it from a top-down walk of the folder to say what is *not* the
    /// workspace — so the two answers come from one definition of what the
    /// workspace considers its own, rather than two that can disagree.
    ///
    /// [`reachable_files_within`](Self::reachable_files_within) is the same walk
    /// bounded away from directories prov parks its own bytes in.
    pub async fn reachable_files(&self, start: impl AsRef<Path>) -> Result<BTreeSet<PathBuf>> {
        let _scope = self.read_scope();
        let start = link::normalize(start);
        let parked = self.walk_parking(&start).await;
        self.reachable_files_within(start, &parked).await
    }

    /// [`reachable_files`](Self::reachable_files), told which directories are
    /// parked — see [`title_index_scoped`](Self::title_index_scoped).
    pub async fn reachable_files_within(
        &self,
        start: impl AsRef<Path>,
        parked: &[PathBuf],
    ) -> Result<BTreeSet<PathBuf>> {
        let mut files = Vec::new();
        for path in self.reachable_within(start, parked).await?.iter() {
            if self.fs().try_exists(&self.root().join(path)).await? {
                files.push(path.clone());
            }
        }
        Ok(files.into_iter().collect())
    }

    /// Every path a walk from `start` reaches, on disk or not —
    /// [`reachable_set`] over a fresh walk, or over the one this operation has
    /// already made from there: inside a read scope that nothing was written
    /// in, asking again costs a reference count. `parked` as for
    /// [`reachable_files_within`](Self::reachable_files_within).
    pub async fn reachable_within(
        &self,
        start: impl AsRef<Path>,
        parked: &[PathBuf],
    ) -> Result<std::sync::Arc<BTreeSet<PathBuf>>> {
        let start = link::normalize(start);
        if let Some(hit) = self.memo_reached(&start, parked) {
            return Ok(hit);
        }
        let walk = self.walk(&start, parked).await?;
        let reached =
            std::sync::Arc::new(reachable_set(&start, &walk.census, &walk.content_bodies));
        self.memo_remember_reached(&start, parked, std::sync::Arc::clone(&reached));
        Ok(reached)
    }

    /// Take a census of every forward link reachable from `start`: one
    /// [`CensusEntry`] per frontmatter relation edge *and* per body link —
    /// `[[…]]` wikilink, `[t](a)` link, `![a](t)` image — each carrying its
    /// [`LinkSite`] and [`Resolution`].
    ///
    /// This is the one traversal the backlink map, the integrity findings, and
    /// (via `mutate`) inbound-rename maintenance are all views over. Because it
    /// is read from the documents, it is ground truth: a stored backlink index
    /// heals *toward* the census, never the reverse.
    ///
    /// Bounded by the graph's [`Parking`](super::Parking) as seen from `start`
    /// — see [`tree_with`](Self::tree_with).
    pub async fn census(&self, start: impl AsRef<Path>) -> Result<Vec<CensusEntry>> {
        let _scope = self.read_scope();
        let start = link::normalize(start);
        let parked = self.walk_parking(&start).await;
        self.census_within(start, &parked).await
    }

    /// [`census`](Self::census), told which directories are parked — see
    /// [`title_index_scoped`](Self::title_index_scoped).
    pub async fn census_within(
        &self,
        start: impl AsRef<Path>,
        parked: &[PathBuf],
    ) -> Result<Vec<CensusEntry>> {
        Ok(self.walk(start.as_ref(), parked).await?.census)
    }

    /// The backlink map for the workspace reachable from `start`: every resolved
    /// target to the inbound references ([`Backlink`]s) that reach it, path- and
    /// id-form alike. This is the census inverted — recomputed from the
    /// documents, so it is always fresh (the Route-N "reconcile-on-load": no
    /// stored index to drift). Each target's backlinks are sorted by source.
    pub async fn backlinks(
        &self,
        start: impl AsRef<Path>,
    ) -> Result<BTreeMap<PathBuf, Vec<Backlink>>> {
        Ok(invert(self.census(start).await?))
    }

    /// The inbound references to a single `target` (workspace-relative) reachable
    /// from `start`, sorted by source. The focused form of
    /// [`backlinks`](Self::backlinks) for "who links here?".
    pub async fn backlinks_to(
        &self,
        start: impl AsRef<Path>,
        target: impl AsRef<Path>,
    ) -> Result<Vec<Backlink>> {
        Ok(inbound(self.census(start).await?, target.as_ref()))
    }

    /// The inbound references to the **node** at `target`, through whichever
    /// handle they name. For a document this is
    /// [`backlinks_to`](Self::backlinks_to). An attachment is one node with two
    /// handles — the sidecar a relation or an `id:` reference names, and the
    /// payload a body embed or a download link names — and `target` may be
    /// either: the answer holds the references to both, each reference to the
    /// payload marked [`via_payload`](Backlink::via_payload). "Used in" for a
    /// card, in one call.
    ///
    /// `backlinks_to` stays per path on purpose: `plan_scatter` counts what a
    /// scatter would leave pointing at one path, and `prov backlinks` prints
    /// the references to exactly the path it was given.
    pub async fn backlinks_to_node(
        &self,
        start: impl AsRef<Path>,
        target: impl AsRef<Path>,
    ) -> Result<Vec<Backlink>> {
        let census = self.census(start).await?;
        let (sidecar, payload) = self.attachment_handles(target.as_ref()).await;
        Ok(inbound_node(census, &sidecar, payload.as_deref()))
    }

    /// The shared spanning-tree walk: gathers the forward-link census and the
    /// structural facts ([`StructuralFact`], which depend on traversal state,
    /// not on a single link's resolution) in one pass. Frontmatter edges may
    /// be spanning and so drive descent, the single-parent check, and the
    /// inverse check; body links and images are always overlay references —
    /// censused, never spanning.
    ///
    /// "One pass" describes what it *reports*, not how many times it opens a
    /// file: descent reads each document, the inverse check reads every spanning
    /// child again to see whether it points back, and a workspace using
    /// `[[alias]]` links pays a third read per document for the title index.
    /// Three reads of everything, for one walk. So the walk opens a scope of its
    /// own rather than waiting to be given one — a caller with no interest in
    /// memos still gets a walk that reads each document once, and a caller that
    /// already opened one (`check`, a `mutate` verb) nests inside it and keeps
    /// everything the walk read.
    ///
    /// `parked` is joined by the graph's declared
    /// [`Parking::dirs`](super::Parking::dirs), as in
    /// [`tree_within`](Self::tree_within).
    pub async fn walk(&self, start: &Path, parked: &[PathBuf]) -> Result<Walk> {
        let parked = self.with_declared(parked);
        let parked = parked.as_slice();
        let _scope = self.read_scope();
        // Declared after the memo scope so it is dropped before it: the
        // backend's scope closes when the walk's reads are done, and what the
        // walk read stays remembered for the rest of the operation — which
        // is what lets a mutation load its rewrites after the scope has
        // closed without paying the backend again. See `crate::bulk`.
        let _pass = self.bulk_pass();
        let mut census = Vec::new();
        let mut structural = Vec::new();
        // Prose bodies reached through a separated node's `content` pointer.
        // Kept out of the census (not a graph edge), but tracked so the orphan
        // check does not mistake a linked body file for an unlinked one.
        let mut content_bodies = Vec::new();
        // Everything the walk will read, read ahead in parallel and kept in
        // the memo, so the loop below meets it as hits.
        self.prefetch_tree(start, true).await;
        // Keyed by the paths' bytes, as the read memo is: `Path`'s hash is a
        // hasher call per component. The walk's paths are normalized.
        let mut visited: FastSet<std::ffi::OsString> = FastSet::default();
        let mut queue = vec![link::normalize(start)];
        // What `queue` holds, for the duplicate-containment check: a path is
        // pushed only when it is neither visited nor queued, so the stack never
        // holds one twice and the set mirrors it exactly. Scanning the stack
        // instead was a path comparison per queued document per spanning link.
        let mut queued: FastSet<std::ffi::OsString> =
            queue.iter().map(|p| p.as_os_str().to_owned()).collect();

        // Past the memo's budget, the documents read ahead of the loop.
        let mut ahead = super::load::Ahead::default();

        // The nominal-resolution index, built lazily — only if a `[[alias]]` link
        // is actually encountered. A path/id workspace never scans (which, at the
        // root of a larger repo, would read every file under `target/`, vendored
        // trees, and the rest — the reported multi-second `tree`/`check`).
        let mut titles: Option<TitleIndex> = None;

        let spanning = self.relations().spanning_relation().map(str::to_owned);
        let inverse = spanning.as_deref().and_then(|s| {
            self.relations()
                .relations()
                .iter()
                .find(|r| r.name == s)
                .and_then(|r| r.inverse.clone())
        });

        while let Some(path) = queue.pop() {
            queued.remove(path.as_os_str());
            if !visited.insert(path.as_os_str().to_owned()) {
                continue;
            }
            // What this document's links say before anything is asked of the
            // filesystem or the registry — prepared by the prefetch off this
            // thread, or here when it was not. See `prepare`.
            self.read_ahead(&path, &queue, &visited, &mut ahead);
            let (read, prepared) = match ahead.remove(path.as_os_str()) {
                Some(found) => found,
                None => match self.read(&path).await {
                    Ok(read) => {
                        let prepared = self.prepared(&path, &read);
                        (read, prepared)
                    }
                    Err(e) => {
                        structural.push(StructuralFact::Unreadable {
                            doc: path,
                            error: e.to_string(),
                        });
                        continue;
                    }
                },
            };
            let doc = &read.doc;

            // Reconcile a self-stored `id` against the registry (frontmatter
            // storage, DESIGN §5). Three outcomes when a document carries its own
            // `id`: the registry agrees (nothing to do); the registry records a
            // *different* id for this path, or hands this id to another document
            // (`IdMismatch` — a drift); or the registry has never heard of the id
            // (`UnregisteredId` — the shadow got ahead of the cache).
            if let Some(fm) = doc.meta.get("id").and_then(crate::meta::Value::as_str)
                && !fm.trim().is_empty()
            {
                let fm = Id(fm.trim().to_string());
                match self.index().id_for_path(&path) {
                    Some(reg) if reg != fm => structural.push(StructuralFact::IdMismatch {
                        doc: path.clone(),
                        frontmatter: fm,
                        registry: Some(reg),
                    }),
                    Some(_) => {} // the registry agrees with the frontmatter
                    None => match self.index().resolve(&fm) {
                        // The id is live, but points at a *different* document.
                        Some(other) if other != path => {
                            structural.push(StructuralFact::IdMismatch {
                                doc: path.clone(),
                                frontmatter: fm,
                                registry: None,
                            })
                        }
                        // resolve == this path but no reverse entry: consistent.
                        Some(_) => {}
                        // The registry has no record of this id at all.
                        None => structural.push(StructuralFact::UnregisteredId {
                            doc: path.clone(),
                            frontmatter: fm,
                        }),
                    },
                }
            } else if self.id_storage().stamps_frontmatter()
                && let Some(reg) = self.index().id_for_path(&path)
            {
                // The other direction: a stamping workspace expects every
                // registered document to carry its own id, and this one does not
                // (a workspace converted from registry-only storage, or an `id`
                // stripped out of band). The registry is the authority — the id
                // is already live and linked to — so the repair writes it down.
                structural.push(StructuralFact::UnstampedId {
                    doc: path.clone(),
                    registry: reg,
                });
            }

            // Frontmatter links — relation edges, the only links that can be
            // spanning, and the values of path-valued fields, which never are.
            for front in &prepared.front {
                // `link.target` is the bare target (any `[label](…)` stripped),
                // which is what both the census and findings record.
                let site = &front.site.site;
                let link = &front.link;
                if titles.is_none() && front.alias_shaped {
                    titles = Some(self.title_index_scoped(start, parked).await?);
                }
                let resolution = self
                    .resolve_prepared(&path, link, &front.pre, titles.as_ref())
                    .await;

                if site.relation() == spanning.as_deref()
                    && site.relation().is_some()
                    && let Some(resolved) = resolution.resolved_path().cloned()
                {
                    // Single-parent check, inverse check, descent.
                    if visited.contains(resolved.as_os_str())
                        || queued.contains(resolved.as_os_str())
                    {
                        structural.push(StructuralFact::DuplicateContainment {
                            doc: path.clone(),
                            target: link.target.clone(),
                        });
                    } else {
                        // Asked of the child's metadata alone, which is kept of
                        // a document the memo has no room for.
                        if let Some(inverse) = inverse.as_deref()
                            && let Ok(child) = self.head(&resolved).await
                            && child.has_meta()
                        {
                            let kept = match &child {
                                super::load::Headed::Whole(read) => {
                                    self.memo_prepared(&resolved, read)
                                }
                                super::load::Headed::Head(_) => None,
                            };
                            let made;
                            let child_links = match &kept {
                                Some(kept) => &kept.inverse,
                                None => {
                                    made = super::prepare::inverse_links(
                                        &self.settings,
                                        &resolved,
                                        child.meta(),
                                    );
                                    &made
                                }
                            };
                            // Build the title index if a nominal inverse link needs it.
                            if titles.is_none() && child_links.iter().any(|l| l.alias_shaped) {
                                titles = Some(self.title_index_scoped(start, parked).await?);
                            }
                            let points_back = child_links.iter().any(|l| {
                                matches!(
                                    self.target_prepared(&resolved, &l.link, &l.pre, titles.as_ref()),
                                    Target::Path(back) if back == path
                                )
                            });
                            if !points_back {
                                structural.push(StructuralFact::MissingInverse {
                                    doc: path.clone(),
                                    child: resolved.clone(),
                                    inverse: inverse.to_string(),
                                });
                            }
                        }
                        queued.insert(resolved.as_os_str().to_owned());
                        queue.push(resolved);
                    }
                }

                census.push(CensusEntry {
                    source: path.clone(),
                    site: site.clone(),
                    label: link.label.clone(),
                    target_text: link.target.clone(),
                    resolution,
                });
            }

            // Body links — `[[wikilinks]]`, markdown/djot `[t](a)` links and
            // `![a](t)` images alike — overlay references, censused but never
            // spanning. An image names a payload rather than a document, and a
            // payload is not a node; but the page has said where its picture
            // is, and a picture that is not there is exactly what `check` is
            // for. So an image is censused **by path only**: a bare name in an
            // image is a file that is missing, never a nominal reference to a
            // document by title, and it neither builds the title index nor
            // resolves through it.
            for body in &prepared.body {
                let image = body.site.image;
                let wl = &body.link;
                if titles.is_none() && body.alias_shaped {
                    titles = Some(self.title_index_scoped(start, parked).await?);
                }
                let resolution = self
                    .resolve_prepared(&path, wl, &body.pre, titles.as_ref().filter(|_| !image))
                    .await;
                census.push(CensusEntry {
                    source: path.clone(),
                    site: LinkSite::Body(body.site.span.clone()),
                    label: wl.label.clone(),
                    target_text: wl.target.clone(),
                    resolution,
                });
            }

            // A separated document's `content` must resolve to an existing body
            // file. Validated here (not a graph edge, so kept out of the census).
            if let Some(content) = doc.content_attr() {
                let target = link::resolve(&path, content);
                let site = LinkSite::field("content");
                match self.exact_name(&target).await {
                    NameMatch::Exact => content_bodies.push(target),
                    NameMatch::CaseOnly(actual) => {
                        // The linked body exists under a different case: record its
                        // real name as reached (so it is not also an orphan), and
                        // still flag the portability hazard.
                        content_bodies.push(target.with_file_name(&actual));
                        structural.push(StructuralFact::CaseMismatch {
                            doc: path.clone(),
                            site,
                            target: content.to_string(),
                            actual,
                        });
                    }
                    NameMatch::None => structural.push(StructuralFact::BrokenLink {
                        doc: path.clone(),
                        site,
                        target: content.to_string(),
                    }),
                }
            }

            // A manifest node's `manifest` must resolve to an existing document,
            // the same way and for the same reason: it is not a graph edge (the
            // manifest is machinery, carrying no `part_of` and no id), but it
            // does reach a file, so the orphan pass must count it as reached.
            //
            // The rows *inside* it reach files too, and deliberately do not
            // arrive here. A covered file is opaque bytes — never a content
            // document, so never an orphan candidate — and adding ten thousand
            // of them to every walk's reachable set would make a photo archive
            // pay for a check none of those files can fail. What the manifest
            // promises about them is `check`'s manifest pass, once, not the
            // census's, per document.
            if let Some(manifest) = doc.manifest_attr() {
                if doc.content_attr().is_some() {
                    structural.push(StructuralFact::ManifestConflict { doc: path.clone() });
                }
                let target = link::resolve(&path, manifest);
                let site = LinkSite::field(crate::manifest::MANIFEST_KEY);
                match self.exact_name(&target).await {
                    NameMatch::Exact => content_bodies.push(target),
                    NameMatch::CaseOnly(actual) => {
                        content_bodies.push(target.with_file_name(&actual));
                        structural.push(StructuralFact::CaseMismatch {
                            doc: path.clone(),
                            site,
                            target: manifest.to_string(),
                            actual,
                        });
                    }
                    NameMatch::None => structural.push(StructuralFact::BrokenLink {
                        doc: path.clone(),
                        site,
                        target: manifest.to_string(),
                    }),
                }
            }
        }
        Ok(Walk {
            census,
            facts: structural,
            content_bodies,
        })
    }

    /// Read the spanning tree under `start` ahead of a walk over it, one level
    /// at a time, into the read memo: every document at one depth is read and
    /// parsed in one [`prefetch`](Self::prefetch) batch, and its children are
    /// the next. With `links`, each body's links are found there too.
    ///
    /// A batch per level rather than per parent is what makes the reading
    /// parallel whatever shape the tree is: a journal three children wide and
    /// eight deep has levels of thousands of documents, where a batch per
    /// parent would hold three, and waking the pool for three costs more than
    /// reading them. The walk that follows is unchanged and meets what was
    /// read as memo hits, so its order and findings do not depend on this.
    ///
    /// When the memo's budget is spent, the rest of the tree is read ahead
    /// into its metadata alone ([`prefetch_heads`](Self::prefetch_heads)). A
    /// walk of the tree wants no more. One that reads the links in each body
    /// reads that body as it comes to it, a few hundred at a time
    /// ([`read_ahead`](Self::read_ahead)). Does nothing where
    /// [`prefetch`](Self::prefetch) does nothing.
    pub(crate) async fn prefetch_tree(&self, start: &Path, links: bool) {
        #[cfg(all(feature = "parallel", not(target_family = "wasm")))]
        {
            if rayon::current_thread_index().is_some() || !self.memo_in_scope() {
                return;
            }
            let Some(spanning) = self.relations().spanning_relation().map(str::to_owned) else {
                return;
            };
            let mut seen: FastSet<PathBuf> = FastSet::default();
            let mut level = vec![link::normalize(start)];
            while !level.is_empty() {
                level.retain(|path| seen.insert(path.clone()));
                // Where the pool's documents lead, worked out beside their parse.
                let mut read = Vec::new();
                for some in level.chunks(super::load::AT_ONCE) {
                    // With the memo's budget spent, the rest is read ahead by
                    // its metadata alone: all that a walk of the tree wants of
                    // it, and what a walk that reads the links in each body
                    // asks of a document's children before it comes to them.
                    let heads = self.memo_spent();
                    if heads && self.memo_heads_spent() {
                        break;
                    }
                    read.extend(match heads {
                        true => self.prefetch_heads(some.iter().cloned()).await,
                        false => self.prefetch(some.iter().cloned(), links).await,
                    });
                }
                let mut from_pool: crate::hash::FastMap<PathBuf, Vec<super::prepare::Pre>> =
                    read.into_iter().collect();
                let mut next = Vec::new();
                for path in &level {
                    if let Some(children) = from_pool.remove(path) {
                        next.extend(
                            children
                                .iter()
                                .filter_map(|pre| self.spanning_target(pre))
                                .filter(|child| !seen.contains(child)),
                        );
                        continue;
                    }
                    let read = match self.memo_hit(path) {
                        Some(read) => super::load::Headed::Whole(read),
                        None => match self.memo_head(path) {
                            Some(head) => super::load::Headed::Head(head),
                            None => continue,
                        },
                    };
                    let children = read
                        .meta()
                        .get(&spanning)
                        .map(crate::meta::Value::link_strings)
                        .unwrap_or_default();
                    next.extend(
                        children
                            .iter()
                            .filter_map(|raw| self.spanning_guess(path, raw))
                            .filter(|child| !seen.contains(child)),
                    );
                }
                // The directories the next level lives in, which the walk asks
                // about for every link into them: listed now, on the pool.
                if links {
                    let mut dirs: FastSet<&std::ffi::OsStr> = FastSet::default();
                    let parents = next
                        .iter()
                        .map(|child| child.parent().unwrap_or(Path::new("")).as_os_str())
                        .filter(|dir| dirs.insert(dir))
                        .map(PathBuf::from)
                        .collect::<Vec<_>>();
                    self.prefetch_listings(parents);
                }
                level = next;
            }
        }
        #[cfg(not(all(feature = "parallel", not(target_family = "wasm"))))]
        let _ = (start, links);
    }

    /// Where a spanning link whose [`Pre`](super::prepare::Pre) is known leads,
    /// as [`spanning_guess`](Self::spanning_guess) would guess it.
    #[cfg(all(feature = "parallel", not(target_family = "wasm")))]
    fn spanning_target(&self, pre: &super::prepare::Pre) -> Option<PathBuf> {
        use super::prepare::Pre;
        match pre {
            Pre::Local(id) => self.index().resolve(id).map(link::normalize),
            Pre::Path(path) => Some(path.clone()),
            _ => None,
        }
    }

    /// Where the spanning link `raw`, declared in the document at `source`,
    /// most likely leads — what [`prefetch_tree`](Self::prefetch_tree) reads
    /// next. A guess, so it skips what it cannot make cheaply: a foreign or
    /// external link leads nowhere to read, and a nominal one is guessed as
    /// the path it spells. A wrong guess costs one failed read.
    #[cfg(all(feature = "parallel", not(target_family = "wasm")))]
    pub(super) fn spanning_guess(&self, source: &Path, raw: &str) -> Option<PathBuf> {
        let link = Link::parse(raw);
        if link.is_external() || link.is_same_document() {
            return None;
        }
        match link.id_ref() {
            Some(crate::link::IdRef::Local(id)) => self.index().resolve(&id).map(link::normalize),
            Some(_) => None,
            None => Some(link::resolve(source, &link.target)),
        }
    }

    /// [`resolve_forward`](Self::resolve_forward) for a link whose
    /// [`Pre`](super::prepare::Pre) is already known: the same answer, with
    /// only the registry and the directory listing left to ask. A nominal link
    /// goes to `resolve_forward` whole.
    async fn resolve_prepared(
        &self,
        source: &Path,
        link: &Link,
        pre: &super::prepare::Pre,
        titles: Option<&TitleIndex>,
    ) -> Resolution {
        use super::prepare::Pre;
        match pre {
            Pre::External => Resolution::External,
            Pre::SameDocument => Resolution::SameDocument,
            Pre::Foreign { workspace, id } => Resolution::Foreign {
                workspace: workspace.clone(),
                id: id.clone(),
            },
            Pre::Malformed => Resolution::MalformedId,
            Pre::Local(id) => {
                if !identity::verify(id.as_str()) {
                    return Resolution::MalformedId;
                }
                match self.index().resolve(id) {
                    Some(path) => Resolution::Id {
                        id: id.clone(),
                        to: link::normalize(path),
                    },
                    None => Resolution::DanglingId {
                        tombstoned: self.index().is_known(id),
                        id: id.clone(),
                    },
                }
            }
            Pre::Nominal => self.resolve_forward(source, link, titles).await,
            Pre::Path(resolved) => match self.exact_name(resolved).await {
                NameMatch::Exact => Resolution::Path(resolved.clone()),
                NameMatch::CaseOnly(actual) => Resolution::CaseMismatch {
                    got: resolved.clone(),
                    actual,
                },
                NameMatch::None => Resolution::Broken,
            },
        }
    }

    /// [`resolve_link_with`](Self::resolve_link_with) for a link whose
    /// [`Pre`](super::prepare::Pre) is already known — the inverse check's
    /// resolver, which neither verifies an id nor looks at the filesystem.
    fn target_prepared(
        &self,
        source: &Path,
        link: &Link,
        pre: &super::prepare::Pre,
        titles: Option<&TitleIndex>,
    ) -> Target {
        use super::prepare::Pre;
        match pre {
            Pre::External => Target::External,
            Pre::SameDocument => Target::SameDocument,
            Pre::Foreign { workspace, id } => Target::Foreign {
                workspace: workspace.clone(),
                id: id.clone(),
            },
            Pre::Malformed => Target::UnresolvedId(Id(link.target.clone())),
            Pre::Local(id) => match self.index().resolve(id) {
                Some(path) => Target::Path(link::normalize(path)),
                None => Target::UnresolvedId(id.clone()),
            },
            Pre::Nominal => self.resolve_link_with(source, link, titles),
            Pre::Path(resolved) => Target::Path(resolved.clone()),
        }
    }

    /// Resolve one forward link (declared in the document at `source`) into a
    /// [`Resolution`]. A path target is checked against the on-disk name; an
    /// `id:<id>` target resolves through the registry and stays an id-form
    /// resolution; an `id:<workspace>/<id>` target naming another workspace
    /// stops at [`Resolution::Foreign`]; a nominal (`[[My File]]`) target
    /// resolves through `titles` — `Unique` to the on-disk path, `Ambiguous` to
    /// [`Resolution::AmbiguousAlias`], `Unknown` falling through to a path (so a
    /// nominal link to nothing reports as `Broken`, like any dead link).
    async fn resolve_forward(
        &self,
        source: &Path,
        link: &Link,
        titles: Option<&TitleIndex>,
    ) -> Resolution {
        if link.is_external() {
            return Resolution::External;
        }
        if link.is_same_document() {
            return Resolution::SameDocument;
        }
        // Mirrors `Workspace::resolve_link_with`: a reference qualified with
        // this workspace's own name is local, any other qualifier is foreign,
        // and a malformed `id:` body is a broken id rather than a filename that
        // happens to contain a colon.
        let local_id = match link.id_ref() {
            Some(crate::link::IdRef::Local(id)) => Some(id),
            Some(crate::link::IdRef::Foreign { workspace, id }) => {
                if self.workspace_id().is_empty() || workspace != self.workspace_id() {
                    return Resolution::Foreign { workspace, id };
                }
                Some(id)
            }
            Some(crate::link::IdRef::Malformed) => return Resolution::MalformedId,
            None => None,
        };
        if let Some(id) = local_id {
            if !identity::verify(id.as_str()) {
                return Resolution::MalformedId;
            }
            return match self.index().resolve(&id) {
                Some(path) => Resolution::Id {
                    id,
                    to: link::normalize(path),
                },
                None => Resolution::DanglingId {
                    tombstoned: self.index().is_known(&id),
                    id,
                },
            };
        }
        // Only a nominal link needs the title index; the caller builds it lazily
        // the first time one appears, so `titles` is `Some` here whenever it is
        // consulted. If absent, fall through to path resolution.
        //
        // The *addressed* target, not the whole one — the same care
        // `resolve_link_with` takes: a locator names a place inside the document
        // an alias names, so `[[My File#v2]]` is the nominal reference
        // `[[My File]]`. Asking the index for the spelling with the locator
        // still on it misses every time and falls through to the path branch,
        // which then reports a live document as a broken link.
        let addressed = link.addressed_target();
        if let Some(titles) = titles.filter(|_| title::is_alias_shaped(addressed)) {
            match titles.resolve(addressed) {
                TitleMatch::Unique(path) => {
                    return match self.exact_name(&path).await {
                        NameMatch::Exact => Resolution::Path(path),
                        NameMatch::CaseOnly(actual) => {
                            Resolution::CaseMismatch { got: path, actual }
                        }
                        NameMatch::None => Resolution::Broken,
                    };
                }
                TitleMatch::Ambiguous(candidates) => {
                    return Resolution::AmbiguousAlias {
                        name: link.target.clone(),
                        candidates,
                    };
                }
                TitleMatch::Unknown => {}
            }
        }
        let resolved = link::resolve(source, &link.target);
        match self.exact_name(&resolved).await {
            NameMatch::Exact => Resolution::Path(resolved),
            NameMatch::CaseOnly(actual) => Resolution::CaseMismatch {
                got: resolved,
                actual,
            },
            NameMatch::None => Resolution::Broken,
        }
    }

    /// How `path`'s final component matches its parent directory's listing:
    /// exactly, only case-insensitively (the portability hazard), or not at all.
    ///
    /// Answered from the read scope's directory memo where there is one
    /// ([`crate::memo`]). This runs once per link resolved, and a workspace's
    /// links point overwhelmingly at directories the same walk has already
    /// asked about — without the memo, a flat workspace of N documents reads
    /// one directory of N entries N times over, which is where `check`'s cost
    /// went quadratic. Outside a scope it is the plain directory read it always
    /// was.
    async fn exact_name(&self, path: &Path) -> NameMatch {
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return NameMatch::None;
        };
        let Ok(names) = self.listing_shared(parent).await else {
            return NameMatch::None;
        };
        if names.holds(name) {
            return NameMatch::Exact;
        }
        match names.case_variant(name) {
            Some(actual) => NameMatch::CaseOnly(actual.to_string_lossy().into_owned()),
            None => NameMatch::None,
        }
    }
}

/// Invert a census into a backlink map: every resolved target to the inbound
/// references that reach it, each target's sorted by source.
///
/// A free function over an already-taken census, rather than a method that takes
/// one, because the caller who has to bound the walk — `prov`, which knows where
/// it parks its own bytes — has already done the walking. Taking the census as
/// an argument is what lets the bounded and unbounded callers share this.
pub fn invert(census: Vec<CensusEntry>) -> BTreeMap<PathBuf, Vec<Backlink>> {
    let mut map: BTreeMap<PathBuf, Vec<Backlink>> = BTreeMap::new();
    for entry in census {
        let by_id = matches!(entry.resolution, Resolution::Id { .. });
        let Some(target) = entry.resolution.resolved_path().cloned() else {
            continue;
        };
        map.entry(target).or_default().push(Backlink {
            source: entry.source,
            site: entry.site,
            by_id,
            via_payload: false,
        });
    }
    for links in map.values_mut() {
        links.sort_by(|a, b| a.source.cmp(&b.source).then(a.by_id.cmp(&b.by_id)));
    }
    map
}

/// The inbound references to one `target` within an already-taken census,
/// sorted by source — [`invert`] focused on a single entry.
pub fn inbound(census: Vec<CensusEntry>, target: &Path) -> Vec<Backlink> {
    inbound_node(census, target, None)
}

/// The inbound references to one node within an already-taken census, through
/// either of its handles: `target`, and — for an attachment — its `payload`,
/// each reference through the payload marked
/// [`via_payload`](Backlink::via_payload). Sorted by source, then path before
/// id, then sidecar before payload. With no payload this is [`inbound`].
pub fn inbound_node(
    census: Vec<CensusEntry>,
    target: &Path,
    payload: Option<&Path>,
) -> Vec<Backlink> {
    let target = link::normalize(target);
    let payload = payload.map(link::normalize);
    let mut links: Vec<Backlink> = census
        .into_iter()
        .filter_map(|entry| {
            let resolved = entry.resolution.resolved_path()?;
            let via_payload = if *resolved == target {
                false
            } else if Some(resolved) == payload.as_ref() {
                true
            } else {
                return None;
            };
            let by_id = matches!(entry.resolution, Resolution::Id { .. });
            Some(Backlink {
                source: entry.source,
                site: entry.site,
                by_id,
                via_payload,
            })
        })
        .collect();
    links.sort_by(|a, b| {
        a.source
            .cmp(&b.source)
            .then(a.by_id.cmp(&b.by_id))
            .then(a.via_payload.cmp(&b.via_payload))
    });
    links
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_set_is_the_set_that_inserting_each_path_builds() {
        let paths: Vec<PathBuf> = [
            "a/b.md", "a-b.md", "a.b/c.md", "a/b/c.md", "a b/c.md", "a", "a/", "a!/x.md", "a/b.md",
            "Z.md", "z/a.md", "é/x.md", "e/x.md", "", "./a.md", "a//b.md",
        ]
        .into_iter()
        .map(PathBuf::from)
        .collect();
        let inserted: BTreeSet<PathBuf> = paths.iter().cloned().collect();
        let built = path_set(paths);
        assert_eq!(built, inserted);
        assert!(built.iter().zip(built.iter().skip(1)).all(|(a, b)| a < b));
    }
    use crate::exec::block_on;
    use crate::fs::StdFs;
    use crate::graph::ReadSettings;
    use crate::index::NoIndex;

    use prov_testkit::write;
    fn tempdir(tag: &str) -> prov_testkit::Scratch {
        prov_testkit::scratch("census", tag)
    }

    /// A workspace larger than the memo keeps is walked by other means — its
    /// documents read ahead of the loop, its children asked by their metadata,
    /// its listings kept in an allowance of their own — to the same census,
    /// the same findings in the same order, and the same files.
    #[test]
    fn a_walk_past_the_budget_finds_what_one_within_it_does() {
        let dir = tempdir("past-budget");
        let rows: String = (0..60).map(|n| format!("- p/{n}.md\n")).collect();
        write(
            &dir,
            "index.md",
            format!("---\ntitle: Root\ncontents:\n{rows}- gone.md\n- deep.md\n---\n"),
        );
        for n in 0..60 {
            let part_of = match n % 7 {
                0 => String::new(),
                _ => "part_of: ../index.md\n".to_string(),
            };
            write(
                &dir,
                &format!("p/{n}.md"),
                format!(
                    "---\ntitle: Page {n}\n{part_of}---\nsee [next]({}.md), ![x](../img/{n}.png) and [none](no-{n}.md)\n",
                    (n + 1) % 60
                ),
            );
        }
        write(
            &dir,
            "deep.md",
            "---\ntitle: Deep\npart_of: index.md\ncontents:\n- p/3.md\n- deeper.md\n---\n",
        );
        write(
            &dir,
            "deeper.md",
            "---\ntitle: Deeper\npart_of: deep.md\n---\n[loose](loose.md) and [[Page 5]]\n",
        );
        write(&dir, "loose.md", "no metadata\n");
        write(&dir, "img/4.png", "x");

        let walked = |spent: bool| {
            let ws = Graph::new(StdFs, &dir, NoIndex, ReadSettings::default());
            let _scope = ws.read_scope();
            if spent {
                ws.memo_lock().spend();
            }
            let walk = block_on(ws.walk(Path::new("index.md"), &[])).unwrap();
            // Held as a large one would be: nothing whole, and the listings.
            if spent {
                assert_eq!(ws.memo_lock().len(), 0);
                assert!(ws.memo_dir(Path::new("p")).is_some());
            }
            let files = block_on(ws.reachable_files("index.md")).unwrap();
            (walk.census, walk.facts, walk.content_bodies, files)
        };
        let within = walked(false);
        assert!(
            within.3.contains(Path::new("loose.md")) && within.3.contains(Path::new("img/4.png"))
        );
        assert_eq!(walked(true), within);
    }

    /// What a walk reached is asked of it once an operation, and again after
    /// a write.
    #[test]
    fn what_is_reached_is_walked_once_until_something_is_written() {
        let dir = tempdir("reached");
        write(&dir, "index.md", "---\ntitle: Root\n---\n[a](a.md)\n");
        write(&dir, "a.md", "a\n");
        write(&dir, "b.md", "b\n");
        let ws = Graph::new(StdFs, &dir, NoIndex, ReadSettings::default());
        let _scope = ws.read_scope();
        let reached = || block_on(ws.reachable_within("index.md", &[])).unwrap();
        let first = reached();
        assert!(std::sync::Arc::ptr_eq(&first, &reached()));
        write(&dir, "index.md", "---\ntitle: Root\n---\n[b](b.md)\n");
        ws.memo_lock().forget(Path::new("index.md"));
        assert!(reached().contains(Path::new("b.md")));
    }

    /// A [`StdFs`] that counts its directory reads — the observable behind the
    /// claim that resolution asks a directory about itself once per operation
    /// and not once per link.
    #[derive(Debug, Default)]
    struct CountingFs {
        reads: std::cell::Cell<usize>,
    }

    impl CountingFs {
        fn dir_reads(&self) -> usize {
            self.reads.get()
        }
    }

    impl ReadStorage for CountingFs {
        async fn read(&self, path: &Path) -> std::io::Result<Vec<u8>> {
            StdFs.read(path).await
        }
        async fn read_to_string(&self, path: &Path) -> std::io::Result<String> {
            StdFs.read_to_string(path).await
        }
        async fn read_dir(&self, path: &Path) -> std::io::Result<Vec<crate::fs::DirEntry>> {
            self.reads.set(self.reads.get() + 1);
            StdFs.read_dir(path).await
        }
        async fn metadata(&self, path: &Path) -> std::io::Result<crate::fs::Metadata> {
            StdFs.metadata(path).await
        }
    }

    /// The regression this memo exists for. Every link resolved asks its target's
    /// parent directory whether the name is there, so without a memo a workspace
    /// of N documents in one directory reads that directory ~N times — the
    /// quadratic term that made `check` unusable on a few thousand documents.
    /// One directory, one read.
    #[test]
    fn a_walk_reads_each_directory_once_however_many_links_point_into_it() {
        let dir = tempdir("dir-memo");
        let children: Vec<String> = (0..24).map(|i| format!("n{i}.md")).collect();
        let contents = children
            .iter()
            .map(|c| format!("- {c}"))
            .collect::<Vec<_>>()
            .join("\n");
        write(
            &dir,
            "index.md",
            format!("---\ncontents:\n{contents}\n---\n"),
        );
        for child in &children {
            write(&dir, child, "---\npart_of: index.md\n---\n");
        }

        let ws = Graph::new(
            CountingFs::default(),
            &dir,
            NoIndex,
            ReadSettings::default(),
        );
        let census = block_on(ws.census("index.md")).unwrap();
        assert_eq!(census.len(), 48, "24 children, each edge and its inverse");
        assert_eq!(
            ws.fs().dir_reads(),
            1,
            "48 links into one directory should cost one listing, not 48"
        );
    }

    /// The memo is bounded by a scope, and `census` opens its own — so a second
    /// census sees the directory as it stands now, not as the first one found it.
    #[test]
    fn a_directory_read_does_not_outlive_the_operation_that_made_it() {
        let dir = tempdir("dir-memo-scope");
        write(&dir, "index.md", "---\ncontents:\n- a.md\n---\n");

        let ws = Graph::new(StdFs, &dir, NoIndex, ReadSettings::default());
        let before = block_on(ws.census("index.md")).unwrap();
        assert!(
            before
                .iter()
                .any(|e| matches!(e.resolution, Resolution::Broken)),
            "a.md is not there yet: {before:?}"
        );

        write(&dir, "a.md", "---\npart_of: index.md\n---\n");
        let after = block_on(ws.census("index.md")).unwrap();
        assert!(
            after
                .iter()
                .all(|e| !matches!(e.resolution, Resolution::Broken)),
            "the second census resolved against a stale listing: {after:?}"
        );
    }

    #[test]
    fn census_covers_frontmatter_edges_and_body_wikilinks() {
        let dir = tempdir("census");
        write(
            &dir,
            "index.md",
            "---\ncontents:\n- a.md\n---\nBody links [[a.md]] and [[gone.md]].\n",
        );
        write(&dir, "a.md", "---\npart_of: index.md\n---\n");
        let ws = Graph::new(StdFs, &dir, NoIndex, ReadSettings::default());
        let census = block_on(ws.census("index.md")).unwrap();

        // The frontmatter `contents` edge, resolving to the existing file.
        assert!(
            census.iter().any(|e| e.site.relation() == Some("contents")
                && matches!(&e.resolution, Resolution::Path(p) if p == &PathBuf::from("a.md"))),
            "{census:?}"
        );
        // The body wikilink to the same file — sited in the body, resolving.
        assert!(
            census.iter().any(|e| matches!(e.site, LinkSite::Body(_))
                && e.target_text == "a.md"
                && matches!(&e.resolution, Resolution::Path(_))),
            "{census:?}"
        );
        // The body wikilink to a missing file — a Broken resolution.
        assert!(
            census
                .iter()
                .any(|e| e.target_text == "gone.md" && matches!(e.resolution, Resolution::Broken)),
            "{census:?}"
        );
    }

    #[test]
    fn a_same_document_anchor_is_a_clean_resolution_not_a_broken_link() {
        let dir = tempdir("anchor");
        write(
            &dir,
            "index.md",
            "---\ncontents:\n- a.md\n---\n## Section One\n\nSee [Section One](#section-one).\n",
        );
        write(&dir, "a.md", "---\npart_of: index.md\n---\n");
        let ws = Graph::new(StdFs, &dir, NoIndex, ReadSettings::default());
        let census = block_on(ws.census("index.md")).unwrap();

        let anchor = census
            .iter()
            .find(|e| e.target_text == "#section-one")
            .expect("the anchor is still a link the census reports");
        assert_eq!(anchor.resolution, Resolution::SameDocument, "{census:?}");
        // And so it is no backlink: index.md's inbound references are a.md's
        // `part_of` and nothing else — the anchor did not make the document
        // link to itself.
        let inbound = block_on(ws.backlinks_to("index.md", "index.md")).unwrap();
        assert!(
            inbound.iter().all(|bl| bl.source != Path::new("index.md")),
            "{inbound:?}"
        );
    }

    #[test]
    fn an_alias_with_a_locator_resolves_to_the_document_the_alias_names() {
        // §4's equivalence, at the layer `check` actually reads: the locator
        // changes where in a document a reader lands, never which document is
        // found. Asking the title index for `Mosiah 1#v2` misses every time and
        // used to fall through to a path, reporting a live document as broken.
        let dir = tempdir("alias-locator");
        write(
            &dir,
            "index.md",
            "---\ncontents:\n- mosiah-1.md\n---\nSee [[Mosiah 1#v2]] and [[Mosiah 1]].\n",
        );
        write(
            &dir,
            "mosiah-1.md",
            "---\ntitle: Mosiah 1\npart_of: index.md\n---\n",
        );
        let ws = Graph::new(StdFs, &dir, NoIndex, ReadSettings::default());
        let census = block_on(ws.census("index.md")).unwrap();

        let located = census
            .iter()
            .find(|e| e.target_text == "Mosiah 1#v2")
            .expect("the located alias is in the census");
        let plain = census
            .iter()
            .find(|e| e.target_text == "Mosiah 1")
            .expect("the plain alias is in the census");
        assert_eq!(located.resolution, plain.resolution, "{census:?}");
        assert_eq!(
            located.resolution,
            Resolution::Path(PathBuf::from("mosiah-1.md")),
            "{census:?}"
        );
    }

    #[test]
    fn backlinks_invert_the_census_across_relations_and_body() {
        let dir = tempdir("backlinks");
        write(&dir, "index.md", "---\ncontents:\n- a.md\n- b.md\n---\n");
        write(&dir, "a.md", "---\npart_of: index.md\n---\n");
        write(
            &dir,
            "b.md",
            "---\npart_of: index.md\nlinks:\n- a.md\n---\nSee [[a.md]] again.\n",
        );
        let ws = Graph::new(StdFs, &dir, NoIndex, ReadSettings::default());

        // Who links to a.md? index.md (contents), b.md (links), b.md (body).
        let to_a = block_on(ws.backlinks_to("index.md", "a.md")).unwrap();
        assert_eq!(to_a.len(), 3, "{to_a:?}");
        assert!(
            to_a.iter()
                .any(|bl| bl.source == Path::new("index.md")
                    && bl.site.relation() == Some("contents")),
            "{to_a:?}"
        );
        assert!(
            to_a.iter()
                .any(|bl| bl.source == Path::new("b.md") && bl.site.relation() == Some("links")),
            "{to_a:?}"
        );
        assert!(
            to_a.iter()
                .any(|bl| bl.source == Path::new("b.md") && matches!(bl.site, LinkSite::Body(_))),
            "{to_a:?}"
        );
        // All path-form (this workspace has no registry / id links).
        assert!(to_a.iter().all(|bl| !bl.by_id), "{to_a:?}");

        // The full map keys targets by path; a.md is one of them.
        let map = block_on(ws.backlinks("index.md")).unwrap();
        assert_eq!(map[&PathBuf::from("a.md")].len(), 3);
    }
}
