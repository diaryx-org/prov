//! Flat scans — the passes that read the tree as a *directory*, not as a graph.
//!
//! Three of the four things resolution needs cannot themselves be found by
//! following links, because they are what makes following links possible. The
//! [`TitleIndex`] is the clearest case: nominal references (`[[My File]]`)
//! resolve through it, and a nominal reference may itself be *spanning*
//! (`contents: alias`), so building the index by walking the tree would need the
//! index to walk the tree. It is a flat filesystem scan for exactly that reason
//! — a derived cache (DESIGN §5), rebuilt on demand and never persisted.
//!
//! [`scan_ids`](Graph::scan_ids) and [`content_documents`](Graph::content_documents)
//! are the same shape: enumerate what is on disk, decide nothing about it.
//! [`direct_child_files`](Graph::direct_child_files) is the bounded variant the
//! census uses — the directories the graph already reaches, and no others, so a
//! vendored subtree or a nested workspace is never swept in (DESIGN §8).

use std::collections::BTreeSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;

use super::{Graph, ShadowProbe, Target};
use crate::content::ContentFormat;
use crate::document::{is_opaque_payload, whole_file_format};
use crate::error::Result;
use crate::fs::ReadStorage;
use crate::index::IdIndex;
use crate::link::{self, Link};
use crate::title::{self, TitleIndex};

fn is_content(path: &Path) -> bool {
    ContentFormat::from_extension(path).is_some()
}

fn is_any_document(path: &Path) -> bool {
    is_content(path) || whole_file_format(path).is_some()
}

impl<FS: ReadStorage, Ix: IdIndex> Graph<FS, Ix> {
    /// Build the workspace's [`TitleIndex`] by scanning every document under the
    /// root and registering it under its `title` and its file stem. This is a
    /// **derived cache** (DESIGN §5): rebuilt on demand, never persisted. It is
    /// what makes nominal (`[[My File]]`) references resolvable — a flat
    /// filesystem scan, deliberately independent of link resolution so that
    /// alias links can themselves be *spanning* (`contents: alias`) without a
    /// chicken-and-egg between "walk the tree" and "resolve the walk's links."
    ///
    /// The graph's declared [`Parking::dirs`](super::Parking::dirs) are not
    /// descended into. Its store pointers are not followed: with no start
    /// document there is no root to read them from, so a caller that knows
    /// the root asks [`title_index_scoped`](Self::title_index_scoped).
    pub async fn title_index(&self) -> Result<TitleIndex> {
        let mut index = TitleIndex::new();
        let parked = self.with_declared(&[]);
        self.scan_titles(PathBuf::new(), &parked, &mut index)
            .await?;
        Ok(index)
    }

    /// The title index bounded to the directories the workspace reaches from
    /// `start` (DESIGN §8) — the reachability-scoped counterpart to
    /// [`title_index`](Self::title_index). Only documents in a directory some
    /// link path/id-reaches are indexed, so a `[[alias]]` resolves within the
    /// workspace without scanning `target/`, a vendored tree, or a nested
    /// workspace at the repo root.
    ///
    /// Falls back to the full [`title_index`](Self::title_index) when the
    /// **spanning** relation is addressed by alias: descending the tree then needs
    /// every title up front, so the scan cannot be bounded (the chicken-and-egg
    /// the flat scan was written to avoid). An overlay alias to an *orphan* (a doc
    /// no path/id link reaches) likewise falls outside the scope and reads as
    /// broken — which it effectively is.
    /// `parked` names the directories whose *interiors* are prov's own
    /// bookkeeping — a history store's events and blobs, the recycle bin's items.
    /// They are reached like anything else (the root points at each store's index
    /// document) but a title found inside one is not a place a reader can go, so
    /// indexing it would let `[[Some Note]]` resolve to a deleted copy or an old
    /// version — silently, since neither is anywhere the reader can see. The
    /// caller supplies them because *which* directories those are is a question
    /// about prov's storage layout, and this crate has no opinion about it.
    ///
    /// The graph's declared [`Parking::dirs`](super::Parking::dirs) are parked
    /// as well as `parked`.
    pub async fn title_index_scoped(&self, start: &Path, parked: &[PathBuf]) -> Result<TitleIndex> {
        let parked = self.with_declared(parked);
        let parked = parked.as_slice();
        let (dirs, needs_full) = self.title_scope(start, parked).await?;
        if needs_full {
            // The unbounded fallback still owes the same exclusion: falling back
            // is about not being able to *bound* the scan, not about suddenly
            // being willing to name prov's bookkeeping.
            let mut index = TitleIndex::new();
            self.scan_titles(PathBuf::new(), parked, &mut index).await?;
            return Ok(index);
        }
        let mut index = TitleIndex::new();
        let files = self.direct_child_files(&dirs).await?;
        let probe = ShadowProbe::over(files.iter());
        // A reached directory a verbatim manifest claims (something linked one
        // of its files) holds no titles of the workspace's. Its node sits in
        // the parent directory, which is reached too whenever the node is, so
        // the listing already in hand is the probe.
        let listed: BTreeSet<&PathBuf> = files.iter().collect();
        let mut verbatim: Vec<&PathBuf> = Vec::new();
        for dir in &dirs {
            if dir.as_os_str().is_empty() {
                continue;
            }
            for candidate in crate::manifest::manifest_node_candidates(dir) {
                if listed.contains(&candidate)
                    && let Ok(Some((manifest_doc, manifest))) = self.manifest_of(&candidate).await
                    && manifest.verbatim
                    && manifest.covered_root(&manifest_doc) == *dir
                {
                    verbatim.push(dir);
                }
            }
        }
        for rel in &files {
            if verbatim.iter().any(|dir| rel.starts_with(dir)) {
                continue;
            }
            if !is_document_path(rel) || self.is_shadowed_payload(rel, &probe).await {
                continue;
            }
            if let Some(stem) = rel.file_stem().and_then(|s| s.to_str()) {
                index.insert(stem, rel.clone());
            }
            if let Ok(head) = self.head(rel).await
                && let Some(title) = head.meta().get("title").and_then(crate::title::title_text)
            {
                index.insert(&title, rel.clone());
            }
        }
        Ok(index)
    }

    /// Whether the workspace-relative directory `rel_dir`, whose listing is
    /// `entries`, is the root of a workspace nested inside this one.
    ///
    /// It is when it holds a workspace node and a root document
    /// ([`crate::node::holds_workspace`]) — a node alone, as a preset
    /// directory has, is configuration to be applied, not a workspace. The
    /// root itself never is, and neither is a top-level `config` or `.config`
    /// directory, since those are where this workspace keeps its own node.
    ///
    /// Every flat scan here stops at one: a nested workspace names its own
    /// documents, titles them in its own terms and keeps its own registry, so
    /// an id or title found inside it is not this workspace's. The census
    /// needed nothing new — the edge into a nested workspace is a foreign
    /// reference, which it already never descends.
    pub async fn nests_workspace(&self, rel_dir: &Path, entries: &[crate::fs::DirEntry]) -> bool {
        if rel_dir.as_os_str().is_empty() {
            return false;
        }
        if rel_dir.parent() == Some(Path::new(""))
            && crate::node::NODE_DIRS[1..]
                .iter()
                .any(|dir| rel_dir == Path::new(dir))
        {
            return false;
        }
        crate::node::holds_workspace(self.fs(), &self.root().join(rel_dir), entries).await
    }

    /// Every workspace nested inside this one, by the workspace-relative
    /// directory that is its root, in path order.
    ///
    /// A walk of the folder that stops at each one it finds — so a workspace
    /// nested inside a nested one is the inner workspace's to report — and
    /// skips hidden directories and the graph's parked ones, as the scans
    /// beside it do.
    pub async fn nested_workspaces(&self) -> Result<Vec<PathBuf>> {
        let parked = self.with_declared(&[]);
        let mut found = Vec::new();
        self.scan_nested(PathBuf::new(), &parked, &mut found)
            .await?;
        found.sort();
        Ok(found)
    }

    fn scan_nested<'a>(
        &'a self,
        rel_dir: PathBuf,
        parked: &'a [PathBuf],
        found: &'a mut Vec<PathBuf>,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + 'a>> {
        Box::pin(async move {
            if parked.iter().any(|p| rel_dir.starts_with(p)) {
                return Ok(());
            }
            let Ok(listing) = self.listing_shared(&rel_dir).await else {
                return Ok(());
            };
            let entries = listing.entries();
            if self.nests_workspace(&rel_dir, entries).await {
                found.push(rel_dir);
                return Ok(());
            }
            for entry in entries {
                let Some(name) = entry
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(str::to_owned)
                else {
                    continue;
                };
                if name.starts_with('.') || !entry.file_type().is_dir() {
                    continue;
                }
                let rel = if rel_dir.as_os_str().is_empty() {
                    PathBuf::from(&name)
                } else {
                    rel_dir.join(&name)
                };
                self.scan_nested(rel, parked, found).await?;
            }
            Ok(())
        })
    }

    /// The directories the workspace occupies, reached from `start` by following
    /// path/id links — spanning links drive descent, and every relation's (and
    /// body wikilink's) path/id target contributes its directory, so an alias can
    /// resolve to anything the tree links. The scope
    /// [`title_index_scoped`](Self::title_index_scoped) indexes.
    ///
    /// The returned flag is `true` when a **spanning** link is alias-shaped: it
    /// cannot be followed without the title index, so the scope would be
    /// incomplete and the caller must scan in full instead. That answer is
    /// final the moment it is reached, and the only caller throws `dirs` away
    /// when it comes back set — so the walk **stops there** rather than
    /// finishing a traversal whose result is already known to be discarded.
    /// The abandoned half is not cheap: every remaining document would be read
    /// and its prose body parsed (`scan_body_links`) purely to contribute
    /// directories to a set nobody reads.
    async fn title_scope(
        &self,
        start: &Path,
        parked: &[PathBuf],
    ) -> Result<(BTreeSet<PathBuf>, bool)> {
        let spanning = self.relations().spanning_relation().map(str::to_owned);
        let dir_of = |p: &Path| p.parent().unwrap_or(Path::new("")).to_path_buf();
        let is_parked = |dir: &Path| parked.iter().any(|p| dir.starts_with(p));
        let mut dirs: BTreeSet<PathBuf> = BTreeSet::new();
        let mut visited: crate::hash::FastSet<std::ffi::OsString> = Default::default();
        let mut queue = vec![link::normalize(start)];
        // Past the memo's budget, the documents read ahead of the loop, as
        // the census walk reads them.
        let mut ahead = super::load::Ahead::default();
        while let Some(path) = queue.pop() {
            if !visited.insert(path.as_os_str().to_owned()) {
                continue;
            }
            let dir = dir_of(&path);
            if is_parked(&dir) {
                continue;
            }
            dirs.insert(dir);
            self.read_ahead(&path, &queue, &visited, &mut ahead);
            let (read, prepared) = match ahead.remove(path.as_os_str()) {
                Some(found) => found,
                None => match self.read(&path).await {
                    Ok(read) => {
                        let prepared = self.prepared(&path, &read);
                        (read, prepared)
                    }
                    Err(_) => continue,
                },
            };
            let doc = &read.doc;
            let meta = fig::Value::from(&doc.meta);
            for edge in self.relations().edges(&meta) {
                let link = Link::parse(&edge.target);
                let is_spanning = Some(edge.relation.as_str()) == spanning.as_deref();
                if link.is_external() {
                    continue;
                }
                if title::is_alias_shaped(&link.target) {
                    // Can't resolve without the index; a spanning alias defeats
                    // bounding, and nothing later can un-defeat it.
                    if is_spanning {
                        return Ok((BTreeSet::new(), true));
                    }
                    continue;
                }
                if let Target::Path(target) = self.resolve_link(&path, &link) {
                    let dir = dir_of(&target);
                    if is_parked(&dir) {
                        continue;
                    }
                    dirs.insert(dir);
                    if is_spanning {
                        queue.push(target);
                    }
                }
            }
            for body_link in &prepared.body {
                // An image names a payload, and a payload's directory is not
                // one a document occupies: the census reports the image, but
                // a folder of pictures holds no title to index.
                if body_link.site.image {
                    continue;
                }
                let link = &body_link.link;
                if link.is_external() || title::is_alias_shaped(&link.target) {
                    continue;
                }
                if let Target::Path(target) = self.resolve_link(&path, link) {
                    let dir = dir_of(&target);
                    if !is_parked(&dir) {
                        dirs.insert(dir);
                    }
                }
            }
        }
        // Reaching here means no spanning link was alias-shaped — every early
        // return above is the only way `true` comes back.
        Ok((dirs, false))
    }

    /// Scan every document under the root for a self-stored `id` frontmatter
    /// field, returning the `(id, path)` pairs — the rebuildable id→path map for
    /// the frontmatter-only identity storage mode ([`IdStorage::FrontmatterOnly`]).
    /// Like [`title_index`](Self::title_index) this is a flat filesystem scan,
    /// deliberately independent of link resolution (so it can bootstrap the very
    /// index that id links resolve through, with no chicken-and-egg).
    ///
    /// A directory holding a workspace node of its own is another workspace
    /// ([`nests_workspace`](Self::nests_workspace)): its ids are its own
    /// registry's, so the scan does not go in.
    ///
    /// [`IdStorage::FrontmatterOnly`]: crate::identity::IdStorage::FrontmatterOnly
    pub async fn scan_ids(&self) -> Result<Vec<(crate::identity::Id, PathBuf)>> {
        let mut ids = Vec::new();
        self.scan_ids_dir(PathBuf::new(), &mut ids).await?;
        Ok(ids)
    }

    /// Every content document (Markdown/Djot/HTML) under the root, as sorted
    /// workspace-relative paths — the on-disk population the orphan check diffs
    /// against what the spanning tree reaches (DESIGN §8). Restricted to prose
    /// by extension: a whole-file metadata document may be a content node (an
    /// attachment sidecar) or machinery (a config or registry document), and
    /// telling them apart takes a read, so those are
    /// [`all_documents`](Self::all_documents)' to list. A flat
    /// filesystem scan (hidden entries skipped), independent of link
    /// resolution, like the title/id scans beside it.
    pub async fn content_documents(&self) -> Result<Vec<PathBuf>> {
        let mut docs = Vec::new();
        self.scan_content_dir(PathBuf::new(), is_content, &mut docs)
            .await?;
        docs.sort();
        Ok(docs)
    }

    /// Every document under the root, prose and whole-file metadata (`.yaml`,
    /// `.json`, …) alike, sorted — [`content_documents`](Self::content_documents)
    /// widened, in one walk rather than two. Only the names: which whole-file
    /// documents are content nodes (an attachment sidecar) and which are
    /// machinery (a config, the registry, a vocabulary, a manifest store) takes
    /// a read, and the caller decides which ones are worth it.
    pub async fn all_documents(&self) -> Result<Vec<PathBuf>> {
        let mut docs = Vec::new();
        self.scan_content_dir(PathBuf::new(), is_any_document, &mut docs)
            .await?;
        docs.sort();
        Ok(docs)
    }

    /// The workspace-relative direct-child files of each directory in `dirs`
    /// (non-recursive), skipping hidden entries and unreadable directories.
    ///
    /// The bounded-scan primitive behind reachability-scoped discovery (DESIGN
    /// §8): it opens only the directories it is handed and never descends into
    /// subdirectories, so an *unreached* directory — a vendored tree, a nested
    /// prov workspace — is neither read nor reported. Callers filter the
    /// result for the file kind they care about (content documents for the orphan
    /// check, opaque payloads for `attach --all`).
    pub async fn direct_child_files(&self, dirs: &BTreeSet<PathBuf>) -> Result<Vec<PathBuf>> {
        let mut files = Vec::new();
        for dir in dirs {
            let Ok(listing) = self.listing_shared(dir).await else {
                continue;
            };
            let entries = listing.entries();
            for entry in entries {
                let Some(name) = entry
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(str::to_owned)
                else {
                    continue;
                };
                if name.starts_with('.') || !entry.file_type().is_file() {
                    continue;
                }
                files.push(if dir.as_os_str().is_empty() {
                    PathBuf::from(&name)
                } else {
                    dir.join(&name)
                });
            }
        }
        Ok(files)
    }

    /// The directories the reachable set `reachable` occupies — each reached
    /// document's own directory (the workspace root's directory always among
    /// them, since the root document is reachable). The scope
    /// [`direct_child_files`](Self::direct_child_files) is bounded to: a directory
    /// is "known" precisely when a linked document lives directly in it.
    pub fn reached_dirs(reachable: &BTreeSet<PathBuf>) -> BTreeSet<PathBuf> {
        reachable
            .iter()
            .map(|p| p.parent().unwrap_or(Path::new("")).to_path_buf())
            .collect()
    }

    /// Recursively collect the file paths under `rel_dir` that `keep` admits.
    /// Same walk as [`scan_ids_dir`](Self::scan_ids_dir); unreadable/hidden
    /// entries are skipped.
    fn scan_content_dir<'a>(
        &'a self,
        rel_dir: PathBuf,
        keep: fn(&Path) -> bool,
        docs: &'a mut Vec<PathBuf>,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + 'a>> {
        Box::pin(async move {
            let Ok(listing) = self.listing_shared(&rel_dir).await else {
                return Ok(());
            };
            let entries = listing.entries();
            if self.nests_workspace(&rel_dir, entries).await {
                return Ok(());
            }
            for entry in entries {
                let Some(name) = entry
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(str::to_owned)
                else {
                    continue;
                };
                if name.starts_with('.') {
                    continue;
                }
                let rel = if rel_dir.as_os_str().is_empty() {
                    PathBuf::from(&name)
                } else {
                    rel_dir.join(&name)
                };
                if entry.file_type().is_dir() {
                    self.scan_content_dir(rel, keep, docs).await?;
                } else if entry.file_type().is_file() && keep(&rel) {
                    docs.push(rel);
                }
            }
            Ok(())
        })
    }

    /// Recursively collect self-stored `id` fields under `rel_dir`. Same walk as
    /// [`scan_titles`](Self::scan_titles); unreadable/hidden entries are skipped.
    fn scan_ids_dir<'a>(
        &'a self,
        rel_dir: PathBuf,
        ids: &'a mut Vec<(crate::identity::Id, PathBuf)>,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + 'a>> {
        Box::pin(async move {
            let Ok(listing) = self.listing_shared(&rel_dir).await else {
                return Ok(());
            };
            let entries = listing.entries();
            if self.nests_workspace(&rel_dir, entries).await {
                return Ok(());
            }
            let probe = shadow_probe(&rel_dir, entries);
            let siblings = file_names(entries);
            for entry in entries {
                let Some(name) = entry
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(str::to_owned)
                else {
                    continue;
                };
                if name.starts_with('.') {
                    continue;
                }
                let rel = if rel_dir.as_os_str().is_empty() {
                    PathBuf::from(&name)
                } else {
                    rel_dir.join(&name)
                };
                if entry.file_type().is_dir() {
                    // A verbatim manifest claims the documents under it: an
                    // `id` in one is part of the artifact, not a registration.
                    if !self.is_verbatim_root(&rel, &siblings).await {
                        self.scan_ids_dir(rel, ids).await?;
                    }
                } else if entry.file_type().is_file()
                    && is_document_path(&rel)
                    // An `id:` inside a shadowed payload is an example, not a
                    // claim on the registry (see `attach_opaque`).
                    && !self.is_shadowed_payload(&rel, &probe).await
                    && let Ok(read) = self.read(&rel).await
                {
                    let meta = fig::Value::from(&read.doc.meta);
                    if let Some(id) = meta.get("id").and_then(fig::Value::as_str)
                        && !id.trim().is_empty()
                    {
                        ids.push((crate::identity::Id(id.trim().to_string()), rel));
                    }
                }
            }
            Ok(())
        })
    }

    /// Recursively index the documents under the workspace-relative `rel_dir`,
    /// never descending into a directory under `parked`. Unreadable directories
    /// and files are skipped (a title index is a best-effort cache, not a
    /// validation pass); hidden entries (`.`-prefixed) are ignored.
    ///
    /// `parked` is [`parked_dirs`](Self::parked_dirs) — prov's byte-parking
    /// stores. Excluded by *not descending* rather than by filtering afterwards,
    /// so a workspace with a thousand history events does not read a thousand
    /// event documents in order to throw their titles away.
    fn scan_titles<'a>(
        &'a self,
        rel_dir: PathBuf,
        parked: &'a [PathBuf],
        index: &'a mut TitleIndex,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + 'a>> {
        Box::pin(async move {
            if parked.iter().any(|p| rel_dir.starts_with(p)) {
                return Ok(());
            }
            let Ok(listing) = self.listing_shared(&rel_dir).await else {
                return Ok(());
            };
            let entries = listing.entries();
            if self.nests_workspace(&rel_dir, entries).await {
                return Ok(());
            }
            let probe = shadow_probe(&rel_dir, entries);
            let siblings = file_names(entries);
            for entry in entries {
                let Some(name) = entry
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(str::to_owned)
                else {
                    continue;
                };
                if name.starts_with('.') {
                    continue;
                }
                let rel = if rel_dir.as_os_str().is_empty() {
                    PathBuf::from(&name)
                } else {
                    rel_dir.join(&name)
                };
                if entry.file_type().is_dir() {
                    // A verbatim manifest's documents are part of its
                    // artifact, and their titles must not answer `[[alias]]`.
                    if !self.is_verbatim_root(&rel, &siblings).await {
                        self.scan_titles(rel, parked, index).await?;
                    }
                } else if entry.file_type().is_file()
                    && is_document_path(&rel)
                    // A shadowed payload is bytes prov agreed not to read: its
                    // title is a specimen's, and must not answer `[[alias]]`.
                    && !self.is_shadowed_payload(&rel, &probe).await
                {
                    // Always index by stem (name-based resolution, Obsidian-style)…
                    if let Some(stem) = rel.file_stem().and_then(|s| s.to_str()) {
                        index.insert(stem, rel.clone());
                    }
                    // …and by the declared `title` when the document parses.
                    if let Ok(read) = self.read(&rel).await
                        && let Some(title) = read
                            .doc
                            .meta
                            .get("title")
                            .and_then(crate::title::title_text)
                    {
                        index.insert(&title, rel.clone());
                    }
                }
            }
            Ok(())
        })
    }
}

/// Whether `path` names a document the title scan should read — one whose
/// extension is a recognized body format (Markdown/Djot/HTML) or a whole-file
/// metadata format (YAML/JSON/…). Non-document files (images, binaries) are
/// skipped so the scan neither reads nor mis-indexes them.
fn is_document_path(path: &Path) -> bool {
    !is_opaque_payload(path)
}

/// The names of the visible files among a directory's `entries` — the listing
/// [`is_verbatim_root`](Graph::is_verbatim_root) probes a child directory's
/// node against.
fn file_names(entries: &[crate::fs::DirEntry]) -> std::collections::BTreeSet<String> {
    entries
        .iter()
        .filter(|e| e.file_type().is_file())
        .filter_map(|e| e.file_name().and_then(|n| n.to_str()).map(str::to_owned))
        .filter(|name| !name.starts_with('.'))
        .collect()
}

/// The shadow probe over the *files* among a directory's `entries`
/// ([`is_shadowed_payload`](Graph::is_shadowed_payload)). Hidden entries are
/// skipped, matching the scans that build this.
fn shadow_probe(rel_dir: &Path, entries: &[crate::fs::DirEntry]) -> ShadowProbe {
    let files: Vec<PathBuf> = entries
        .iter()
        .filter(|e| e.file_type().is_file())
        .filter_map(|e| e.file_name().and_then(|n| n.to_str()).map(str::to_owned))
        .filter(|name| !name.starts_with('.'))
        .map(|name| {
            if rel_dir.as_os_str().is_empty() {
                PathBuf::from(name)
            } else {
                rel_dir.join(name)
            }
        })
        .collect();
    ShadowProbe::over(files.iter())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use crate::exec::block_on;
    use crate::fs::StdFs;
    use crate::graph::{Graph, ReadSettings};
    use crate::index::NoIndex;

    use prov_testkit::write;

    /// A library holding a book somebody else wrote, as a workspace of its
    /// own: its node, root and chapter, each with an id and a title.
    fn library() -> prov_testkit::Scratch {
        let dir = prov_testkit::scratch("scan", "nested");
        write(&dir, "prov.yaml", "workspace_id: library\n");
        write(&dir, "config/notes.md", "---\nid: kept\ntitle: Kept\n---\n");
        write(&dir, "index.md", "---\nid: home\ntitle: Home\n---\n");
        write(
            &dir,
            "journal/today.md",
            "---\nid: today\ntitle: Faith\n---\n",
        );
        write(
            &dir,
            "shelf/book/prov.yaml",
            "workspace_id: book\nroot: README.md\n",
        );
        write(
            &dir,
            "shelf/book/README.md",
            "---\nid: home\ntitle: The Book\n---\n",
        );
        write(
            &dir,
            "shelf/book/one.md",
            "---\nid: ch1\ntitle: Faith\n---\n",
        );
        write(&dir, "other/config/prov.yaml", "workspace_id: other\n");
        write(
            &dir,
            "other/index.md",
            "---\nid: other\ntitle: Other\n---\n",
        );
        // A preset: a node and a store beside it, laid out like a root, but
        // no root document — configuration to apply, not a workspace.
        write(&dir, "presets/tasks/prov.yaml", "views: {}\n");
        write(
            &dir,
            "presets/tasks/notes.md",
            "---\nid: preset-note\ntitle: Preset note\npart_of: '[Home](/index.md)'\n---\n",
        );
        dir
    }

    #[test]
    fn the_flat_scans_stop_at_a_nested_workspace() {
        let dir = library();
        let graph = Graph::new(StdFs, &dir, NoIndex, ReadSettings::default());

        assert_eq!(
            block_on(graph.nested_workspaces()).unwrap(),
            [PathBuf::from("other"), PathBuf::from("shelf/book")]
        );

        let mut ids: Vec<_> = block_on(graph.scan_ids())
            .unwrap()
            .into_iter()
            .map(|(id, path)| (id.0, path))
            .collect();
        ids.sort();
        assert_eq!(
            ids,
            [
                ("home".to_owned(), PathBuf::from("index.md")),
                ("kept".to_owned(), PathBuf::from("config/notes.md")),
                (
                    "preset-note".to_owned(),
                    PathBuf::from("presets/tasks/notes.md")
                ),
                ("today".to_owned(), PathBuf::from("journal/today.md")),
            ],
            "the book's `home` would have collided with the library's, \
             and the preset's note is the library's own"
        );

        let titles = block_on(graph.title_index()).unwrap();
        assert_eq!(
            titles.resolve("Faith"),
            crate::title::TitleMatch::Unique(PathBuf::from("journal/today.md")),
            "a search of the library is not a search of the book"
        );

        let docs = block_on(graph.content_documents()).unwrap();
        assert!(
            docs.iter().all(|doc| !doc.starts_with("shelf/book")),
            "{docs:?}"
        );
        assert!(docs.iter().all(|doc| !doc.starts_with("other")), "{docs:?}");
    }
}
