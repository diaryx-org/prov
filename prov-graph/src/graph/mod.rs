//! Plain text → walkable graph — the crate's read core.
//!
//! Underneath everything else sits the **census**
//! ([`census`](Graph::census)): one traversal that
//! yields every forward link reachable from a root — frontmatter relation
//! edges *and* body `[[…]]` wikilinks alike — each tagged with where it is
//! written ([`LinkSite`]) and how it resolves ([`Resolution`]), plus the
//! [`StructuralFact`]s the same pass raises from traversal state (a document
//! that would not load, a broken single-parent invariant, and so on). Because
//! it is read straight from the documents, the census is *ground truth*:
//! `prov`'s `validate`'s findings, the
//! [`backlinks`](Graph::backlinks) map, and
//! reachability ([`reachable_files`](Graph::reachable_files),
//! [`reachable_documents`](Graph::reachable_documents))
//! are all views over it, and any stored index heals *toward* the census,
//! never the reverse.
//!
//! Alongside it sits [`tree`]'s materialized [`Node`] walk — the same edges,
//! but a spanning-only DFS that renders a `contents`/`part_of` outline rather
//! than a flat link census. See `tree`'s module doc for why it stays a
//! second walker instead of a view over the census.
//!
//! This is the plain-text-workspace promise (crate root docs) made concrete:
//! follow the links declared in a document's own metadata and body, and the
//! structure unfolds without a side channel — no cache to trust instead of the
//! documents themselves. `validate`'s findings and `mutate`'s inbound-rename
//! maintenance are both built on what is censused here; nothing above this
//! module re-derives an edge from anywhere but a document's own bytes.
//!
//! Housed here: the read primitive ([`load`]) every pass shares, link
//! resolution ([`resolve`], [`Target`]) built on top of it, the census types
//! with the spanning-tree walker that fills them in, and the [`tree`] walker.
//! They stay `impl`ed on [`Graph`] rather
//! than a graph type of its own, but they no longer *require* it: every
//! function here is bounded on [`ReadStorage`](crate::fs::ReadStorage) and
//! [`IdIndex`](crate::index::IdIndex) — the read halves of the two ports — and
//! on nothing else. That is a compiler-checked statement, not a convention: the
//! read core cannot write a byte or change a registration, because the traits
//! it is generic over have no method that could.
//!
//! Those two splits exist for a consumer that does not exist yet: a language
//! server, a renderer, a browser viewer — anything that must traverse a
//! workspace without the authority to change it, and without linking the
//! machinery that would. Narrowing the bounds is the step that proves such a
//! consumer is *possible*; extracting a `prov-graph` crate is the step that
//! makes it *cheap*, and follows from here as a file move rather than a
//! redesign.
//!
//! `graph` is also the crate's sole *surface* onto
//! [`ReadStorage`](crate::fs::ReadStorage): every other module reaches the
//! filesystem for reads through a `Workspace` method housed here rather than
//! calling `self.fs()` directly. Most of that surface is [`load`] — clamped
//! against root escape and served from the read-scope memo — but a handful of
//! call sites (existence checks, a directory listing, a raw byte read for
//! something that is not a document) never wanted the clamp or the memo; those
//! go through [`probe`]'s raw primitives instead.
//!
//! **What this module does not depend on.** `graph` imports the mechanism
//! layers below it — [`crate::document`], [`crate::link`], [`crate::title`],
//! [`crate::identity`], and the generic [`crate::index::IdIndex`] — but
//! never a *policy* module (`crate::config`, `crate::validate`,
//! `crate::about`). The census walk raises [`StructuralFact`]s rather than
//! `prov`'s `Finding`s for exactly this reason: `Finding`
//! is `validate`'s vocabulary, and a walker that constructed one directly
//! would pull that policy layer's whole enum (and its config-, fixity-, and
//! vocabulary-flavored variants) down into the read core. `validate::check`
//! derives each `Finding` from a `StructuralFact` or a [`CensusEntry`]'s
//! [`Resolution`] one for one — the walk already knows exactly what
//! happened; `validate` only names it.
//! [`resolve_link_with`](Graph::resolve_link_with)'s
//! only reach beyond a bare path/id resolver is [`crate::title::TitleIndex`], which
//! is itself a derived cache with no policy of its own (DESIGN §5) — the same
//! dependency [`census`] already carries. That is a stable seam, not a design
//! gap the coupling papers over, so no `Resolve` trait was introduced here: it
//! would exist only to abstract a single already-generic parameter
//! (`Ix: IdIndex`) and a self-contained cache type, and would cost a layer
//! of indirection for no dependency this module does not already own.
//!
//! [`crate::peer`] is not that trait arriving late. It abstracts a dependency
//! this module genuinely does not have — a map from a workspace *name* to a
//! location, which only a host holds — and nothing here consumes it: no method
//! below takes a resolver and [`Graph`] grows no third parameter for one.
//! Following a foreign reference is a step a caller takes after resolution
//! returns [`Target::Foreign`], so a traversal that never follows one is
//! unchanged by the port existing.

pub mod album;
pub mod census;
pub mod load;
pub mod manifest;
pub mod parking;
pub(crate) mod prepare;
pub mod probe;
pub mod resolve;
pub mod scan;
pub mod shadow;
pub mod tree;

pub use census::{
    Backlink, CensusEntry, FrontmatterLink, LinkSite, Resolution, StructuralFact, inbound,
    inbound_node, invert,
};
pub use census::{Walk, reachable_set};
pub use parking::{ParkedStore, Parking, StorePointer};
pub use resolve::Target;
pub use shadow::{ShadowProbe, sidecar_candidates};
pub use tree::{Node, NodeKind, TreeOptions};

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::bulk::{BulkReads, Hook};
use crate::field::{Address, FieldPath};
use crate::identity::IdStorage;
use crate::memo::{ReadMemo, ReadScope};
use crate::relation::RelationSet;

/// The settings a *read* of a workspace depends on — the whole of what
/// traversal needs to be told about the workspace it is traversing.
///
/// Three fields out of the ten a full workspace is configured with, and the cut
/// is not arbitrary: these are the only ones that change what a link *resolves
/// to*. [`relations`](Self::relations) says which metadata fields are edges at
/// all; [`workspace_id`](Self::workspace_id) is what lets a foreign
/// `id:<ws>/<id>` reference be recognized as pointing back here rather than
/// away; [`id_storage`](Self::id_storage) says whether a document's own
/// frontmatter is a place an id can be found. The other seven — link style,
/// reference style, embed format and style, fixity, history — govern how prov
/// *writes*, and a reader that never writes has no use for any of them.
/// [`parking`](Self::parking) is the same kind of setting: it decides which
/// documents a `[[name]]` can resolve to, by keeping a store's interior out
/// of the title index.
#[derive(Debug, Clone)]
pub struct ReadSettings {
    /// The relation vocabulary: which metadata fields are links, and which one
    /// (if any) is the spanning relation the tree walk follows.
    pub relations: RelationSet,
    /// The path-valued fields — each a `fields` declaration of `type: ref`,
    /// naming a path into the metadata (`sources[].resource`) whose every
    /// value is a link. Read beside the relations at every site that reads
    /// them: censused, resolved, checked, rewritten on a move. Never
    /// spanning, and with no inverse — a link that sits beside other facts
    /// about itself, where a relation is a link that stands alone.
    pub references: Vec<FieldPath>,
    /// What this workspace calls itself — the qualifier a cross-workspace
    /// reference names it by. Empty means anonymous, so no `id:<ws>/<id>`
    /// reference can ever be recognized as pointing back here.
    pub workspace_id: String,
    /// Where a document's stable id is persisted, and so where resolution may
    /// look for one.
    pub id_storage: IdStorage,
    /// The directories no walk indexes titles inside — a declared
    /// `out_of_scope` store, a retired store's interior. Every walk applies
    /// it, including the ones a caller reaches through the bare graph, so a
    /// view or an export sees the same workspace the workspace's own walks
    /// do. Empty by default. See [`parking`].
    pub parking: Parking,
}

impl Default for ReadSettings {
    fn default() -> Self {
        Self {
            relations: RelationSet::diaryx(),
            references: Vec::new(),
            workspace_id: String::new(),
            id_storage: IdStorage::default(),
            parking: Parking::default(),
        }
    }
}

/// A readable workspace: a root, a filesystem to read it through, an id index
/// to resolve `id:` references against, and the [`ReadSettings`] that say how
/// its links are spelled.
///
/// This is the whole of what traversal needs, and — because `FS` is only ever
/// bounded by [`ReadStorage`](crate::fs::ReadStorage) and `Ix` by
/// [`IdIndex`](crate::index::IdIndex) — the whole of what it *can* do. There is
/// no method here that changes a byte on disk or a registration in the index,
/// and no way to add one without changing a trait bound in this crate.
///
/// `prov`'s `Workspace` owns one of these and forwards every read to it, adding
/// the identity policy, the change/journal machinery, and the config layer on
/// top. A consumer that only needs to *see* the workspace — a language server,
/// a renderer, a viewer — can hold a `Graph` directly and link none of that.
#[derive(Debug)]
pub struct Graph<FS, Ix> {
    fs: FS,
    root: PathBuf,
    index: Ix,
    settings: ReadSettings,
    /// What the current operation has already read — empty unless a
    /// [`read_scope`](Graph::read_scope) is open. See [`crate::memo`].
    ///
    /// Interior mutability because the passes that benefit take `&self`: a
    /// census is a read-only operation, and making it `&mut` to let it remember
    /// what it read would be the tail wagging the dog.
    memo: Arc<Mutex<ReadMemo>>,
    /// Who to tell when a whole-tree read starts and ends — see
    /// [`crate::bulk`]. `None` for a backend priced by the byte, which is
    /// every backend that has no use for the notice.
    bulk: Option<Hook>,
}

impl<FS, Ix> Graph<FS, Ix> {
    /// A graph over `fs`, rooted at `root`, resolving ids through `index`.
    pub fn new(fs: FS, root: impl Into<PathBuf>, index: Ix, settings: ReadSettings) -> Self {
        Self {
            fs,
            root: root.into(),
            index,
            settings,
            memo: Arc::new(Mutex::new(ReadMemo::default())),
            bulk: None,
        }
    }

    /// Tell this graph who to notify when a whole-tree read starts and ends
    /// — see [`crate::bulk`]. A backend priced per call installs itself here
    /// to pay once per pass instead of once per document.
    pub fn with_bulk_reads(mut self, hook: Arc<dyn BulkReads>) -> Self {
        self.set_bulk_reads(hook);
        self
    }

    /// [`with_bulk_reads`](Self::with_bulk_reads) for a graph already built.
    pub fn set_bulk_reads(&mut self, hook: Arc<dyn BulkReads>) {
        self.bulk = Some(Hook::new(hook));
    }

    /// The hook [`with_bulk_reads`](Self::with_bulk_reads) installed, if any
    /// — for a consumer that rebuilds a graph and wants the new one told
    /// what the old one was.
    pub fn bulk_reads(&self) -> Option<Arc<dyn BulkReads>> {
        self.bulk.as_ref().map(Hook::get)
    }

    /// Announce a whole-tree read to the hook, if there is one, for as long
    /// as the returned guard lives. Called by the walk and nothing else; see
    /// [`crate::bulk`] for why that is the one place.
    pub(crate) fn bulk_pass(&self) -> Option<crate::bulk::Pass<'_>> {
        self.bulk
            .as_ref()
            .map(|hook| crate::bulk::Pass::open(hook.as_dyn(), &self.root))
    }

    /// The underlying filesystem.
    pub fn fs(&self) -> &FS {
        &self.fs
    }

    /// The workspace root every path here is relative to.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The absolute path of a workspace-relative one — `root` joined to `rel`.
    ///
    /// The two path forms are deliberately kept apart: everything this crate
    /// returns ([`Node::path`], [`Target::Path`], a [`CensusEntry`]'s source) is
    /// workspace-relative and root-independent, so a graph can be re-rooted to a
    /// different directory without touching a single stored path. `fs_path` is
    /// the one place that independence is given up, for the caller that actually
    /// needs to open the file.
    pub fn fs_path(&self, rel: impl AsRef<Path>) -> PathBuf {
        self.root.join(rel)
    }

    /// The id index `id:` references resolve through.
    pub fn index(&self) -> &Ix {
        &self.index
    }

    /// The id index, mutably — for an owner that also writes to it.
    pub fn index_mut(&mut self) -> &mut Ix {
        &mut self.index
    }

    /// The settings this graph reads by.
    pub fn settings(&self) -> &ReadSettings {
        &self.settings
    }

    /// The relation vocabulary — which metadata fields are links.
    pub fn relations(&self) -> &RelationSet {
        &self.settings.relations
    }

    /// The path-valued fields — which metadata *paths* are links, beside the
    /// relations. See [`ReadSettings::references`].
    pub fn references(&self) -> &[FieldPath] {
        &self.settings.references
    }

    /// Every frontmatter link site in `meta`, with the concrete address it is
    /// written at and the target as written: each relation entry, then each
    /// value of each path-valued field. The one enumeration the census, the
    /// inbound index and every rewriter share, so that a field declared a
    /// link is a link to all of them or to none.
    pub fn frontmatter_links(&self, meta: &fig::Value) -> Vec<FrontmatterLink> {
        frontmatter_links_in(&self.settings, meta)
    }

    /// What this workspace calls itself; empty means anonymous.
    pub fn workspace_id(&self) -> &str {
        &self.settings.workspace_id
    }

    /// Where a document's stable id is persisted.
    pub fn id_storage(&self) -> IdStorage {
        self.settings.id_storage
    }

    /// Open a read scope: within it, a document read twice is parsed once. See
    /// [`crate::memo`].
    pub fn read_scope(&self) -> ReadScope {
        ReadScope::open(&self.memo)
    }

    /// The memo itself, locked — for an owner that must forget what it wrote.
    pub fn memo_lock(&self) -> std::sync::MutexGuard<'_, ReadMemo> {
        crate::memo::lock(&self.memo)
    }

    pub(crate) fn memo_hit(&self, path: &Path) -> Option<Arc<crate::document::Loaded>> {
        crate::memo::lock(&self.memo).get(path)
    }

    pub(crate) fn memo_remember(&self, path: &Path, read: Arc<crate::document::Loaded>) -> bool {
        crate::memo::lock(&self.memo).remember(path, read)
    }

    pub(crate) fn memo_head(&self, path: &Path) -> Option<Arc<crate::memo::Head>> {
        crate::memo::lock(&self.memo).head(path)
    }

    pub(crate) fn memo_remember_head(&self, path: &Path, head: Arc<crate::memo::Head>) {
        crate::memo::lock(&self.memo).remember_head(path, head);
    }

    #[cfg(all(feature = "parallel", not(target_family = "wasm")))]
    pub(crate) fn memo_holds_head(&self, path: &Path) -> bool {
        crate::memo::lock(&self.memo).holds_head(path)
    }

    #[cfg(all(feature = "parallel", not(target_family = "wasm")))]
    pub(crate) fn memo_heads_spent(&self) -> bool {
        crate::memo::lock(&self.memo).heads_spent()
    }

    /// Remember the heads a [`prefetch_heads`](Self::prefetch_heads) read,
    /// under one lock.
    #[cfg(all(feature = "parallel", not(target_family = "wasm")))]
    pub(crate) fn memo_remember_heads(&self, read: Vec<(PathBuf, Arc<crate::memo::Head>)>) {
        let mut memo = crate::memo::lock(&self.memo);
        for (path, head) in read {
            memo.remember_head(&path, head);
        }
    }

    #[cfg(all(feature = "parallel", not(target_family = "wasm")))]
    pub(crate) fn memo_holds(&self, path: &Path) -> bool {
        crate::memo::lock(&self.memo).holds(path)
    }

    #[cfg(all(feature = "parallel", not(target_family = "wasm")))]
    pub(crate) fn memo_spent(&self) -> bool {
        crate::memo::lock(&self.memo).spent()
    }

    #[cfg(all(feature = "parallel", not(target_family = "wasm")))]
    pub(crate) fn memo_in_scope(&self) -> bool {
        crate::memo::lock(&self.memo).in_scope()
    }

    pub(crate) fn memo_links(
        &self,
        path: &Path,
        body: &str,
    ) -> Option<Arc<[crate::link::BodyLink]>> {
        crate::memo::lock(&self.memo).links(path, body)
    }

    pub(crate) fn memo_remember_links(
        &self,
        path: &Path,
        body: &str,
        links: Arc<[crate::link::BodyLink]>,
    ) {
        crate::memo::lock(&self.memo).remember_links(path, body, links);
    }

    pub(crate) fn memo_prepared(
        &self,
        path: &Path,
        read: &Arc<crate::document::Loaded>,
    ) -> Option<Arc<prepare::Prepared>> {
        crate::memo::lock(&self.memo).prepared(path, read)
    }

    pub(crate) fn memo_remember_prepared(
        &self,
        path: &Path,
        read: &Arc<crate::document::Loaded>,
        prepared: Arc<prepare::Prepared>,
    ) {
        crate::memo::lock(&self.memo).remember_prepared(path, read, prepared);
    }

    /// Remember what a [`prefetch`](Self::prefetch) read, under one lock.
    #[cfg(all(feature = "parallel", not(target_family = "wasm")))]
    pub(crate) fn memo_remember_all(&self, read: Vec<load::Prefetched>) {
        let mut memo = crate::memo::lock(&self.memo);
        for (path, read, links, prepared, _) in read {
            if memo.holds(&path) {
                continue;
            }
            if !memo.remember(&path, Arc::clone(&read)) {
                // Read, and no room for it: its metadata is kept, so a
                // reader of that alone does not read it again.
                if let Ok(crate::document::Loaded { text, doc }) = Arc::try_unwrap(read) {
                    memo.remember_head(&path, Arc::new(crate::memo::Head::of(&text, doc)));
                }
                continue;
            }
            if let Some(links) = links {
                memo.remember_links(&path, &read.doc.body, links);
            }
            if let Some(prepared) = prepared {
                memo.remember_prepared(&path, &read, prepared);
            }
        }
    }

    /// The indexed listing of the workspace-relative directory `path`, if this
    /// operation has already read it.
    pub(crate) fn memo_dir(&self, path: &Path) -> Option<Arc<crate::memo::DirNames>> {
        crate::memo::lock(&self.memo).dir(path)
    }

    /// What a walk from `start` leaving out `parked` reached, if this
    /// operation has made it.
    pub(crate) fn memo_reached(
        &self,
        start: &Path,
        parked: &[PathBuf],
    ) -> Option<Arc<std::collections::BTreeSet<PathBuf>>> {
        crate::memo::lock(&self.memo).reached(start, parked)
    }

    /// Remember what a walk reached, until this operation writes.
    pub(crate) fn memo_remember_reached(
        &self,
        start: &Path,
        parked: &[PathBuf],
        reached: Arc<std::collections::BTreeSet<PathBuf>>,
    ) {
        crate::memo::lock(&self.memo).remember_reached(start, parked, reached);
    }

    /// Remember a directory read for the rest of the operation.
    pub(crate) fn memo_remember_dir(&self, path: &Path, names: Arc<crate::memo::DirNames>) {
        crate::memo::lock(&self.memo).remember_dir(path, names);
    }
}

impl<FS: Clone, Ix: Clone> Clone for Graph<FS, Ix> {
    fn clone(&self) -> Self {
        Self {
            fs: self.fs.clone(),
            root: self.root.clone(),
            index: self.index.clone(),
            settings: self.settings.clone(),
            memo: Arc::new(Mutex::new(ReadMemo::default())),
            bulk: self.bulk.clone(),
        }
    }
}

/// [`Graph::frontmatter_links`] under `settings`, for a caller that holds the
/// settings but not the graph: the prefetch's workers, preparing a document's
/// links beside its parse.
pub(crate) fn frontmatter_links_in(
    settings: &ReadSettings,
    meta: &fig::Value,
) -> Vec<FrontmatterLink> {
    let mut out = Vec::new();
    for edge in settings.relations.edges(meta) {
        let mut address = Address::key(&edge.relation);
        if let Some(i) = edge.index {
            address = address.item(i);
        }
        out.push(FrontmatterLink {
            site: LinkSite::Relation {
                field: edge.relation,
                index: edge.index,
            },
            address,
            raw: edge.target,
        });
    }
    // An album's `picks_from` is a link whether or not the workspace declares
    // it, as a node's `manifest` pointer is a path whether or not anything
    // says so: it is prov's own key, and an album whose source moved without
    // it being rewritten would pick from nothing.
    let picks_from = FieldPath::parse(crate::album::PICKS_FROM_KEY);
    let builtin = (!settings.references.contains(&picks_from)).then_some(&picks_from);
    for path in settings.references.iter().chain(builtin) {
        for (address, raw) in crate::field::strings_at(meta, path) {
            out.push(FrontmatterLink {
                site: LinkSite::Field {
                    path: address.to_string(),
                },
                address,
                raw,
            });
        }
    }
    out
}
