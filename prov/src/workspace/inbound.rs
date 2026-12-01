//! The inverse of the link graph, kept across verbs.
//!
//! `retitle` and `rename` share one question — *which documents link here?* —
//! and the census answers it by reading every document reachable from the
//! spanning root, every call, whatever the answer turns out to be. On a
//! 2,000-document workspace that is seconds of coordinated reads for an edit
//! that writes two files, spent under whatever lock the consumer holds around
//! the verb. This module is the memo the census leaves behind: every reachable
//! document's resolved link targets, so that the next ask is a lookup.
//!
//! ## What it is not
//!
//! Not ground truth. The census is read from the documents and is always right
//! ([`Graph::census`](prov_graph::graph::Graph::census) says so); this heals
//! toward it, never the reverse, and [`backlinks`](super::Workspace::backlinks)
//! keeps reading the census rather than this. Not persisted either: the
//! `IndexStore`'s derived section (DESIGN §5) is where a stored inverse would
//! go, but a file every mutation rewrites is the contention hotspot §5 warns
//! about, and the CLI builds a fresh workspace per command. This lives on the
//! [`Workspace`] and dies with it.
//!
//! ## What invalidates it
//!
//! A memo with no end is a cache, and a cache has to be invalidated
//! ([`prov_graph::memo`]). Two writers can change what this remembers, and
//! each is handled where it is visible:
//!
//! - **prov's own writes** all land through
//!   [`apply_set`](super::Workspace::apply_set). Before a set lands, each
//!   document it rewrites is re-read *from the staged bytes* — no I/O — and
//!   its targets replaced, and the set is played over the index: a known
//!   document that moves takes its entry with it, and a new document a
//!   rewritten spanning entry reaches is taken in. An `id:` link is kept as
//!   its id and resolved when asked, so a registry write cannot stale one;
//!   every spanning id is checked to resolve where it did, or where its
//!   document moved, since one that resolves elsewhere may change what is
//!   reachable. What the set does that this cannot account for — a removal,
//!   a file it does not know moving or written outside the tree, a spanning
//!   entry taken from a document that is still there — drops the whole
//!   index, and that is the census's question to answer again. A set that
//!   fails drops it too, since forgetting is never wrong.
//!   ([`plan_inbound`](super::Workspace::plan_inbound) says each case.)
//!   Before this, every create and every move dropped it, so a page's first
//!   child in diaryx — a move, then a create — was a census every time.
//! - **Writes prov did not make** — a consumer editing through its own
//!   filesystem handle, a sync bringing another device's edits in — are found
//!   by *stat*, not by being told. The index remembers each document's
//!   modification time and length as it was read; every ask stats every
//!   document it knows (and confirms every spanning target it knew to be
//!   missing is still missing) before trusting itself. A stat is not a read:
//!   on a coordinated filesystem nothing is opened and nothing downloads, and
//!   locally two thousand of them cost milliseconds where the reads cost
//!   seconds. Any change, and the index is dropped and the census runs.
//!
//! The one write this cannot see is a rewrite that lands in the same
//! modification-time tick as the read it followed, leaving the file the same
//! length — the resolution of the tick being the backend's (nanoseconds on
//! APFS, milliseconds through diaryx's coordinated storage). What it would
//! miss is one relabel or one retarget, which `check` reports as a stale
//! label or a broken link and `fix` repairs; the change set's expectations
//! still refuse to overwrite the racing edit itself. A backend that reports
//! no modification time at all gets no index, and pays the census each time
//! as before.
//!
//! ## Why the census builds it
//!
//! The first ask still runs the census — or
//! [`warm_inbound`](super::Workspace::warm_inbound) runs it ahead of the
//! ask, for a consumer with a moment no one is waiting on — and the index is
//! derived from *that*
//! walk rather than from a walk of its own — which documents are reachable is
//! one definition (§8), and a second traversal here would be the drift
//! [`Workspace`] is written to prevent. Each reachable document's targets are
//! then resolved through [`resolve_link`](super::Workspace::resolve_link),
//! the resolver the verbs' per-document rewrites already filter on, so the
//! set of sources the index names is exactly the set those rewrites would
//! have touched; the census's own resolution is not reused because it
//! differs in ways the rewrites ignore (alias links through the title index).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use prov_graph::document::Document;
use prov_graph::error::Result;
use prov_graph::fs::ReadStorage;
use prov_graph::graph::{CensusEntry, Target};
use prov_graph::identity::Id;
use prov_graph::index::IdIndex;
use prov_graph::link::{self, IdRef, Link};
use prov_graph::memo::lock;
use prov_store::fs::Storage;
use prov_store::index::IndexStore;

use super::Workspace;
use crate::change::{ChangeSet, FileOp};
use crate::mutate::maintain::Moves;

/// Which inbound links an ask is after.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Form {
    /// Path-form links only — what a move rewrites; `id:` links are left to
    /// the registry.
    Path,
    /// Path- and id-form alike — what a retitle relabels, the label being the
    /// same human title either way.
    Any,
}

/// What a document was when it was read: enough to notice, without reading
/// it again, that it is not that any more.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    modified: SystemTime,
    len: u64,
}

/// One reachable document's links.
///
/// A path-form link is kept resolved, since where it points is a matter of
/// the document's own path and nothing else. An `id:` link is kept as the id
/// it names and resolved when asked, through the registry as it stands then:
/// so a registry write — a new document's id, a moved one's — can never leave
/// it pointing at the wrong place, and is no reason to drop the index.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct DocEdges {
    /// Where its path-form spanning entries point — the structure test: a
    /// write that changes these may change what is reachable.
    spanning: BTreeSet<PathBuf>,
    /// The ids its `id:` spanning entries name, for the same test.
    spanning_ids: BTreeSet<Id>,
    /// Every path a path-form link of it resolves to.
    paths: BTreeSet<PathBuf>,
    /// Every id an `id:` link of it names, resolved or not.
    ids: BTreeSet<Id>,
}

impl DocEdges {
    /// Count `link`, which resolved to `target`, among these edges.
    fn add(&mut self, link: &Link, target: Target, spanning: bool) {
        let id = match (&target, link.id_ref()) {
            (
                Target::Path(_) | Target::UnresolvedId(_),
                Some(IdRef::Local(id) | IdRef::Foreign { id, .. }),
            ) => Some(id),
            _ => None,
        };
        if let Some(id) = id {
            if spanning {
                self.spanning_ids.insert(id.clone());
            }
            self.ids.insert(id);
            return;
        }
        let Target::Path(target) = target else {
            return;
        };
        if spanning {
            self.spanning.insert(target.clone());
        }
        if link.is_path_target() {
            self.paths.insert(target);
        }
    }

    /// Every path these edges reach in `form`, an id resolved by `resolve`.
    fn targets<'a>(
        &'a self,
        form: Form,
        resolve: &'a impl Fn(&Id) -> Option<PathBuf>,
    ) -> impl Iterator<Item = PathBuf> + 'a {
        let ids = match form {
            Form::Path => None,
            Form::Any => Some(self.ids.iter().filter_map(resolve)),
        };
        self.paths.iter().cloned().chain(ids.into_iter().flatten())
    }
}

#[derive(Debug, Clone)]
struct IndexedDoc {
    /// `None` when the backend could not say when the document changed — an
    /// index holding one of these answers this ask and is not kept.
    stamp: Option<Stamp>,
    edges: DocEdges,
}

/// The inverse link graph of everything reachable from one root, with what
/// it would take to notice it is stale.
#[derive(Debug, Clone)]
pub(crate) struct InboundIndex {
    /// Every document the census read, keyed by normalized workspace path.
    docs: BTreeMap<PathBuf, IndexedDoc>,
    /// Spanning targets that resolved to nothing on disk when the census ran.
    /// If one appears, a subtree may have come with it — so these are checked
    /// alongside the stamps.
    absent: BTreeSet<PathBuf>,
    /// Every id a spanning entry names, and where it resolved when the index
    /// last vouched for itself. One that has come to resolve elsewhere may
    /// have changed what is reachable.
    spanning_ids: BTreeMap<Id, Option<PathBuf>>,
}

impl InboundIndex {
    /// For every document with a link in `form` to a path `moves` relocates:
    /// the source, and the moved paths it reaches. A document's reference to
    /// itself is left out — a move never maintains those.
    fn sources_of(
        &self,
        moves: &Moves,
        form: Form,
        resolve: &impl Fn(&Id) -> Option<PathBuf>,
    ) -> BTreeMap<PathBuf, BTreeSet<PathBuf>> {
        let mut out: BTreeMap<PathBuf, BTreeSet<PathBuf>> = BTreeMap::new();
        for (source, doc) in &self.docs {
            let reached: BTreeSet<PathBuf> = doc
                .edges
                .targets(form, resolve)
                .filter(|target| target != source && moves.landed(target).is_some())
                .collect();
            if !reached.is_empty() {
                out.insert(source.clone(), reached);
            }
        }
        out
    }

    /// What is absent and where each spanning id resolves, worked out again
    /// from the documents: after a census, and after a set lands.
    fn derive(&mut self, resolve: &impl Fn(&Id) -> Option<PathBuf>) {
        let mut absent = BTreeSet::new();
        let mut spanning_ids = BTreeMap::new();
        for doc in self.docs.values() {
            absent.extend(doc.edges.spanning.iter().cloned());
            for id in &doc.edges.spanning_ids {
                let at = resolve(id);
                absent.extend(at.clone());
                spanning_ids.insert(id.clone(), at);
            }
        }
        absent.retain(|path| !self.docs.contains_key(path));
        self.absent = absent;
        self.spanning_ids = spanning_ids;
    }
}

/// What [`apply_set`](Workspace::apply_set) will do to the index once the
/// set lands, decided from the staged bytes before it does.
pub(crate) enum InboundPlan {
    /// No index to keep, or nothing in the set concerns it.
    Nothing,
    /// The set's effect on what is reachable is accounted for: the documents
    /// that moved away from these paths, and every document it wrote or moved
    /// with its new edges, to install with a fresh stamp once on disk.
    Update {
        gone: Vec<PathBuf>,
        docs: Vec<(PathBuf, DocEdges)>,
    },
    /// The set may have changed what is reachable or how an id resolves.
    Drop,
}

/// The read-side half — resolving one document's links — needs no more than
/// the graph, so it sits outside the mutation bounds.
impl<FS: ReadStorage, IdP, Ix: IdIndex> Workspace<FS, IdP, Ix> {
    /// The links one document declares, resolved the way the verbs'
    /// per-document rewrites resolve them: path and id targets through
    /// [`resolve_link`](Self::resolve_link), aliases left unresolved — the
    /// population the census scans, filtered by the same resolver the rewrites
    /// filter on, images included: a payload moves — beside its sidecar, or
    /// inside a directory — and the page embedding it is then exactly a source
    /// the move must rewrite. This is the inverse the rewrites consult, so it
    /// counts what they carry.
    fn edges_of(&self, path: &Path, doc: &Document) -> DocEdges {
        let spanning = self.relations().spanning_relation();
        let meta = fig::Value::from(&doc.meta);
        let mut edges = DocEdges::default();
        for site in self.frontmatter_links(&meta) {
            let link = Link::parse(&site.raw);
            let is_spanning = site.site.relation().is_some() && site.site.relation() == spanning;
            edges.add(&link, self.resolve_link(path, &link), is_spanning);
        }
        for body in self.graph().body_links(path, doc) {
            edges.add(&body.link, self.resolve_link(path, &body.link), false);
        }
        edges
    }

    /// The stamp of the document at workspace-relative `path`, or `None` when
    /// the backend cannot say when it changed — in which case nothing about it
    /// can be remembered safely.
    async fn stamp(&self, path: &Path) -> Result<Option<Stamp>> {
        let meta = self.fs().metadata(&self.fs_path(path)).await?;
        Ok(meta.modified().ok().map(|modified| Stamp {
            modified,
            len: meta.len(),
        }))
    }

    /// Where `id` resolves now, through the registry as it stands.
    fn resolve_id(&self, id: &Id) -> Option<PathBuf> {
        self.graph()
            .index()
            .resolve(id)
            .map(|p| link::normalize(&p))
    }

    /// Whether every document the index remembers is as it was remembered,
    /// and every spanning target it found missing is still missing. Stats
    /// only; nothing is read.
    async fn still_fresh(&self, index: &InboundIndex) -> Result<bool> {
        for (path, doc) in &index.docs {
            if doc.stamp.is_none() || self.stamp(path).await.ok().flatten() != doc.stamp {
                return Ok(false);
            }
        }
        for path in &index.absent {
            if self.exists(path).await? {
                return Ok(false);
            }
        }
        Ok(index
            .spanning_ids
            .iter()
            .all(|(id, at)| self.resolve_id(id) == *at))
    }
}

impl<FS: Storage, IdP, Ix: IndexStore> Workspace<FS, IdP, Ix> {
    /// Every reachable document with a link to `target` in `form`, `target`
    /// itself excluded — the sources a retitle relabels.
    ///
    /// [`inbound_sources_of`](Self::inbound_sources_of) for one target, which
    /// is also the anchor: a retitle's subject is a document in the tree.
    pub(crate) async fn inbound_sources(
        &self,
        target: &Path,
        form: Form,
    ) -> Result<BTreeSet<PathBuf>> {
        let target = link::normalize(target);
        let by_source = self
            .inbound_sources_of(&target, &Moves::one(&target, &target), form)
            .await?;
        Ok(by_source.into_keys().collect())
    }

    /// Every reachable document with a link in `form` to a path `moves`
    /// relocates, with the moved paths it reaches — the sources a move
    /// retargets, each source's own path excluded from what it reaches.
    ///
    /// `anchor` is a document in the spanning tree the answer must cover.
    /// Answered from the index when it knows `anchor` and a stat sweep finds
    /// it fresh; otherwise from a census of the tree `anchor` sits in, whose
    /// inverse is then kept for the next ask. Either way the answer is the
    /// census's. The anchor is asked for rather than derived from the moves
    /// because a moved path need not be a document at all — a payload is
    /// reached by an image and lives in no tree — and because a directory
    /// move names no single document.
    pub(crate) async fn inbound_sources_of(
        &self,
        anchor: &Path,
        moves: &Moves,
        form: Form,
    ) -> Result<BTreeMap<PathBuf, BTreeSet<PathBuf>>> {
        let anchor = link::normalize(anchor);
        if let Some(sources) = self.inbound_from_index(&anchor, moves, form).await? {
            return Ok(sources);
        }
        let _scope = self.read_scope();
        let (_spanning, inverse) = self.spanning_pair()?;
        let root = self.spanning_root(&anchor, &inverse).await?;
        let census = self.census(&root).await?;
        let (index, stamped) = self.index_census(&root, &census).await?;
        let sources = index.sources_of(moves, form, &|id| self.resolve_id(id));
        // A backend with no modification times leaves nothing to validate
        // against, so nothing is kept: the next ask is a census again.
        *lock(&self.inbound) = stamped.then_some(index);
        Ok(sources)
    }

    /// Build the inbound index for `anchor`'s spanning tree now, so that the
    /// first retitle or move after it is answered from the index rather than
    /// paying the census itself. Does nothing when the index already covers
    /// `anchor` and a stat sweep finds it fresh.
    ///
    /// For a consumer that can spend the census off the path a person waits
    /// on — diaryx asks for it on its worker once a library has opened, so a
    /// page's first child, a move, no longer reads the whole library. It is
    /// never needed for a right answer: an ask without it runs the census.
    pub async fn warm_inbound(&self, anchor: &Path) -> Result<()> {
        let anchor = link::normalize(anchor);
        self.inbound_sources_of(&anchor, &Moves::one(&anchor, &anchor), Form::Any)
            .await
            .map(|_| ())
    }

    /// The index's answer for `moves`, if it covers `anchor`'s tree and can
    /// still vouch for itself.
    async fn inbound_from_index(
        &self,
        anchor: &Path,
        moves: &Moves,
        form: Form,
    ) -> Result<Option<BTreeMap<PathBuf, BTreeSet<PathBuf>>>> {
        // Cloned out rather than held: the sweep awaits, and no lock is ever
        // held across an await.
        let Some(index) = lock(&self.inbound).clone() else {
            return Ok(None);
        };
        if !index.docs.contains_key(anchor) {
            return Ok(None);
        }
        if !self.still_fresh(&index).await? {
            *lock(&self.inbound) = None;
            return Ok(None);
        }
        Ok(Some(
            index.sources_of(moves, form, &|id| self.resolve_id(id)),
        ))
    }

    /// The inverse of a census just taken from `root`, stamped. Reads nothing
    /// the census did not: each reachable document is loaded through the scope
    /// the caller holds, so it comes back from the memo.
    ///
    /// The second value is whether every document could be stamped; when it
    /// could not, the index is still a correct answer for this ask but must
    /// not be kept.
    async fn index_census(
        &self,
        root: &Path,
        census: &[CensusEntry],
    ) -> Result<(InboundIndex, bool)> {
        // What the walk visited: the root, and every spanning target that
        // resolved to a document. A document with no links of its own is not
        // a census source, but it is a document that could gain one.
        let spanning = self.relations().spanning_relation();
        let mut visited: BTreeSet<PathBuf> = BTreeSet::new();
        visited.insert(link::normalize(root));
        for entry in census {
            if entry.site.relation().is_some()
                && entry.site.relation() == spanning
                && let Some(target) = entry.resolution.resolved_path()
            {
                visited.insert(target.clone());
            }
        }

        let mut stamped = true;
        let mut docs = BTreeMap::new();
        for path in visited {
            // A document the walk could not read has no links to remember,
            // and a stamp that will change when it is repaired.
            let edges = match self.read(&path).await {
                Ok(read) => self.edges_of(&path, &read.doc),
                Err(_) => DocEdges::default(),
            };
            let stamp = self.stamp(&path).await.ok().flatten();
            stamped &= stamp.is_some();
            docs.insert(path, IndexedDoc { stamp, edges });
        }
        let mut index = InboundIndex {
            docs,
            absent: BTreeSet::new(),
            spanning_ids: BTreeMap::new(),
        };
        index.derive(&|id| self.resolve_id(id));
        Ok((index, stamped))
    }

    /// Decide what landing `cs` will do to the index, from the staged bytes.
    /// Called before the apply, so the decision is made against the index the
    /// set was computed over — and after the op has moved the registry in
    /// memory, so an id resolves here as it will once the set has landed.
    ///
    /// `registry` is the registry's own document when the set writes it: a
    /// write the index need not know, since it keeps ids unresolved.
    ///
    /// The set is played over the index rather than the index dropped for any
    /// change to the tree. A known document that moves takes its entry with
    /// it; a document written gets the edges its staged bytes declare; a
    /// document nothing reached before is taken in when a spanning entry the
    /// set wrote reaches it, or it was one the index knew to be absent. What
    /// it cannot account for drops the index, as before: a removal, a copy, a
    /// file moved that it does not know, a spanning entry taken away from a
    /// document still there, one added to a document it has not read, or a
    /// spanning id that has come to resolve somewhere the moves do not say.
    pub(crate) fn plan_inbound(&self, cs: &ChangeSet, registry: Option<&Path>) -> InboundPlan {
        let guard = lock(&self.inbound);
        let Some(index) = guard.as_ref() else {
            return InboundPlan::Nothing;
        };
        // Known documents moved by this set: where each went.
        let mut moved: BTreeMap<PathBuf, PathBuf> = BTreeMap::new();
        // Every document written, by where it is once the set lands.
        let mut written: BTreeMap<PathBuf, DocEdges> = BTreeMap::new();
        let known = |moved: &BTreeMap<PathBuf, PathBuf>, path: &Path| {
            (index.docs.contains_key(path) && !moved.contains_key(path))
                || moved.values().any(|to| to == path)
        };
        for op in cs.ops() {
            match op {
                FileOp::Write { path, bytes } => {
                    let path = link::normalize(path);
                    if registry == Some(path.as_path()) && !known(&moved, &path) {
                        continue;
                    }
                    let parsed = std::str::from_utf8(bytes)
                        .ok()
                        .and_then(|text| Document::parse(&path, text).ok());
                    let Some(doc) = parsed else {
                        return InboundPlan::Drop;
                    };
                    let edges = self.edges_of(&path, &doc);
                    written.insert(path, edges);
                }
                FileOp::Rename { from, to } => {
                    let (from, to) = (link::normalize(from), link::normalize(to));
                    // Only a known document, unwritten so far, moving onto
                    // ground the index does not hold: anything else is a
                    // payload, a body file, or a chain this does not follow.
                    if written.contains_key(&from)
                        || !known(&moved, &from)
                        || known(&moved, &to)
                        || index.absent.contains(&to)
                    {
                        return InboundPlan::Drop;
                    }
                    let origin = moved
                        .iter()
                        .find(|(_, at)| **at == from)
                        .map(|(origin, _)| origin.clone())
                        .unwrap_or(from);
                    moved.insert(origin, to);
                }
                // A mode bit changes no link.
                FileOp::SetExecutable { .. } => {}
                _ => return InboundPlan::Drop,
            }
        }
        if written.is_empty() && moved.is_empty() {
            return InboundPlan::Nothing;
        }
        // A document moved is written where it lands: its relative links are
        // spelled for there, and edges read for where it was would be wrong.
        if moved.values().any(|to| !written.contains_key(to)) {
            return InboundPlan::Drop;
        }
        let landed = |path: &PathBuf| moved.get(path).cloned().unwrap_or_else(|| path.clone());
        let origin_of = |path: &Path| {
            moved
                .iter()
                .find(|(_, to)| to.as_path() == path)
                .map(|(from, _)| from.clone())
                .unwrap_or_else(|| path.to_path_buf())
        };

        // Which written documents the tree reaches once the set lands, and
        // whether every spanning entry the set changed is accounted for.
        let mut joined: BTreeSet<PathBuf> = BTreeSet::new();
        for (path, edges) in &written {
            if !known(&moved, path) {
                continue;
            }
            let before = &index.docs[&origin_of(path)].edges;
            let was: BTreeSet<PathBuf> = before.spanning.iter().map(landed).collect();
            for gone in was.difference(&edges.spanning) {
                if known(&moved, gone) {
                    return InboundPlan::Drop;
                }
            }
            let added = edges.spanning.difference(&was).cloned().map(Some).chain(
                edges
                    .spanning_ids
                    .difference(&before.spanning_ids)
                    .map(|id| self.resolve_id(id)),
            );
            for target in added.flatten() {
                if known(&moved, &target) || index.absent.contains(&target) {
                    continue;
                }
                if !written.contains_key(&target) {
                    return InboundPlan::Drop;
                }
                joined.insert(target);
            }
            for id in before.spanning_ids.difference(&edges.spanning_ids) {
                if self.resolve_id(id).is_some_and(|at| known(&moved, &at)) {
                    return InboundPlan::Drop;
                }
            }
        }
        // A document that was absent and is written now is in the tree.
        joined.extend(
            written
                .keys()
                .filter(|path| !known(&moved, path) && index.absent.contains(*path))
                .cloned(),
        );
        // Every spanning id resolves where it did, or where its document went.
        for (id, at) in &index.spanning_ids {
            let now = self.resolve_id(id);
            let expected = at.as_ref().map(landed);
            if now != expected && !(at.is_none() && now.is_none()) {
                return InboundPlan::Drop;
            }
        }
        let mut docs = Vec::new();
        for (path, edges) in written {
            if known(&moved, &path) {
                docs.push((path, edges));
            } else if joined.contains(&path) {
                // A document joining the tree brings no subtree of its own
                // that this has read: one that does is a census's to find.
                if !edges.spanning.is_empty() || !edges.spanning_ids.is_empty() {
                    return InboundPlan::Drop;
                }
                docs.push((path, edges));
            } else {
                // Written, and nothing in the tree reaches it: not the
                // census's either, unless it is something this cannot see —
                // a separated document's body, a configuration.
                return InboundPlan::Drop;
            }
        }
        InboundPlan::Update {
            gone: moved.into_keys().collect(),
            docs,
        }
    }

    /// Carry out a [`plan_inbound`](Self::plan_inbound) decision now that its
    /// set has landed: move the moved documents' entries, install the written
    /// documents' edges under the stamps they now carry on disk, and work out
    /// again what is absent; or drop the index.
    pub(crate) async fn settle_inbound(&self, plan: InboundPlan) {
        let (gone, updates) = match plan {
            InboundPlan::Nothing => return,
            InboundPlan::Drop => {
                self.forget_inbound();
                return;
            }
            InboundPlan::Update { gone, docs } => (gone, docs),
        };
        let mut stamps = Vec::with_capacity(updates.len());
        for (path, edges) in updates {
            match self.stamp(&path).await.ok().flatten() {
                Some(stamp) => stamps.push((
                    path,
                    IndexedDoc {
                        stamp: Some(stamp),
                        edges,
                    },
                )),
                None => {
                    self.forget_inbound();
                    return;
                }
            }
        }
        if let Some(index) = lock(&self.inbound).as_mut() {
            for path in gone {
                index.docs.remove(&path);
            }
            for (path, doc) in stamps {
                index.docs.insert(path, doc);
            }
            index.derive(&|id| self.resolve_id(id));
        }
    }

    /// Drop the index. Never the wrong answer: the next ask is a census.
    pub(crate) fn forget_inbound(&self) {
        *lock(&self.inbound) = None;
    }
}

/// The field's starting state, for the builder and for a clone — which
/// inherits nothing remembered, exactly as it inherits an empty read memo.
pub(crate) fn empty() -> Mutex<Option<InboundIndex>> {
    Mutex::new(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs_faults::CountingFs;
    use crate::identity::Minter;
    use prov_graph::bulk::BulkReads;
    use prov_graph::exec::block_on;
    use prov_store::index::FileIndex;
    use prov_testkit::{read, scratch, write};
    use std::sync::Arc;

    /// A root with three children, `c.md` linked by its parent (a labeled
    /// `contents` entry) and by `a.md` (a labeled `links` entry); `b.md`
    /// links to nothing but its parent.
    fn tree(tag: &str) -> prov_testkit::Scratch {
        let dir = scratch("inbound", tag);
        write(
            &dir,
            "index.md",
            "---\ntitle: Root\ncontents:\n- '[A](a.md)'\n- '[B](b.md)'\n- '[C](c.md)'\n---\n",
        );
        write(
            &dir,
            "a.md",
            "---\ntitle: A\npart_of: '[Root](index.md)'\nlinks:\n- '[C](c.md)'\n---\n",
        );
        write(
            &dir,
            "b.md",
            "---\ntitle: B\npart_of: '[Root](index.md)'\n---\n",
        );
        write(
            &dir,
            "c.md",
            "---\ntitle: C\npart_of: '[Root](index.md)'\n---\n",
        );
        dir
    }

    fn ws(dir: &Path, fs: CountingFs) -> Workspace<CountingFs, Minter, FileIndex> {
        Workspace::builder(fs)
            .root(dir)
            .identity(Minter::lazy(3))
            .index(FileIndex::new(prov_graph::MetaFormat::Yaml))
            .build()
    }

    /// A backend that batches its reads is told when the census starts and
    /// when it ends — once each per census, and the end comes *before* the
    /// set lands, so a backend whose scope is a read lock over the root is
    /// never asked to write inside it.
    struct Batching {
        /// Every notice, in order, with the title `c.md` carried on disk at
        /// the moment `end` was called.
        log: std::sync::Mutex<Vec<String>>,
        dir: PathBuf,
    }

    impl BulkReads for Batching {
        fn begin(&self, root: &Path) {
            assert_eq!(
                root, self.dir,
                "the pass is announced under the graph's root"
            );
            self.log.lock().unwrap().push("begin".into());
        }
        fn end(&self) {
            let title = read(&self.dir, "c.md")
                .lines()
                .find_map(|l| l.strip_prefix("title: ").map(str::to_owned))
                .unwrap_or_default();
            self.log
                .lock()
                .unwrap()
                .push(format!("end while c.md is {title:?}"));
        }
    }

    #[test]
    fn a_census_is_announced_to_the_backend_and_closed_before_the_set_lands() {
        let dir = tree("batched-census");
        let hook = Arc::new(Batching {
            log: Default::default(),
            dir: dir.to_path_buf(),
        });
        let mut w = Workspace::builder(CountingFs::default())
            .root(&dir)
            .identity(Minter::lazy(3))
            .index(FileIndex::new(prov_graph::MetaFormat::Yaml))
            .bulk_reads(hook.clone())
            .build();

        // The first retitle censuses: one pass, closed while c.md still
        // carries its old title — the write came after.
        assert_eq!(block_on(w.retitle(Path::new("c.md"), "C two")).unwrap(), 2);
        assert_eq!(
            *hook.log.lock().unwrap(),
            vec!["begin".to_string(), "end while c.md is \"C\"".to_string()]
        );
        assert!(read(&dir, "c.md").contains("title: C two"));

        // The second is answered from the index: no pass at all.
        assert_eq!(
            block_on(w.retitle(Path::new("c.md"), "C three")).unwrap(),
            2
        );
        assert_eq!(
            hook.log.lock().unwrap().len(),
            2,
            "an indexed ask announces nothing"
        );

        // An edit behind prov's back drops the index; the next ask is one
        // more pass, again closed before anything moves.
        write(
            &dir,
            "b.md",
            "---\ntitle: B again\npart_of: '[Root](index.md)'\n---\n",
        );
        assert_eq!(block_on(w.retitle(Path::new("c.md"), "C four")).unwrap(), 2);
        assert_eq!(
            hook.log.lock().unwrap()[2..],
            [
                "begin".to_string(),
                "end while c.md is \"C three\"".to_string()
            ]
        );
    }

    /// The task's done state: a second retitle on an unchanged workspace
    /// reads no document it does not write.
    #[test]
    fn a_second_retitle_reads_only_what_it_writes() {
        let dir = tree("second-retitle");
        let fs = CountingFs::default();
        let mut w = ws(&dir, fs.clone());

        // The first retitle censuses: every document read once.
        assert_eq!(block_on(w.retitle(Path::new("c.md"), "C two")).unwrap(), 2);
        let after_first: Vec<usize> = ["index.md", "a.md", "b.md", "c.md"]
            .iter()
            .map(|p| fs.doc_reads(&dir, p))
            .collect();
        assert_eq!(after_first, vec![1, 1, 1, 1], "the first ask is a census");

        // The second writes c.md, index.md and a.md — and reads exactly those.
        assert_eq!(
            block_on(w.retitle(Path::new("c.md"), "C three")).unwrap(),
            2
        );
        assert_eq!(fs.doc_reads(&dir, "c.md"), 2, "the document retitled");
        assert_eq!(fs.doc_reads(&dir, "index.md"), 2, "a relabeled source");
        assert_eq!(fs.doc_reads(&dir, "a.md"), 2, "a relabeled source");
        assert_eq!(
            fs.doc_reads(&dir, "b.md"),
            1,
            "a document that links nowhere near c.md was read again"
        );
        assert!(read(&dir, "index.md").contains("[C three](c.md)"));
        assert!(read(&dir, "a.md").contains("[C three](c.md)"));
    }

    /// `rename` asks the same question, so a rename after a retitle finds
    /// its inbound set without a census of its own.
    #[test]
    fn rename_shares_the_index() {
        let dir = tree("rename-shares");
        let fs = CountingFs::default();
        let mut w = ws(&dir, fs.clone());

        assert_eq!(block_on(w.retitle(Path::new("c.md"), "C two")).unwrap(), 2);
        block_on(w.rename(Path::new("c.md"), Path::new("d.md"))).unwrap();
        assert_eq!(
            fs.doc_reads(&dir, "b.md"),
            1,
            "not an inbound source; not re-read"
        );
        assert!(read(&dir, "index.md").contains("[C two](/d.md)"));
        assert!(read(&dir, "a.md").contains("[C two](/d.md)"));

        // The move is played over the index, so the next ask is answered
        // from it: b.md is not read again.
        assert_eq!(block_on(w.retitle(Path::new("d.md"), "D")).unwrap(), 2);
        assert_eq!(fs.doc_reads(&dir, "b.md"), 1, "a rename kept the index");
    }

    #[test]
    fn warming_spends_the_census_before_the_first_ask() {
        let dir = tree("warm");
        let fs = CountingFs::default();
        let mut w = ws(&dir, fs.clone());

        block_on(w.warm_inbound(Path::new("index.md"))).unwrap();
        assert!(lock(&w.inbound).is_some(), "warming kept the index");
        assert_eq!(fs.doc_reads(&dir, "b.md"), 1);
        // Warm again: the index vouches for itself, and nothing is read.
        block_on(w.warm_inbound(Path::new("index.md"))).unwrap();
        assert_eq!(fs.doc_reads(&dir, "b.md"), 1, "a warm index is not rebuilt");

        // The first move after it reads no page it does not rewrite.
        block_on(w.rename(Path::new("c.md"), Path::new("d.md"))).unwrap();
        assert_eq!(fs.doc_reads(&dir, "b.md"), 1, "the move used the index");
        assert!(read(&dir, "a.md").contains("(/d.md)"));
    }

    /// A workspace whose registry is a document, and whose every new
    /// document is given an id: each create and each move writes the
    /// registry, as diaryx's do.
    fn hosted(dir: &Path, fs: CountingFs) -> Workspace<CountingFs, Minter, FileIndex> {
        let host = "registry.yaml";
        if !dir.join(host).exists() {
            write(dir, host, "title: ID registry\n");
        }
        let text = read(dir, host);
        Workspace::builder(fs)
            .root(dir)
            .identity(Minter::eager(7))
            .index(FileIndex::parse(Path::new(host), &text).unwrap())
            .build()
    }

    /// Every document's inbound sources, in both forms, as the index answers
    /// them and as a census does, which must agree.
    fn answers_as_a_census(w: &Workspace<CountingFs, Minter, FileIndex>, docs: &[&str]) {
        assert!(lock(&w.inbound).is_some(), "the index was dropped");
        for form in [Form::Path, Form::Any] {
            let indexed: Vec<_> = docs
                .iter()
                .map(|d| block_on(w.inbound_sources(Path::new(d), form)).unwrap())
                .collect();
            w.forget_inbound();
            let censused: Vec<_> = docs
                .iter()
                .map(|d| block_on(w.inbound_sources(Path::new(d), form)).unwrap())
                .collect();
            assert_eq!(indexed, censused, "{form:?}");
        }
    }

    /// What a page's first child does in diaryx — the page moved into a
    /// folder of its own, the child created inside it — and a page made on
    /// the root, each writing the registry: the index is kept through all of
    /// it, and answers as a census would.
    #[test]
    fn creates_and_moves_keep_the_index() {
        let dir = tree("creates-and-moves");
        let fs = CountingFs::default();
        let mut w = hosted(&dir, fs.clone());
        assert_eq!(block_on(w.retitle(Path::new("c.md"), "C two")).unwrap(), 2);
        let all = ["index.md", "a.md", "b.md", "c.md"];
        answers_as_a_census(&w, &all);

        block_on(w.create_with_title(Path::new("d.md"), Path::new("index.md"), "D")).unwrap();
        assert!(read(&dir, "registry.yaml").contains("d.md"));
        answers_as_a_census(&w, &["index.md", "a.md", "c.md", "d.md"]);

        let reads = fs.doc_reads(&dir, "b.md");
        block_on(w.rename(Path::new("a.md"), Path::new("a/a.md"))).unwrap();
        block_on(w.create_with_title(Path::new("a/e.md"), Path::new("a/a.md"), "E")).unwrap();
        assert!(lock(&w.inbound).is_some(), "a move and a create kept it");
        assert_eq!(fs.doc_reads(&dir, "b.md"), reads, "no census ran");
        answers_as_a_census(&w, &["index.md", "a/a.md", "a/e.md", "c.md", "d.md"]);
    }

    /// A document its parent lists by `id:` moves, and the registry follows
    /// it: the id now resolves where the document went, which the index
    /// accounts for rather than dropping itself.
    #[test]
    fn a_child_listed_by_id_moves_and_the_index_follows() {
        let dir = tree("by-id");
        let fs = CountingFs::default();
        let mut w = hosted(&dir, fs.clone());
        block_on(w.create_with_title(Path::new("d.md"), Path::new("index.md"), "D")).unwrap();
        let id = w.index().id_for_path(Path::new("d.md")).unwrap();
        let root = read(&dir, "index.md");
        let by_id = root.replace("(/d.md)", &format!("(id:{})", id.0));
        assert_ne!(root, by_id, "{root}");
        block_on(w.save_document("index.md", &by_id, None)).unwrap();
        assert_eq!(block_on(w.retitle(Path::new("c.md"), "C two")).unwrap(), 2);
        answers_as_a_census(&w, &["index.md", "c.md", "d.md"]);

        block_on(w.rename(Path::new("d.md"), Path::new("d/d.md"))).unwrap();
        assert!(read(&dir, "index.md").contains(&format!("id:{}", id.0)));
        answers_as_a_census(&w, &["index.md", "c.md", "d/d.md"]);
    }

    /// A move the index cannot follow — a file it does not know — still
    /// drops it, and the next ask is a census.
    #[test]
    fn a_file_the_index_does_not_know_moving_drops_it() {
        let dir = tree("unknown-move");
        write(&dir, "loose.md", "---\ntitle: Loose\n---\n");
        let fs = CountingFs::default();
        let mut w = hosted(&dir, fs.clone());
        assert_eq!(block_on(w.retitle(Path::new("c.md"), "C two")).unwrap(), 2);
        block_on(w.rename(Path::new("loose.md"), Path::new("elsewhere.md"))).unwrap();
        assert!(lock(&w.inbound).is_none());
    }

    /// A write prov did not make is noticed by stat: a document edited behind
    /// prov's back to link at the target is relabeled all the same.
    #[test]
    fn an_out_of_band_edit_is_seen() {
        let dir = tree("out-of-band");
        let fs = CountingFs::default();
        let mut w = ws(&dir, fs.clone());
        assert_eq!(block_on(w.retitle(Path::new("c.md"), "C two")).unwrap(), 2);

        // Not through the workspace: b.md gains a labeled link to c.md.
        write(
            &dir,
            "b.md",
            "---\ntitle: B\npart_of: '[Root](index.md)'\nlinks:\n- '[C](c.md)'\n---\n",
        );
        assert_eq!(
            block_on(w.retitle(Path::new("c.md"), "C three")).unwrap(),
            3,
            "the edit behind prov's back was not seen"
        );
        assert!(read(&dir, "b.md").contains("[C three](c.md)"));
    }

    /// A child the parent already lists but which does not exist yet is
    /// watched too: when it appears — out of band — its subtree is censused.
    #[test]
    fn a_missing_child_appearing_is_seen() {
        let dir = scratch("inbound", "absent-child");
        write(
            &dir,
            "index.md",
            "---\ntitle: Root\ncontents:\n- '[C](c.md)'\n- '[Late](late.md)'\n---\n",
        );
        write(
            &dir,
            "c.md",
            "---\ntitle: C\npart_of: '[Root](index.md)'\n---\n",
        );
        let fs = CountingFs::default();
        let mut w = ws(&dir, fs.clone());
        assert_eq!(block_on(w.retitle(Path::new("c.md"), "C two")).unwrap(), 1);

        write(
            &dir,
            "late.md",
            "---\ntitle: Late\npart_of: '[Root](index.md)'\nlinks:\n- '[C](c.md)'\n---\n",
        );
        assert_eq!(
            block_on(w.retitle(Path::new("c.md"), "C three")).unwrap(),
            2,
            "a spanning child that came into being was not censused"
        );
        assert!(read(&dir, "late.md").contains("[C three](c.md)"));
    }

    /// A structural change through prov — a new child — drops the index, and
    /// the next ask censuses it in; a content save through prov updates the
    /// saved document's edges in place.
    #[test]
    fn writes_through_prov_are_seen() {
        let dir = tree("create");
        let fs = CountingFs::default();
        let mut w = ws(&dir, fs.clone());
        assert_eq!(block_on(w.retitle(Path::new("c.md"), "C two")).unwrap(), 2);

        block_on(w.create_with_title(Path::new("d.md"), Path::new("index.md"), "D")).unwrap();
        assert_eq!(
            block_on(w.retitle(Path::new("c.md"), "C three")).unwrap(),
            2,
            "the new child links nowhere yet"
        );

        // A save through prov of a document the index knows: its edges are
        // replaced in place, without a census.
        let text = read(&dir, "d.md");
        let linked = text.replacen("title: D\n", "title: D\nlinks:\n- '[C](c.md)'\n", 1);
        assert_ne!(linked, text);
        block_on(w.save_document("d.md", &linked, None)).unwrap();
        let before = fs.doc_reads(&dir, "b.md");
        assert_eq!(
            block_on(w.retitle(Path::new("c.md"), "C four")).unwrap(),
            3,
            "a link saved through prov was not seen"
        );
        assert_eq!(fs.doc_reads(&dir, "b.md"), before, "a save is not a census");
        assert!(read(&dir, "d.md").contains("[C four](c.md)"));
    }
}
