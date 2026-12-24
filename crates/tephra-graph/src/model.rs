//! The frozen public shapes `UnitGraph` returns (G4/GP5): node
//! metadata, edges, and the `UnitGraph` struct itself plus its
//! query-side methods. Mutation (`upsert_unit`/`remove_unit`/
//! `build_from_cache`/`apply_change_notification`) lives in
//! `crate::ingest`; target resolution lives in `crate::resolver`.
//! Split this way so the shape PR-6's RPC handler re-exposes
//! unmodified (GP5) is defined in exactly one place, not scattered
//! across the mutation and resolution logic that fills it in.

use std::collections::{HashMap, HashSet};

use serde::Serialize;

use crate::names::GithubNames;
use crate::resolver::{basename_of, normalize_key, strip_markdown_extension};

/// One `^id` occurrence in a unit: the ID (without the caret) and the
/// first line of the block that carries it (1-based). A unit that
/// repeats an ID has one `BlockFact` per occurrence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockFact {
    pub id: String,
    pub line: i64,
}

/// One unit's identity and derived metadata, keyed by its federated
/// `@source:path` id. This is the exact shape [`crate::ResolveResult`]
/// and [`crate::Edge`] embed, and the one GP5 freezes for PR-6's RPC
/// handler to return unmodified.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UnitMetadata {
    /// The federated identifier, `"@<source>:<rel_path>"`.
    pub id: String,
    pub source: String,
    /// The unit's path exactly as stored in `tephra-cache`'s
    /// `units.rel_path` — no case-folding, no Unicode normalization,
    /// so a non-ASCII or space-containing path round-trips byte for
    /// byte. (Resolution internally normalizes a *copy* of this for
    /// matching purposes, R6 — the stored value itself is untouched.)
    pub rel_path: String,
    pub frontmatter_json: Option<String>,
    pub tags: Vec<String>,
    /// The unit's block IDs in file order, one entry per occurrence
    /// (a repeated ID repeats here). The occurrences' lines are
    /// [`UnitGraph::block_occurrences`].
    pub blocks: Vec<String>,
    /// Whether this unit's owning source is currently marked offline
    /// (E2/P4): a cached-but-possibly-stale unit is still returned,
    /// never dropped, with this flag set instead.
    pub offline: bool,
}

/// What a wikilink/markdown-link edge's `to_raw` resolved to.
///
/// Serialized externally-tagged with `rename_all = "snake_case"`
/// (`{"resolved":"@source:path"}` or the plain string "dangling") —
/// the frozen GP5 wire shape; see `tests/integration/gp5_contract.rs`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EdgeTarget {
    /// Resolved to exactly one unit, named by its federated id.
    Resolved(String),
    /// Unresolved: zero matches, an ambiguous tie, an unknown
    /// `@source` prefix, or (for a markdown link) an absolute URL.
    /// Represented once as a dangling edge rather than dropped (one
    /// of the "deleted/renamed unit ... surfaces as a dangling link"
    /// and "unknown @source prefix never panics or silently drops"
    /// edge cases) — [`EdgeTarget`] deliberately does not distinguish
    /// *why* an edge is dangling; [`crate::UnitGraph::resolve_link`]
    /// is the API that reports the specific reason, for a caller that
    /// is resolving one link directly rather than reading it back off
    /// an already-built edge.
    Dangling,
}

/// One forward/backward link in the graph, derived from a single
/// `tephra-cache` `links` row.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Edge {
    pub from: String,
    pub to: EdgeTarget,
    /// The link's raw text exactly as parsed (`WikiLink::raw` or
    /// `MarkdownLink::target`), kept so a caller can show *why* an
    /// edge is dangling or ambiguous without re-deriving it.
    pub to_raw: String,
    /// `tephra_parser::LINK_KIND_WIKILINK` or `LINK_KIND_MARKDOWN`.
    pub kind: String,
    /// `true` if either endpoint belongs to a currently-offline
    /// source (E2/P4): the edge is still returned, annotated, rather
    /// than dropped or erroring.
    pub offline: bool,
    /// 1-based line of the link in `from`'s file: what a backlink
    /// reports. `None` for a link in a document (a docx, pptx or PDF
    /// has pages, not lines) and for a link read from a cache written
    /// before lines were stored.
    pub line: Option<i64>,
}

/// One outgoing link of a unit as held internally: its raw text, its
/// kind and the line it is on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LinkFact {
    pub to_raw: String,
    pub kind: String,
    pub line: Option<i64>,
}

/// One unit's facts as held internally: everything [`UnitMetadata`]
/// needs, plus its own outgoing links in raw (unresolved) form —
/// resolution happens lazily, on [`UnitGraph::rebuild_edges`], not at
/// insert time, so a later unit's insertion can retroactively resolve
/// an earlier dangling edge that targeted it.
#[derive(Debug, Clone)]
pub(crate) struct NodeFacts {
    pub source: String,
    pub rel_path: String,
    pub frontmatter_json: Option<String>,
    pub tags: Vec<String>,
    pub blocks: Vec<BlockFact>,
    /// One entry per outgoing link this unit's content contains.
    pub links: Vec<LinkFact>,
}

/// The federated id of a unit: `"@<source>:<rel_path>"`, matching the
/// `[[@source:path]]` wikilink prefix syntax users type (minus the
/// brackets) — see the Plan N `UnitGraph` noun definition.
pub(crate) fn federated_id(source: &str, rel_path: &str) -> String {
    format!("@{source}:{rel_path}")
}

/// Splits a federated id (`"@<source>:<rel_path>"`) back into its two
/// parts, or `None` if `id` isn't in that shape at all. Used by
/// [`UnitGraph::get_backlinks`] to recover the `(source, rel_path)`
/// a *stale* id (one with no current node, e.g. the pre-rename path
/// in GP7's scenario) still names, so a dangling-edge lookup can be
/// scoped to the right source without requiring the node to exist.
pub(crate) fn parse_federated_id(id: &str) -> Option<(&str, &str)> {
    id.strip_prefix('@')?.split_once(':')
}

/// Splits a block id (`"@<source>:<rel_path>#^<block-id>"`) into the
/// unit id and the block ID without its caret. `None` when `id` has no
/// `#^` suffix, or the part after it is not a block ID (ASCII letters,
/// digits and hyphens): such an id is looked up as a unit id, exactly
/// as before block backlinks existed.
pub(crate) fn split_block_id(id: &str) -> Option<(&str, &str)> {
    let (unit, block) = id.rsplit_once("#^")?;
    is_block_id(block).then_some((unit, block))
}

/// Whether `s` is a block ID the way every parser reads one (G12):
/// one or more ASCII letters, digits or hyphens.
pub(crate) fn is_block_id(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// Whether `s` is a Tephra-format block ID (G13): exactly 6 characters
/// `[a-z0-9]`. Only such an ID is searched for in other files when it
/// is missing from the file a link names; any other ID is typed by a
/// person and, once missing, is dangling.
pub(crate) fn is_tephra_block_id(s: &str) -> bool {
    s.len() == 6
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

/// The in-memory federated link graph (G4): nodes keyed by federated
/// `@source:path` id, edges derived from each node's own outgoing
/// links and resolved against the *current* node set every time the
/// graph's content changes (see [`UnitGraph::rebuild_edges`]).
///
/// Everything here is plain owned data — no database handle, no
/// filesystem path, no RPC/transport type anywhere in this struct or
/// its methods (F3): building and updating a `UnitGraph` from
/// `tephra-cache` rows is `crate::ingest`'s job, called by a caller
/// that already has a `tephra_cache::Cache` open.
pub struct UnitGraph {
    pub(crate) nodes: HashMap<String, NodeFacts>,
    /// Every source name this graph knows about, including one with
    /// zero parsed units — kept distinct from "any source name that
    /// happens to appear on a node" so a freshly registered, still-
    /// empty source is never mistaken for an unknown `@source` prefix
    /// (the specific edge case this graph must tell apart).
    pub(crate) known_sources: HashSet<String>,
    pub(crate) offline_sources: HashSet<String>,
    /// Sources whose `name (2)` units are duplicates of `name` (E9).
    pub(crate) duplicate_suffix_sources: HashSet<String>,
    /// Source name -> set of federated ids belonging to it, kept in
    /// sync with `nodes` on every insert/remove.
    pub(crate) by_source: HashMap<String, HashSet<String>>,
    /// Source name -> normalized full stem (NFC, extension stripped)
    /// -> ids sharing that exact stem (at most one in practice, since
    /// `rel_path` is unique per source, but kept as a `Vec` for
    /// robustness). The O(1)-average candidate lookup
    /// [`crate::resolver::resolve_in_scope`] uses for a `/`-containing
    /// target, instead of scanning every unit in the source (R3) —
    /// the root cause of the pre-fix quadratic incremental-update
    /// cost.
    pub(crate) stem_index: HashMap<String, HashMap<String, Vec<String>>>,
    /// Source name -> normalized basename (the final path component
    /// of the stem) -> ids sharing that basename, possibly several
    /// (E4's ambiguous-tie case). The O(1)-average candidate lookup
    /// for a bare (no `/`) target.
    pub(crate) basename_index: HashMap<String, HashMap<String, Vec<String>>>,
    /// The edge store. A slot is `None` once its edge has been
    /// superseded (R13): every incremental update
    /// ([`crate::ingest::UnitGraph::recompute_scoped`]) frees and
    /// reuses slots in place — via [`UnitGraph::free_slots`] — rather
    /// than cloning and re-collecting the whole `Vec` on every edit,
    /// so one edit's cost scales with how many edges it actually
    /// touches, not with the total number of edges in the graph.
    pub(crate) edges: Vec<Option<Edge>>,
    /// Slots in `edges` that are currently `None` and available for
    /// reuse by the next inserted edge, so the `Vec` doesn't grow
    /// without bound as edges are superseded and replaced over time.
    pub(crate) free_slots: Vec<usize>,
    /// Federated id -> indices into `edges` whose `from` is that id.
    pub(crate) forward_index: HashMap<String, Vec<usize>>,
    /// Federated id -> indices into `edges` whose `to` resolved to
    /// that id. Kept as a real index (not a linear scan over `edges`)
    /// so [`UnitGraph::get_backlinks`] stays bounded-time even for a
    /// single unit with well over 1,000 incoming edges.
    pub(crate) backward_index: HashMap<String, Vec<usize>>,
    /// `(scope_source, normalized_target_key)` -> indices into
    /// `edges` of *every* edge (resolved or dangling) whose own
    /// computed match key equals that pair (see
    /// [`crate::resolver::edge_target_scope_key`]) — the key *every*
    /// edge, resolved or not, would be looked up under if a unit
    /// existed at that path/name. Covering resolved edges too (not
    /// only dangling ones, R10) is what lets an insert or removal
    /// re-check an edge that was already resolved to a *different*
    /// candidate, not just one that was already dangling — e.g. a
    /// shorter same-named file landing at the root must pull an edge
    /// away from a longer already-resolved candidate, and removing
    /// one half of a tie must let the edge resolve to the remaining
    /// candidate rather than only ever flipping to dangling. Lets
    /// three things stay bounded-time rather than rescanning every
    /// edge in the graph:
    /// - a unit inserted or renamed into place can find every edge
    ///   (dangling *or* already resolved elsewhere) that might now
    ///   resolve differently (R3/R10's scoped incremental update);
    /// - a unit's removal can find every edge that might now need to
    ///   re-resolve to a different candidate, or fall back to
    ///   dangling, rather than being hard-set to dangling regardless
    ///   of whether another candidate exists (R10);
    /// - [`UnitGraph::get_backlinks`], queried with a *stale* id (one
    ///   with no current node — GP7's renamed-note scenario), can
    ///   still surface every still-dangling edge that intends to
    ///   target that path/name even though it no longer resolves
    ///   (R4) — filtered to just the dangling ones at query time,
    ///   since a *live* id's own backlinks must never include an
    ///   edge that didn't actually resolve to it (R11).
    pub(crate) match_index: HashMap<(String, String), Vec<usize>>,
    /// Parallel to `edges`: the `match_index` key each slot was
    /// inserted under (or `None`), captured once at insert time
    /// rather than recomputed from `edge.from`'s node at removal time
    /// (R17). `crate::ingest::remove_edge` must prune `match_index`
    /// using the *same* key the edge was indexed under — but by the
    /// time a removed unit's own authored edges are superseded,
    /// `nodes` no longer has an entry for `edge.from` to recompute
    /// that key from, so recomputing it at removal time silently
    /// skips the prune and leaves a stale slot number sitting in
    /// `match_index` forever (until a later `insert_edge` reuses the
    /// slot via `free_slots` and a completely unrelated edge starts
    /// answering lookups under the old key). Storing the key
    /// alongside the slot sidesteps the need to recompute it from
    /// state that might already be gone.
    pub(crate) edge_keys: Vec<Option<(String, String)>>,
    /// Source name -> Tephra-format block ID (G13: exactly 6 chars
    /// `[a-z0-9]`) -> ids of the units of that source that carry it.
    /// What a *moved* ID is looked up in, so finding the one other
    /// file that has an ID never scans every unit of the source. A
    /// typed ID (`^summary`) is never moved, so it is not indexed.
    pub(crate) block_index: HashMap<String, HashMap<String, Vec<String>>>,
    /// Block ID -> indices into `edges` of every edge whose link
    /// anchor is `^<id>`, wherever it currently resolves. Lets
    /// [`UnitGraph::get_backlinks`] for a block find the links to it
    /// (including ones written to its old file) without a scan of
    /// every edge in the graph.
    pub(crate) anchor_index: HashMap<String, Vec<usize>>,
    /// The names units have besides their own path: read by
    /// [`UnitGraph::build_from_cache`], and empty in any other graph.
    pub(crate) names: GithubNames,
}

impl Default for UnitGraph {
    fn default() -> Self {
        Self::new()
    }
}

impl UnitGraph {
    /// An empty graph: zero registered sources, zero units, zero
    /// edges. Every query verb below returns an empty (never `null`,
    /// never an error) result against it.
    pub fn new() -> Self {
        UnitGraph {
            nodes: HashMap::new(),
            known_sources: HashSet::new(),
            offline_sources: HashSet::new(),
            by_source: HashMap::new(),
            duplicate_suffix_sources: HashSet::new(),
            stem_index: HashMap::new(),
            basename_index: HashMap::new(),
            edges: Vec::new(),
            free_slots: Vec::new(),
            forward_index: HashMap::new(),
            backward_index: HashMap::new(),
            match_index: HashMap::new(),
            edge_keys: Vec::new(),
            block_index: HashMap::new(),
            anchor_index: HashMap::new(),
            names: GithubNames::default(),
        }
    }

    /// Registers `source` as known to this graph even with zero
    /// parsed units yet — so a query against it degrades to "no
    /// matches" rather than "unknown source" (the "freshly registered
    /// source with zero parsed units" edge case). Idempotent.
    pub fn register_source(&mut self, source: &str) {
        self.known_sources.insert(source.to_string());
        self.by_source.entry(source.to_string()).or_default();
        self.stem_index.entry(source.to_string()).or_default();
        self.basename_index.entry(source.to_string()).or_default();
    }

    /// Marks `source` as one whose units `name (2)`, `name (3)`... are
    /// duplicates of `name` (a Google Drive folder, E9): a link to the plain
    /// name is then ambiguous between them, and a link to `name (2)` reaches
    /// only that one. Call it before the source's units are added.
    pub fn set_duplicate_suffix_source(&mut self, source: &str) {
        self.register_source(source);
        self.duplicate_suffix_sources.insert(source.to_string());
    }

    /// Marks `source` offline/online (E2/P4) and recomputes every
    /// edge's `offline` annotation accordingly. Does not drop or
    /// otherwise touch the source's cached nodes/edges either way, and
    /// — since toggling a source's status never changes what resolves
    /// to what — never re-resolves a single link either; only
    /// [`Edge::offline`]/[`UnitMetadata::offline`] change (R3: not a
    /// rebuild of any kind, just an O(edges) annotation pass).
    pub fn set_source_offline(&mut self, source: &str, offline: bool) {
        self.register_source(source);
        if offline {
            self.offline_sources.insert(source.to_string());
        } else {
            self.offline_sources.remove(source);
        }
        self.recompute_offline_flags();
    }

    pub(crate) fn recompute_offline_flags(&mut self) {
        let nodes = &self.nodes;
        let offline_sources = &self.offline_sources;
        for slot in &mut self.edges {
            let Some(edge) = slot else { continue };
            let from_offline = nodes
                .get(&edge.from)
                .is_some_and(|n| offline_sources.contains(&n.source));
            let to_offline = matches!(&edge.to, EdgeTarget::Resolved(to_id)
                if nodes.get(to_id).is_some_and(|n| offline_sources.contains(&n.source)));
            edge.offline = from_offline || to_offline;
        }
    }

    pub fn is_source_offline(&self, source: &str) -> bool {
        self.offline_sources.contains(source)
    }

    /// Borrows the four index structures [`crate::resolver::resolve_in_scope`]/
    /// [`crate::resolver::resolve_edge_target`] read, bundled as one
    /// [`crate::resolver::GraphIndex`] — the shared borrow every
    /// resolution call site (`crate::ingest`'s rebuild/recompute paths,
    /// and [`UnitGraph::resolve_link`]) builds instead of repeating
    /// four separate field borrows each.
    pub(crate) fn index(&self) -> crate::resolver::GraphIndex<'_> {
        crate::resolver::GraphIndex {
            nodes: &self.nodes,
            stem_index: &self.stem_index,
            basename_index: &self.basename_index,
            names: &self.names,
        }
    }

    /// Every source name this graph currently knows about (G4's
    /// federated namespace set), in no particular order.
    pub fn known_sources(&self) -> Vec<String> {
        self.known_sources.iter().cloned().collect()
    }

    /// Every `^id` occurrence of unit `id`, in file order, each with
    /// its line, nothing deduplicated. Empty if the unit has none or
    /// is not in the graph.
    pub fn block_occurrences(&self, id: &str) -> Vec<BlockFact> {
        self.nodes
            .get(id)
            .map(|f| f.blocks.clone())
            .unwrap_or_default()
    }

    /// The metadata for one unit, by federated id, or `None` if no
    /// such unit is currently in the graph (never an error — a stale
    /// id is simply absent).
    pub fn unit(&self, id: &str) -> Option<UnitMetadata> {
        self.nodes.get(id).map(|f| UnitMetadata {
            id: id.to_string(),
            source: f.source.clone(),
            rel_path: f.rel_path.clone(),
            frontmatter_json: f.frontmatter_json.clone(),
            tags: f.tags.clone(),
            blocks: f.blocks.iter().map(|b| b.id.clone()).collect(),
            offline: self.offline_sources.contains(&f.source),
        })
    }

    /// The path of unit `id` in `source`, extension included: its own path
    /// in its own source, and its GitHub name in a GitHub source that
    /// covers the repo of the primary clone it is in. `None` when it has no
    /// name there. `id` need not be in the graph: for a path that is not
    /// indexed (yet), this is the name a file there would have, by the
    /// clones the graph was built with.
    pub fn name_in_source(&self, source: &str, id: &str) -> Option<String> {
        let (own, rel_path) = parse_federated_id(id)?;
        if !self.known_sources.contains(own) {
            return None;
        }
        self.names
            .in_source(source, own, rel_path)
            .map(|path| path.into_owned())
    }

    /// Whether `source` is a GitHub source that local clones can give
    /// names to.
    pub fn is_github_source(&self, source: &str) -> bool {
        self.names.is_github(source)
    }

    /// Whether the bare file name of unit `id`, as it is named in
    /// `scope`, would reach it there with the unit `moved_from` (the same
    /// file at its old place, if the graph still holds it) gone. `id` need
    /// not be indexed yet. `false` when it has no name in `scope`.
    pub fn bare_name_reaches(&self, scope: &str, id: &str, moved_from: &str) -> bool {
        self.name_in_source(scope, id).is_some_and(|name| {
            crate::resolver::bare_name_reaches(&self.index(), scope, &name, id, moved_from)
        })
    }

    /// `graph.get_forward_links` (G4): every edge authored by `id`,
    /// de-duplicated for query output (R16/R2 — every raw link stays
    /// its own indexed [`Edge`] record in storage, see
    /// [`crate::ingest`]'s module doc; this is where duplicates
    /// collapse, not at insert time) and sorted for deterministic
    /// output. Empty (never `null`, never an error) if `id` has no
    /// outgoing edges or doesn't exist at all.
    pub fn get_forward_links(&self, id: &str) -> Vec<Edge> {
        let edges: Vec<Edge> = self
            .forward_index
            .get(id)
            .map(|idxs| idxs.iter().filter_map(|&i| self.edges[i].clone()).collect())
            .unwrap_or_default();
        let mut out = dedup_for_query(edges, Dedup::PerTarget);
        out.sort_by(edge_sort_key);
        out
    }

    /// Every outgoing link of `id`, one edge per link occurrence, with
    /// none of [`UnitGraph::get_forward_links`]'s query-display
    /// collapse: two links that name the same unit in different words
    /// (`[[A]]` and `[[A|alias]]`) are two edges here, which a caller
    /// that rewrites every spelling needs (the links of a file that
    /// moved to another source). Sorted for deterministic output; empty
    /// when `id` has no links or does not exist.
    pub fn get_forward_links_all(&self, id: &str) -> Vec<Edge> {
        let mut out: Vec<Edge> = self
            .forward_index
            .get(id)
            .map(|idxs| idxs.iter().filter_map(|&i| self.edges[i].clone()).collect())
            .unwrap_or_default();
        out.sort_by(edge_sort_key);
        out
    }

    /// `graph.get_backlinks` (G4, G16): the links to `id`, one row per
    /// link occurrence — `(from, line)` — so two links in one file are
    /// two rows, and sorted for deterministic output. (Occurrences
    /// that share a `(from, line)`, such as two links to the same
    /// target on one line, are one row.) Looked up through
    /// [`UnitGraph::backward_index`], so this stays bounded-time
    /// regardless of how many thousands of edges target `id` (no
    /// linear scan over every edge in the graph).
    ///
    /// `id` is either a unit (`@source:path`) or a block
    /// (`@source:path#^block-id`, G13, G16):
    ///
    /// - A **unit** id returns every link whose target resolved to
    ///   the unit, whether or not the link carries an anchor.
    /// - A **block** id returns only the links whose anchor is that
    ///   block and that resolve to it: a link written to the block's
    ///   old file that finds it there by the moved-ID rule counts
    ///   (see [`crate::ResolveResult::block`]). A link whose ID is
    ///   ambiguous or dangling resolves to no block and is not
    ///   listed.
    ///
    /// When a unit `id` names no unit currently in the graph — most
    /// pointedly, the pre-rename path of a note PR-4's watcher just
    /// moved (GP7) — also includes every currently-[`EdgeTarget::Dangling`]
    /// edge whose own match key equals `id`'s path or basename
    /// (R4/GP7's dangling-edge lookup via [`UnitGraph::match_index`]):
    /// the edges that used to resolve to it flip to dangling on
    /// removal rather than vanishing from `get_backlinks` altogether,
    /// so a refactor-preview caller (PR-8) can still find every
    /// impacted incoming link across every source by querying the
    /// *old* id, exactly as GP7 requires.
    ///
    /// This lookup is skipped entirely when `id` *does* currently
    /// exist as a real node (R11): a dangling edge that happens to
    /// share `id`'s basename with some other, different unit (e.g.
    /// an ambiguous same-basename tie elsewhere in the source) must
    /// never be reported as one of `id`'s own backlinks, since it
    /// did not actually resolve to `id` — callers are told backlinks
    /// are edges "whose target resolved to id", and this lookup keeps
    /// that true for a live id rather than only documenting it as
    /// true. Empty (never `null`, never an error) if nothing targets
    /// `id` at all.
    pub fn get_backlinks(&self, id: &str) -> Vec<Edge> {
        let edges = self.backlink_candidates(id);
        let mut out = dedup_for_query(edges, Dedup::PerOccurrence);
        out.sort_by(edge_sort_key);
        out
    }

    /// Same lookup as [`UnitGraph::get_backlinks`], but without that
    /// method's query-display [`dedup_for_query`] collapse. A
    /// `Resolved` target's dedup key deliberately ignores
    /// `kind`/`to_raw`, which is exactly right for `get_backlinks`'s
    /// own display RPC (G4), where one row per link *occurrence* is
    /// what a caller wants to see, but wrong for a caller (PR-8's
    /// link refactor engine) that must find and rewrite *every* raw
    /// occurrence of an incoming link to `id`, including a file that
    /// links to it more than once on one line, via a different link
    /// kind or a differently-spelled raw target: `get_backlinks`
    /// would silently report only one of those occurrences, picking
    /// whichever (`kind`, `to_raw`) pair sorts first, and this PR's
    /// refactor engine would then never even consider rewriting the
    /// others.
    ///
    /// Still sorted for deterministic output, and a dangling-edge
    /// lookup for a stale id (GP7's renamed-note scenario) behaves
    /// exactly as `get_backlinks` documents. `id` may be a block id
    /// too (see `get_backlinks`).
    pub fn get_backlinks_all(&self, id: &str) -> Vec<Edge> {
        let mut out = self.backlink_candidates(id);
        out.sort_by(edge_sort_key);
        out
    }

    /// Whether the bare link text `target`, written in `source`, named
    /// the file that was at `old_rel_path` before that file moved to
    /// `new_id`: the old file had the one shortest stem among the files
    /// the text matched. A tie, or a shorter stem elsewhere, means the
    /// link named some other file or none, whatever it resolves to now.
    /// Judged from the graph as it is after the move (the old file may
    /// or may not still be in it).
    pub fn link_named_file_before_move(
        &self,
        source: &str,
        old_rel_path: &str,
        new_id: &str,
        target: &str,
    ) -> bool {
        let key = normalize_key(strip_markdown_extension(target));
        let old_id = federated_id(source, old_rel_path);
        crate::resolver::old_path_won_before_rename(
            self,
            source,
            old_rel_path,
            &old_id,
            new_id,
            &key,
        )
    }

    /// Every wikilink a rename of `old_id` to `new_id` (both in this
    /// graph's *after* state: `old_id` is no longer a unit, `new_id` is)
    /// has to look at: [`UnitGraph::get_backlinks_all`] for `old_id`
    /// (links that now dangle, or are still recorded against `old_id`),
    /// plus the links that named the old file before the rename but now
    /// resolve to a *different* unit. The second kind exists because the
    /// rename can hand a bare name over to another file: with
    /// `Training Plan.md` and `Archive/Training Plan.md`, `[[Training
    /// Plan]]` reached the root file; once the root file is renamed it
    /// resolves, uniquely, to the archive one and never dangles, so no
    /// backlink lookup by `old_id` finds it.
    ///
    /// Those are found through [`UnitGraph::match_index`] under the old
    /// stem and basename, and kept only when the old file would have won
    /// the resolver's choice before the rename (see
    /// `resolver::old_path_won_before_rename`): a link that already
    /// pointed at the other file is not a link to the renamed one. The
    /// same test applies to a link that now dangles: one that was a tie
    /// before the rename (three same-length `x/Training Plan.md`) never
    /// reached the old file and is left out. Only
    /// wikilinks; a Markdown link is matched by exact path and never
    /// falls back to a basename. A link that now resolves to `new_id`
    /// is already right and is left out.
    pub fn get_rename_backlinks(&self, old_id: &str, new_id: &str) -> Vec<Edge> {
        // Links still recorded against the old id (the cache has not
        // caught up): they named it, whatever else was in the graph.
        let mut idxs: Vec<usize> = self.backward_index.get(old_id).cloned().unwrap_or_default();
        let finish = |mut idxs: Vec<usize>| {
            idxs.sort_unstable();
            idxs.dedup();
            let mut out: Vec<Edge> = idxs.iter().filter_map(|&i| self.edges[i].clone()).collect();
            out.sort_by(edge_sort_key);
            out
        };
        if self.nodes.contains_key(old_id) {
            return finish(idxs);
        }
        for (source, name, key) in self.stale_keys(old_id) {
            let Some(slots) = self.match_index.get(&(source.clone(), key.clone())) else {
                continue;
            };
            for &i in slots {
                let Some(edge) = self.edges[i].as_ref() else {
                    continue;
                };
                if edge.kind != tephra_parser::LINK_KIND_WIKILINK {
                    continue;
                }
                // A link that now dangles, or now resolves to another
                // file, named the old file only if the old file won the
                // resolver's choice before the rename. A tie (it was
                // ambiguous then and is still) never reached the old
                // file, so it is not one of its links.
                let candidate = match &edge.to {
                    EdgeTarget::Dangling => true,
                    EdgeTarget::Resolved(target) => target != old_id && target != new_id,
                };
                if candidate
                    && crate::resolver::old_path_won_before_rename(
                        self, &source, &name, old_id, new_id, &key,
                    )
                {
                    idxs.push(i);
                }
            }
        }
        finish(idxs)
    }

    /// The shortest wikilink target text that resolves to unit `id`
    /// (for a link written in that unit's own source, or with its
    /// `@source:` prefix): the bare file name when the resolver maps it
    /// to `id`, else the full source-relative path without a Markdown
    /// extension. `None` when `id` is not a unit in the graph. A
    /// rename fix writes this where the old bare name would no longer
    /// reach the renamed file (another file shares the name, or a
    /// shorter path wins the tie-break).
    pub fn shortest_unique_target(&self, id: &str) -> Option<String> {
        crate::resolver::shortest_unique_target(self, id)
    }

    /// The fullest wikilink target text for unit `id`: its path from
    /// its source's root, without a Markdown extension. The resolver
    /// matches a bare name or this full stem and nothing in between, so
    /// this is also the longest spelling there is. `None` when `id` is
    /// not in the graph.
    pub fn full_target(&self, id: &str) -> Option<String> {
        let facts = self.nodes.get(id)?;
        Some(crate::resolver::strip_markdown_extension(&facts.rel_path).to_string())
    }

    /// Whether another registered source holds a unit whose bare link
    /// name is the same as unit `id`'s: the same file name, without a
    /// Markdown extension, compared as the resolver compares (NFC,
    /// case-sensitive). `false` when `id` is not in the graph.
    ///
    /// A fact about the index, nothing more: it never resolves a link
    /// and a bare link still reaches only the file of its own source
    /// (F11). Units of an offline source count (their rows stay cached);
    /// files in an ignored directory are not units, so never count.
    pub fn name_in_other_source(&self, id: &str) -> bool {
        self.name_in_other_source_ignoring(id, &[])
    }

    /// [`UnitGraph::name_in_other_source`], not counting the units in
    /// `ignoring`. A file that has moved from one source to another is,
    /// until the graph is rebuilt, still a unit of its old source: asked
    /// about its new id, that old unit is the same file, not "another
    /// source's file of the same name".
    pub fn name_in_other_source_ignoring(&self, id: &str, ignoring: &[&str]) -> bool {
        let Some(facts) = self.nodes.get(id) else {
            return false;
        };
        let key = crate::resolver::bare_name_key(&facts.rel_path);
        // A unit is held by its own source only: a GitHub name does not
        // make a file of this source, `id` itself included, another's.
        self.basename_index.values().any(|names| {
            names.get(&key).is_some_and(|ids| {
                ids.iter().any(|i| {
                    !ignoring.contains(&i.as_str())
                        && self.nodes.get(i).is_some_and(|n| n.source != facts.source)
                })
            })
        })
    }

    /// The raw, not-yet-deduplicated edge set [`UnitGraph::get_backlinks`]
    /// and [`UnitGraph::get_backlinks_all`] both start from. For a
    /// block id, the edges anchored on that block that resolve to it
    /// ([`UnitGraph::block_backlink_candidates`]). For a unit id,
    /// every edge indexed under `id` in [`UnitGraph::backward_index`],
    /// plus — when `id` names no current node — every still-dangling
    /// edge whose match key equals `id`'s stale path or basename (see
    /// `get_backlinks`'s own doc comment for why that lookup is
    /// skipped for a *live* id, R11).
    fn backlink_candidates(&self, id: &str) -> Vec<Edge> {
        if let Some((unit_id, block_id)) = split_block_id(id) {
            return self.block_backlink_candidates(unit_id, block_id);
        }
        let mut idxs: Vec<usize> = self.backward_index.get(id).cloned().unwrap_or_default();

        if !self.nodes.contains_key(id) {
            for (source, _, key) in self.stale_keys(id) {
                if let Some(v) = self.match_index.get(&(source, key)) {
                    idxs.extend(v.iter().copied().filter(
                        |&i| matches!(self.edges[i], Some(ref e) if e.to == EdgeTarget::Dangling),
                    ));
                }
            }
        }

        idxs.sort_unstable();
        idxs.dedup();
        idxs.iter().filter_map(|&i| self.edges[i].clone()).collect()
    }

    /// What a link to unit `id` may have been indexed under, whether or
    /// not the unit is still there: `(source, path there, key)` for the
    /// full stem and the basename under each of its names.
    fn stale_keys(&self, id: &str) -> Vec<(String, String, String)> {
        let Some((source, rel_path)) = parse_federated_id(id) else {
            return Vec::new();
        };
        let mut keys = Vec::new();
        for (scope, name) in self.names.of(source, rel_path) {
            let stem = normalize_key(strip_markdown_extension(&name));
            let basename = basename_of(&stem).to_string();
            if basename != stem {
                keys.push((scope.to_string(), name.to_string(), basename));
            }
            keys.push((scope.to_string(), name.to_string(), stem));
        }
        keys
    }

    /// The edges anchored on block `block_id` that resolve to that
    /// block *of unit `unit_id`* (G13): found through
    /// [`UnitGraph::anchor_index`], each one resolved with the same
    /// rule [`UnitGraph::resolve_link`] uses, so a link written to
    /// the block's old file counts once the block has moved here.
    /// Empty when `unit_id` is not in the graph.
    fn block_backlink_candidates(&self, unit_id: &str, block_id: &str) -> Vec<Edge> {
        if !self.nodes.contains_key(unit_id) {
            return Vec::new();
        }
        let Some(slots) = self.anchor_index.get(block_id) else {
            return Vec::new();
        };
        let mut idxs: Vec<usize> = slots.clone();
        idxs.sort_unstable();
        idxs.dedup();
        idxs.iter()
            .filter_map(|&i| self.edges[i].as_ref())
            .filter(|edge| {
                crate::resolver::resolve_edge_block(self, edge)
                    .is_some_and(|hit| hit.unit == unit_id)
            })
            .cloned()
            .collect()
    }

    /// `graph.get_edges` (G4): every edge in the graph, de-duplicated
    /// for query output (R16/R2) and sorted for deterministic output.
    /// Empty (never `null`) for an empty graph.
    pub fn get_edges(&self) -> Vec<Edge> {
        let edges: Vec<Edge> = self.edges.iter().filter_map(|e| e.clone()).collect();
        let mut out = dedup_for_query(edges, Dedup::PerTarget);
        out.sort_by(edge_sort_key);
        out
    }

    /// Every edge in the graph, one per link occurrence, with none of
    /// [`UnitGraph::get_edges`]'s query-display collapse (two dangling
    /// links of one file are two edges here, not one). For a caller that
    /// must see every link text, such as the rewrite of `@old:` to
    /// `@new:` when a source is renamed. Sorted for deterministic output.
    pub fn get_edges_all(&self) -> Vec<Edge> {
        let mut out: Vec<Edge> = self.edges.iter().filter_map(|e| e.clone()).collect();
        out.sort_by(edge_sort_key);
        out
    }
}

fn edge_sort_key(a: &Edge, b: &Edge) -> std::cmp::Ordering {
    let to_key = |e: &Edge| match &e.to {
        EdgeTarget::Resolved(id) => (0u8, id.clone()),
        EdgeTarget::Dangling => (1u8, String::new()),
    };
    (
        a.from.clone(),
        to_key(a),
        a.line,
        a.kind.clone(),
        a.to_raw.clone(),
    )
        .cmp(&(
            b.from.clone(),
            to_key(b),
            b.line,
            b.kind.clone(),
            b.to_raw.clone(),
        ))
}

/// How [`dedup_for_query`] folds raw edges into query-output rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dedup {
    /// One row per `(from, target)`: `get_edges` and
    /// `get_forward_links`, where a caller wants to know *that* a unit
    /// links somewhere, not how many times. The surviving row's `line`
    /// is that of the surviving link (see [`keeps_priority`]).
    PerTarget,
    /// One row per link occurrence, `(from, target, line)`:
    /// `get_backlinks`, where each row says where the link is.
    PerOccurrence,
}

/// De-duplication key for one edge's query-output identity (R16/R2):
/// every raw link that resolves to the *same* real unit collapses to
/// one edge at query time (e.g. a note containing `[[B]]` twice on one
/// line, or `[[A]]`/`[[#H]]` both resolving to the note's own
/// self-edge) — but the *other* raw link's own [`Edge`] record is
/// never discarded from storage, only folded away here when building
/// a query's output rows (see [`dedup_for_query`] and `crate::ingest`'s
/// module doc for why that distinction matters: an edge that currently
/// shares a dedup key with another can *diverge* from it again on a
/// later insert/remove, and the only way to re-resolve it then is for
/// its own `(to_raw, kind)` to still have its own indexed record to
/// re-resolve).
///
/// With [`Dedup::PerOccurrence`] the key also holds the link's `line`,
/// so two links to the same unit on different lines stay two rows.
///
/// A dangling edge is *not* collapsed just because another edge from
/// the same unit is also dangling — two different unresolved targets
/// (`[[Foo]]` and `[[Bar]]`, neither existing) are still two distinct,
/// meaningful dangling edges, not duplicates of each other — so a
/// dangling edge's key additionally includes its own `(kind, to_raw)`,
/// collapsing only an exact repeat of the identical raw link.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum DedupKey {
    Resolved(String, String, Option<i64>),
    Dangling(String, String, String, Option<i64>),
}

fn dedup_key(edge: &Edge, mode: Dedup) -> DedupKey {
    let line = match mode {
        Dedup::PerTarget => None,
        Dedup::PerOccurrence => edge.line,
    };
    match &edge.to {
        EdgeTarget::Resolved(id) => DedupKey::Resolved(edge.from.clone(), id.clone(), line),
        EdgeTarget::Dangling => DedupKey::Dangling(
            edge.from.clone(),
            edge.kind.clone(),
            edge.to_raw.clone(),
            line,
        ),
    }
}

/// Picks, between two edges that share a [`DedupKey`], the one that
/// survives in query output: the lexicographically smaller
/// `(kind, to_raw, line)` triple, for a deterministic,
/// input-order-independent winner.
fn keeps_priority(a: &Edge, b: &Edge) -> bool {
    (a.kind.as_str(), a.to_raw.as_str(), a.line) <= (b.kind.as_str(), b.to_raw.as_str(), b.line)
}

/// Collapses `edges` by [`dedup_key`] (R16/R2), keeping, for each
/// key, the edge with the lexicographically smallest
/// `(kind, to_raw, line)` so the survivor is deterministic regardless
/// of input order. Used only by [`UnitGraph::get_edges`]/
/// [`UnitGraph::get_forward_links`]/[`UnitGraph::get_backlinks`] when
/// building their returned rows —
/// every raw link still has its own [`Edge`] record in `self.edges`
/// and its own [`UnitGraph::match_index`] entry (R16), so an
/// insert/remove that changes one raw link's resolution without
/// affecting another's can still find and re-resolve it even after
/// the two used to collapse to the same query-output row.
fn dedup_for_query(edges: Vec<Edge>, mode: Dedup) -> Vec<Edge> {
    let mut by_key: HashMap<DedupKey, Edge> = HashMap::new();
    for edge in edges {
        let key = dedup_key(&edge, mode);
        match by_key.get(&key) {
            Some(existing) if keeps_priority(existing, &edge) => {}
            _ => {
                by_key.insert(key, edge);
            }
        }
    }
    by_key.into_values().collect()
}
