//! The whole-Drive half of the poller (PR-8): a `@drive` source is kept
//! current from ONE user changes feed.
//!
//! The feed is the account's, with every Shared Drive in it
//! (`includeItemsFromAllDrives`), so one token, kept in the source's
//! `remote_cursors` row, follows all three roots, and a poll asks for one
//! feed stream, never one per Shared Drive (F9). A poll drains every page,
//! reads the text of what was added or edited, and writes it in ONE
//! transaction with the new token, as a folder source does (`drive.rs`);
//! only what is planned differs.
//!
//! A change says where a file is (its parents) and what it is called, never
//! its path. A path is made from the folders above it. The roots are:
//!
//! - `My Drive/`;
//! - `Shared Drives/<drive>/`, one root per Shared Drive;
//! - `Shared with me/`, one root for every top item shared with the account.
//!
//! A file reachable by several paths is in the first root that holds it, in
//! that order, keyed by its file id (E13).
//!
//! A FOLDER that changed (added, renamed, moved, trashed) can change the path
//! of everything under it, so the root that holds it is listed again,
//! compared with the rows and brought in line: metadata only, and no other
//! root is asked for. What the poller knows of the folders of a root is kept
//! in memory only: after a restart a root is listed once, at the first change
//! that could concern it, not once per change (G6).
//!
//! The list of Shared Drives is read again every ten minutes of the hub's
//! clock (E12). A drive that is new is listed from scratch; a drive that is
//! gone has its items, units and cached copies dropped. Inside the ten
//! minutes no Shared Drives list call is made, and a drive created since is
//! not looked at: its files are in the feed but belong to no known drive.
//!
//! A token Drive no longer accepts is a lost cursor: a fresh start token
//! first, every root listed again, every text file read again.
//!
//! A `name (2)` stays `name (2)` when the earlier `name` goes (E7). The
//! segments are not stored as such, so when this run has not got them (a
//! restart, or a lost cursor before any poll) they are read back from the
//! index's rows: a top item of `Shared with me/` by the id of its file or of
//! the files below it, a Shared Drive by asking which drive a file under its
//! segment is in.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use tephra_cache::{Cache, CacheError, PollState, RemoteItemRow, RemoteSourceRow};
use tephra_remote::drive::{Change, DriveAdapter, DriveFile};
use tephra_remote::RemoteError;

use super::drive::{diff, latest_per_file, FeedStop, Wanted};
use super::{PollJob, Step};
use crate::remote::safe_path::safe_segment;
use crate::remote_drive::{
    list_my_drive, list_one_shared_drive, list_shared_drive_list, list_shared_with_me_root,
    list_whole, remembered_drive_segments, shared_drive_prefix, shared_drive_segments, DriveScope,
    Remembered, RootKey, StoredSegments, WholeMemory, MY_DRIVE_PREFIX, SHARED_DRIVES_PREFIX,
    SHARED_DRIVES_RELIST, SHARED_WITH_ME_PREFIX,
};
use crate::remote_drive::{top_segment_names, Seen};

/// The deepest chain of folders walked, so a cycle of parents ends.
const MAX_DEPTH: usize = 64;

/// Where a changed file belongs.
enum Place {
    At {
        dir: String,
    },
    /// The poller cannot say: the parents are not below My Drive or a known
    /// Shared Drive, nor in a folder shared with the account. It may be a
    /// new item of `Shared with me/`.
    Unplaced,
    /// Not the source's: trashed, or in a Shared Drive that is not known (or
    /// is switched off), or in a root that is switched off.
    Ignored,
}

/// The path of a folder, for a change that names where a file is. Memoised
/// for one poll; asks Drive about a folder only when no listing in this run
/// knew it.
struct Locator<'a> {
    adapter: &'a dyn DriveAdapter,
    /// Folder id to its path (from the source root), over every root.
    known: HashMap<String, String>,
    /// The id of My Drive's own root folder, once asked.
    my_root: Option<String>,
    memo: HashMap<String, Option<String>>,
    meta: HashMap<String, Option<DriveFile>>,
    /// The folders promoted into sources of their own (PR-9): nothing in
    /// them, nor the folder itself, is placed.
    excluded: HashSet<String>,
    /// The folders found to be inside a promoted one while walking up.
    blocked: HashSet<String>,
}

impl<'a> Locator<'a> {
    fn new(adapter: &'a dyn DriveAdapter, mem: &WholeMemory, excluded: &HashSet<String>) -> Self {
        let mut known: HashMap<String, String> = HashMap::new();
        known.insert("root".to_string(), MY_DRIVE_PREFIX.to_string());
        for map in mem.folders.values() {
            known.extend(map.iter().map(|(id, dir)| (id.clone(), dir.clone())));
        }
        if let Some(drives) = &mem.drives {
            for (id, segment) in drives {
                known.insert(id.clone(), shared_drive_prefix(segment));
            }
        }
        // What an earlier listing knew of a promoted folder is forgotten:
        // the folder and everything below it.
        let dirs = excluded_dirs(&mem.folders, mem.drives.as_ref(), excluded);
        known.retain(|id, dir| !excluded.contains(id) && !under(dir, &dirs));
        Locator {
            adapter,
            known,
            my_root: None,
            memo: HashMap::new(),
            meta: HashMap::new(),
            excluded: excluded.clone(),
            blocked: HashSet::new(),
        }
    }

    /// Whether `file` is a promoted folder, in one, or in a promoted Shared
    /// Drive: not the parent's. Asks Drive only about folders no listing
    /// knew.
    async fn hidden(&mut self, file: &DriveFile, mem: &WholeMemory) -> Result<bool, RemoteError> {
        if self.excluded.is_empty() {
            return Ok(false);
        }
        if self.excluded.contains(&file.id)
            || file
                .drive_id
                .as_ref()
                .is_some_and(|d| self.excluded.contains(d))
        {
            return Ok(true);
        }
        if self.dir_for(&file.parents, mem).await?.is_some() {
            return Ok(false);
        }
        Ok(file.parents.iter().any(|p| self.blocked.contains(p)))
    }

    async fn meta(&mut self, id: &str) -> Result<Option<DriveFile>, RemoteError> {
        if let Some(m) = self.meta.get(id) {
            return Ok(m.clone());
        }
        let got = match self.adapter.get_file_anywhere(id).await {
            Ok(file) => Some(file),
            Err(RemoteError::NotFound | RemoteError::PermissionDenied) => None,
            Err(e) => return Err(e),
        };
        self.meta.insert(id.to_string(), got.clone());
        Ok(got)
    }

    /// Whether `id` is the folder that is My Drive itself.
    async fn is_my_root(&mut self, id: &str) -> Result<bool, RemoteError> {
        if id == "root" {
            return Ok(true);
        }
        if self.my_root.is_none() {
            let root = match self.adapter.get_file("root").await {
                Ok(file) => file.id,
                Err(RemoteError::NotFound | RemoteError::PermissionDenied) => String::new(),
                Err(e) => return Err(e),
            };
            self.my_root = Some(root);
        }
        Ok(self.my_root.as_deref() == Some(id))
    }

    /// The path of folder `id`; `None` when it is not below a root the
    /// poller knows (or is trashed, or Drive will not say).
    async fn dir_of(&mut self, id: &str) -> Result<Option<String>, RemoteError> {
        if self.excluded.contains(id) {
            self.blocked.insert(id.to_string());
            return Ok(None);
        }
        if let Some(dir) = self.known.get(id) {
            return Ok(Some(dir.clone()));
        }
        if let Some(done) = self.memo.get(id) {
            return Ok(done.clone());
        }
        let mut names: Vec<String> = Vec::new();
        let mut cur = id.to_string();
        let mut result = None;
        for _ in 0..MAX_DEPTH {
            if self.excluded.contains(&cur) {
                self.blocked.insert(id.to_string());
                break;
            }
            if let Some(base) = self.known.get(&cur).cloned() {
                result = Some(join(base, &names));
                break;
            }
            let Some(folder) = self.meta(&cur).await? else {
                break;
            };
            if !folder.is_folder() || folder.trashed {
                break;
            }
            let Some(parent) = folder.parents.first().cloned() else {
                // A folder with no parents: My Drive itself, or a folder
                // shared with the account whose parents are not its to see.
                if folder.drive_id.is_none() && self.is_my_root(&folder.id).await? {
                    result = Some(join(MY_DRIVE_PREFIX.to_string(), &names));
                }
                break;
            };
            names.push(folder.name.clone());
            cur = parent;
        }
        self.memo.insert(id.to_string(), result.clone());
        Ok(result)
    }

    /// Where a file with these parents is: the root of the first rank that
    /// has one of its parents, My Drive before the Shared Drives before
    /// `Shared with me/` (E13).
    async fn dir_for(
        &mut self,
        parents: &[String],
        mem: &WholeMemory,
    ) -> Result<Option<(RootKey, String)>, RemoteError> {
        let mut best: Option<(u8, RootKey, String)> = None;
        for parent in parents {
            let Some(dir) = self.dir_of(parent).await? else {
                continue;
            };
            let Some(root) = root_of_dir(&dir, mem) else {
                continue;
            };
            let rank = rank_of(&root);
            if best.as_ref().is_none_or(|b| rank < b.0) {
                best = Some((rank, root, dir));
            }
        }
        Ok(best.map(|(_, root, dir)| (root, dir)))
    }

    async fn place(
        &mut self,
        file: &DriveFile,
        mem: &WholeMemory,
        scope: DriveScope,
    ) -> Result<Place, RemoteError> {
        if file.trashed || self.hidden(file, mem).await? {
            return Ok(Place::Ignored);
        }
        if let Some(drive) = &file.drive_id {
            let known = mem.drives.as_ref().is_some_and(|m| m.contains_key(drive));
            if !scope.include_shared_drives || !known {
                return Ok(Place::Ignored);
            }
        }
        match self.dir_for(&file.parents, mem).await? {
            Some((root, dir)) if enabled(&root, scope) => Ok(Place::At { dir }),
            Some(_) => Ok(Place::Ignored),
            None if file.drive_id.is_some() => Ok(Place::Ignored),
            None => Ok(Place::Unplaced),
        }
    }
}

/// `base` and the folders `names` (deepest first) below it.
fn join(mut base: String, names: &[String]) -> String {
    for n in names.iter().rev() {
        base.push_str(&safe_segment(n));
        base.push('/');
    }
    base
}

fn rank_of(root: &RootKey) -> u8 {
    match root {
        RootKey::My => 0,
        RootKey::Drive(_) => 1,
        RootKey::Shared => 2,
    }
}

/// Whether the source's switches keep `root`.
fn enabled(root: &RootKey, scope: DriveScope) -> bool {
    match root {
        RootKey::My => true,
        RootKey::Drive(_) => scope.include_shared_drives,
        RootKey::Shared => scope.include_shared_with_me,
    }
}

/// The root a path from the source root is in.
fn root_of_dir(dir: &str, mem: &WholeMemory) -> Option<RootKey> {
    if dir.starts_with(MY_DRIVE_PREFIX) {
        return Some(RootKey::My);
    }
    if dir.starts_with(SHARED_WITH_ME_PREFIX) {
        return Some(RootKey::Shared);
    }
    let rest = dir.strip_prefix(SHARED_DRIVES_PREFIX)?;
    let segment = rest.split('/').next()?;
    mem.drives
        .as_ref()?
        .iter()
        .find(|(_, s)| s.as_str() == segment)
        .map(|(id, _)| RootKey::Drive(id.clone()))
}

/// The path prefix of `root`, when the poller knows it.
fn prefix_of(root: &RootKey, mem: &WholeMemory) -> Option<String> {
    match root {
        RootKey::My => Some(MY_DRIVE_PREFIX.to_string()),
        RootKey::Shared => Some(SHARED_WITH_ME_PREFIX.to_string()),
        RootKey::Drive(id) => mem
            .drives
            .as_ref()?
            .get(id)
            .map(|segment| shared_drive_prefix(segment)),
    }
}

/// What listing some roots again found.
#[derive(Default)]
struct Relisted {
    files: Vec<crate::remote_drive::Listed>,
    fixed: HashMap<String, String>,
    /// The paths whose rows are gone unless a listing has them.
    prefixes: Vec<String>,
    /// The file ids of `files`.
    ids: HashSet<String>,
    /// The ids each root listed now holds.
    by_root: HashMap<RootKey, Vec<String>>,
    done: BTreeSet<RootKey>,
}

/// The paths (each ending `/`) of the promoted folders, from the folders a
/// listing or the poller's memory has, and the Shared Drives' own prefixes.
fn excluded_dirs(
    folders: &BTreeMap<RootKey, HashMap<String, String>>,
    drives: Option<&HashMap<String, String>>,
    excluded: &HashSet<String>,
) -> Vec<String> {
    let mut dirs: Vec<String> = Vec::new();
    if excluded.is_empty() {
        return dirs;
    }
    for map in folders.values() {
        dirs.extend(excluded.iter().filter_map(|id| map.get(id).cloned()));
    }
    if let Some(drives) = drives {
        dirs.extend(
            excluded
                .iter()
                .filter_map(|id| drives.get(id))
                .map(|segment| shared_drive_prefix(segment)),
        );
    }
    dirs
}

/// Whether `dir` is one of `dirs` or below one.
fn under(dir: &str, dirs: &[String]) -> bool {
    dirs.iter().any(|d| dir.starts_with(d.as_str()))
}

/// Takes the promoted folders out of a listing of the whole Drive: their
/// files, their folders, a promoted Shared Drive, and a promoted top item
/// of `Shared with me/`. The parent never holds them again (PR-9).
fn strip_whole(listing: &mut crate::remote_drive::WholeListing, excluded: &HashSet<String>) {
    if excluded.is_empty() {
        return;
    }
    let dirs = excluded_dirs(&listing.folders, Some(&listing.drives), excluded);
    strip_files(&mut listing.files, &mut listing.fixed, &dirs, excluded);
    for map in listing.folders.values_mut() {
        map.retain(|id, dir| !excluded.contains(id) && !under(dir, &dirs));
    }
    listing
        .folders
        .retain(|root, _| !matches!(root, RootKey::Drive(id) if excluded.contains(id)));
    listing.drives.retain(|id, _| !excluded.contains(id));
    listing.tops.retain(|id, _| !excluded.contains(id));
}

/// [`strip_whole`] for one root listed again.
fn strip_root(listing: &mut crate::remote_drive::RootListing, excluded: &HashSet<String>) {
    if excluded.is_empty() {
        return;
    }
    let dirs: Vec<String> = excluded
        .iter()
        .filter_map(|id| listing.folders.get(id).cloned())
        .collect();
    strip_files(&mut listing.files, &mut listing.fixed, &dirs, excluded);
    listing
        .folders
        .retain(|id, dir| !excluded.contains(id) && !under(dir, &dirs));
    listing.tops.retain(|id, _| !excluded.contains(id));
}

fn strip_files(
    files: &mut Vec<crate::remote_drive::Listed>,
    fixed: &mut HashMap<String, String>,
    dirs: &[String],
    excluded: &HashSet<String>,
) {
    let mut gone: HashSet<String> = HashSet::new();
    files.retain(|l| {
        let out = excluded.contains(&l.file.id)
            || l.file
                .drive_id
                .as_ref()
                .is_some_and(|d| excluded.contains(d))
            || under(&l.dir, dirs);
        if out {
            gone.insert(l.file.id.clone());
        }
        !out
    });
    fixed.retain(|id, _| !gone.contains(id));
}

/// Fails, writing nothing, when a root was promoted since `seen` was read:
/// a poll that began before the promote holds rows that may be the
/// promoted root's, and is thrown away whole (the token has not moved, so
/// the next poll reads the same changes again).
pub(super) fn promoted_unchanged(
    cache: &Cache,
    name: &str,
    seen: &[String],
) -> Result<(), CacheError> {
    let mut now = cache.remote_promoted_folder_ids(name)?;
    now.sort();
    if now == seen {
        return Ok(());
    }
    Err(CacheError::Io(std::io::Error::other(
        "a root was promoted while the poll was reading; the poll is discarded",
    )))
}

impl PollJob {
    /// The promoted folder ids this poll started with.
    pub(super) fn seen_promoted(&self) -> Vec<String> {
        self.promoted_seen
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Reads the promoted folder ids, and remembers them as what this poll
    /// started with. `None` when the cache cannot be read: the poll waits.
    async fn promoted_now(&self) -> Option<HashSet<String>> {
        match self.db(|c, n| c.remote_promoted_folder_ids(n)).await {
            Ok(mut ids) => {
                ids.sort();
                *self.promoted_seen.lock().unwrap_or_else(|p| p.into_inner()) = ids.clone();
                Some(ids.into_iter().collect())
            }
            Err(e) => {
                tracing::warn!(source = %self.name, error = %e, "could not read the promoted roots before a poll");
                None
            }
        }
    }

    /// What the source's two switches leave in: both on when the options row
    /// is not there.
    async fn whole_scope(&self) -> DriveScope {
        let options = self
            .db(|c, n| c.remote_source_options(n))
            .await
            .ok()
            .flatten();
        DriveScope {
            include_shared_drives: options.as_ref().is_none_or(|o| o.include_shared_drives),
            include_shared_with_me: options.as_ref().is_none_or(|o| o.include_shared_with_me),
        }
    }

    /// One poll of a whole-Drive source whose first index is finished.
    pub(super) async fn poll_whole_drive(
        &self,
        source: &RemoteSourceRow,
        state: &PollState,
    ) -> Step {
        let Some(token) = state.commit.clone() else {
            // A lost cursor: nothing is trusted, read it all again.
            return self.recover_whole_drive(source).await;
        };
        let scope = self.whole_scope().await;
        let Some(excluded) = self.promoted_now().await else {
            return Step::Next(None);
        };

        // 1. Every page of the one feed, before anything is kept.
        let (changes, new_start) = match self.drain_feed(&token, true).await {
            Ok(feed) => feed,
            Err(FeedStop::Stale) => return self.recover_whole_drive(source).await,
            Err(FeedStop::Failed(e)) => return self.fail_drive(source, e).await,
        };

        // 2. What the changes mean: the roots to list again, the files that
        // changed, and the files that are gone.
        let rows = match self.db(|c, n| c.remote_items(n)).await {
            Ok(rows) => rows,
            Err(e) => {
                tracing::warn!(source = %self.name, error = %e, "could not read the index before a poll");
                return Step::Next(None);
            }
        };
        let mut mem = self.whole.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let wanted = match self
            .wanted_whole(scope, &excluded, changes, &rows, &mut mem)
            .await
        {
            Ok(wanted) => wanted,
            Err(e) => return self.fail_drive(source, e).await,
        };
        let plan = diff(&rows, &wanted);
        self.finish_drive_poll(source, plan, new_start, move |job| {
            *job.whole.lock().unwrap_or_else(|p| p.into_inner()) = mem;
        })
        .await
    }

    /// The token is no longer good, or there is none, or the source was cut
    /// off while it was listed: a fresh start token FIRST, then every root
    /// listed again, the rows brought in line with it, and every text file
    /// read again from scratch.
    ///
    /// A source cut off while its ADD listed it (PR-12) is the one case
    /// that has not taken in the single-folder sources inside it yet: they
    /// are planned from this listing, left out of it, and written as
    /// promoted children in the transaction that stores it, so a crash in
    /// the add leaves the whole source with every adoption or nothing, and
    /// no file in two sources.
    pub(super) async fn recover_whole_drive(&self, source: &RemoteSourceRow) -> Step {
        let scope = self.whole_scope().await;
        let Some(mut excluded) = self.promoted_now().await else {
            return Step::Next(None);
        };
        let cut_off = self
            .db(|c, n| c.remote_listing_pending(n))
            .await
            .unwrap_or(false);
        let token = match self.hub.drive.start_page_token_anywhere().await {
            Ok(token) => token,
            Err(e) => return self.fail_drive(source, e).await,
        };
        let rows = match self.db(|c, n| c.remote_items(n)).await {
            Ok(rows) => rows,
            Err(e) => {
                tracing::warn!(source = %self.name, error = %e, "could not read the index before a re-list");
                return Step::Next(None);
            }
        };
        let mem = self.whole.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let remembered = Remembered::of(&mem, stored_segments(&rows));
        let listing = match list_whole(&*self.hub.drive, scope, &remembered).await {
            Ok(listing) => listing,
            Err(e) => return self.fail_drive(source, e).await,
        };
        let mut listing = listing;
        let mut adopt: Vec<tephra_cache::AdoptedRoot> = Vec::new();
        if cut_off {
            let places = crate::remote::adopt::drive_places(&listing);
            match self
                .db(move |c, n| {
                    let account = c.remote_source_options(n)?.and_then(|o| o.account);
                    crate::remote::adopt::plan_drive_in(c, &places, account.as_deref())
                })
                .await
            {
                Ok(plan) => {
                    excluded.extend(plan.roots.iter().filter_map(|r| r.drive_folder_id.clone()));
                    adopt = plan.roots;
                }
                Err(e) => {
                    tracing::warn!(source = %self.name, error = %e, "could not plan the adoption before a re-list");
                    return Step::Next(None);
                }
            }
        }
        strip_whole(&mut listing, &excluded);
        let mem = WholeMemory::from_listing(&listing, scope, self.hub.clock.now());
        let wanted = Wanted {
            listed: listing.files,
            removed_ids: HashSet::new(),
            full: true,
            prefixes: Vec::new(),
            fixed: listing.fixed,
            folders: None,
        };
        self.start_index_over_adopting(token, wanted, adopt, move |job| {
            *job.whole.lock().unwrap_or_else(|p| p.into_inner()) = mem;
        })
        .await
    }

    /// The files to bring in line, and the files that are gone, from a feed.
    /// `mem` is what the poller remembers; it comes back with what this poll
    /// learned (kept only if the poll commits).
    async fn wanted_whole(
        &self,
        scope: DriveScope,
        excluded: &HashSet<String>,
        changes: Vec<Change>,
        rows: &[RemoteItemRow],
        mem: &mut WholeMemory,
    ) -> Result<Wanted, RemoteError> {
        let adapter: &dyn DriveAdapter = &*self.hub.drive;
        let now = self.hub.clock.now();
        let changes = latest_per_file(changes);
        let row_by_id: HashMap<&str, &RemoteItemRow> = rows
            .iter()
            .filter_map(|r| r.file_id.as_deref().map(|id| (id, r)))
            .collect();

        let mut relist: BTreeSet<RootKey> = BTreeSet::new();
        let mut dropped: Vec<String> = Vec::new();

        // The promoted folders are forgotten: nothing the poller remembers
        // of them or of what is in them is used (PR-9).
        let gone = excluded_dirs(&mem.folders, mem.drives.as_ref(), excluded);
        for map in mem.folders.values_mut() {
            map.retain(|id, dir| !excluded.contains(id) && !under(dir, &gone));
        }
        mem.tops.retain(|id, _| !excluded.contains(id));

        // A. The Shared Drives, when the list is due (every ten minutes of
        // the hub's clock, and the first poll of a run that has no list).
        if !scope.include_shared_drives {
            mem.drives = Some(HashMap::new());
        } else if mem.drives.is_none()
            || mem
                .checked
                .is_none_or(|at| now >= at + SHARED_DRIVES_RELIST)
        {
            self.read_shared_drives(adapter, excluded, rows, mem, &mut relist, &mut dropped)
                .await?;
            mem.checked = Some(now);
        }

        // B. The folders that changed say which roots to list again.
        let mut locator = Locator::new(adapter, mem, excluded);
        for change in &changes {
            let id = change.file_id.as_str();
            let folder = match &change.file {
                Some(file) if !change.removed && file.is_folder() => Some(file),
                Some(file) if !change.removed => {
                    let _ = file;
                    continue;
                }
                _ => None,
            };
            let before = mem
                .folders
                .iter()
                .find(|(_, map)| map.contains_key(id))
                .map(|(root, _)| root.clone());
            let Some(file) = folder else {
                // Gone for good. A file the index has is handled below; a
                // folder matters when a listing had it, or when no listing
                // of its root was made in this run.
                if row_by_id.contains_key(id) {
                    continue;
                }
                match before {
                    Some(root) => {
                        relist.insert(root);
                    }
                    None => relist.extend(unlisted_roots(mem, scope)),
                }
                continue;
            };
            // A promoted folder, or one inside it, is not the parent's.
            if locator.hidden(file, mem).await? {
                continue;
            }
            // The root of a Shared Drive and the Shared Drives list are the
            // list's to say.
            if mem.drives.as_ref().is_some_and(|m| m.contains_key(id)) {
                continue;
            }
            let top = file.parents.is_empty()
                && file.drive_id.is_none()
                && !locator.is_my_root(id).await?;
            if top {
                // A folder shared with the account: new, trashed or renamed
                // means `Shared with me/` is listed again; one that is
                // already in it and only touched (its modified time moves
                // when a file is added) is not.
                let same_name = mem
                    .tops
                    .get(id)
                    .is_some_and(|segment| top_segment_names(&file.name, segment, true));
                if scope.include_shared_with_me && (before.is_none() || file.trashed || !same_name)
                {
                    relist.insert(RootKey::Shared);
                }
                continue;
            }
            if file.parents.is_empty() && file.drive_id.is_none() {
                // My Drive itself.
                continue;
            }
            let home = match &file.drive_id {
                Some(drive) => {
                    if scope.include_shared_drives
                        && mem.drives.as_ref().is_some_and(|m| m.contains_key(drive))
                    {
                        Some(RootKey::Drive(drive.clone()))
                    } else {
                        None
                    }
                }
                None => locator
                    .dir_for(&file.parents, mem)
                    .await?
                    .map(|(root, _)| root)
                    .or_else(|| scope.include_shared_with_me.then_some(RootKey::Shared)),
            };
            let now_dir = if file.trashed || home.is_none() {
                None
            } else {
                locator
                    .dir_for(&file.parents, mem)
                    .await?
                    .map(|(_, dir)| format!("{dir}{}/", safe_segment(&file.name)))
            };
            let before_dir = before
                .as_ref()
                .and_then(|root| mem.folders.get(root))
                .and_then(|map| map.get(id))
                .cloned();
            let unlisted_home = home.as_ref().is_some_and(|h| !mem.folders.contains_key(h));
            if before_dir != now_dir || (unlisted_home && now_dir.is_none()) {
                relist.extend(before.filter(|r| enabled(r, scope)));
                relist.extend(home.filter(|r| enabled(r, scope)));
            }
        }

        // C. The roots, listed again.
        let mut out = Relisted::default();
        self.relist_roots(adapter, excluded, &relist, rows, mem, &mut out)
            .await?;

        // D. The files that changed, placed from the folders as they are now.
        let mut locator = Locator::new(adapter, mem, excluded);
        let mut listed: Vec<crate::remote_drive::Listed> = Vec::new();
        let mut removed_ids: HashSet<String> = HashSet::new();
        let mut shared_changed = false;
        for change in &changes {
            let id = change.file_id.as_str();
            let live: Option<&DriveFile> = change.file.as_ref().filter(|_| !change.removed);
            let Some(file) = live else {
                if row_by_id.contains_key(id) {
                    removed_ids.insert(id.to_string());
                }
                continue;
            };
            if file.is_folder() || out.ids.contains(id) {
                continue;
            }
            match locator.place(file, mem, scope).await? {
                Place::At { dir, .. } => listed.push(crate::remote_drive::Listed {
                    file: file.clone(),
                    dir,
                }),
                Place::Ignored => {
                    if row_by_id.contains_key(id) {
                        removed_ids.insert(id.to_string());
                    }
                }
                Place::Unplaced => {
                    let top_file = row_by_id.get(id).is_some_and(|r| {
                        r.path
                            .strip_prefix(SHARED_WITH_ME_PREFIX)
                            .is_some_and(|rest| !rest.contains('/'))
                    });
                    if !scope.include_shared_with_me {
                        if row_by_id.contains_key(id) {
                            removed_ids.insert(id.to_string());
                        }
                    } else if top_file {
                        // A top item of `Shared with me/` that was edited.
                        listed.push(crate::remote_drive::Listed {
                            file: file.clone(),
                            dir: SHARED_WITH_ME_PREFIX.to_string(),
                        });
                    } else {
                        // Not in any folder the poller knows: shared with
                        // the account since the last listing, or moved
                        // somewhere it cannot see.
                        shared_changed = true;
                    }
                }
            }
        }
        if shared_changed && !out.done.contains(&RootKey::Shared) {
            let again: BTreeSet<RootKey> = [RootKey::Shared].into();
            self.relist_roots(adapter, excluded, &again, rows, mem, &mut out)
                .await?;
        }

        // The rows of a root that was listed, and of a drive that is gone, are
        // gone unless a listing has them.
        let mut prefixes = out.prefixes;
        prefixes.extend(dropped);
        let relisted_ids = out.ids;
        removed_ids.retain(|id| !relisted_ids.contains(id));
        let mut files = out.files;
        files.extend(
            listed
                .into_iter()
                .filter(|l| !relisted_ids.contains(&l.file.id)),
        );
        Ok(Wanted {
            listed: files,
            removed_ids,
            full: !prefixes.is_empty(),
            prefixes,
            fixed: out.fixed,
            folders: None,
        })
    }

    /// Reads the list of Shared Drives and compares it with what the poller
    /// knew: a new drive, or a renamed one, is listed again; a drive that is
    /// gone is dropped. After a restart nothing is known, so a drive whose
    /// rows are in the index is taken as listed.
    async fn read_shared_drives(
        &self,
        adapter: &dyn DriveAdapter,
        excluded: &HashSet<String>,
        rows: &[RemoteItemRow],
        mem: &mut WholeMemory,
        relist: &mut BTreeSet<RootKey>,
        dropped: &mut Vec<String>,
    ) -> Result<(), RemoteError> {
        let mut drives = list_shared_drive_list(adapter).await?;
        // A Shared Drive promoted whole is its source's, not listed here.
        drives.retain(|d| !excluded.contains(&d.id));
        let first_look = mem.drives.is_none();
        // The segment each drive had: this run's memory, or after a restart
        // what the rows' files say (they are asked, with plain GETs).
        let remembered = Remembered::of(mem, stored_segments(rows));
        let keep = remembered_drive_segments(adapter, &drives, &remembered).await?;
        let segments = shared_drive_segments(&drives, &keep);

        let mut next: HashMap<String, String> = HashMap::new();
        // After a restart: the segments the rows have that a drive that is
        // still there is listed under.
        let mut matched: HashSet<String> = HashSet::new();
        for (drive, segment) in drives.iter().zip(segments) {
            match mem.drives.as_ref().and_then(|m| m.get(&drive.id)) {
                Some(had) if *had == segment => {}
                Some(had) => {
                    // Renamed: listed under its new name; its files move.
                    dropped.push(shared_drive_prefix(had));
                    relist.insert(RootKey::Drive(drive.id.clone()));
                }
                None if first_look
                    && keep
                        .get(&drive.id)
                        .is_some_and(|had| had.eq_ignore_ascii_case(&segment)) =>
                {
                    matched.insert(segment.to_lowercase());
                }
                None => {
                    relist.insert(RootKey::Drive(drive.id.clone()));
                }
            }
            next.insert(drive.id.clone(), segment);
        }
        match &mem.drives {
            Some(had) => {
                for (id, segment) in had {
                    if !next.contains_key(id) {
                        dropped.push(shared_drive_prefix(segment));
                        mem.folders.remove(&RootKey::Drive(id.clone()));
                    }
                }
            }
            None => {
                // A segment no drive that is still there holds (its drive is
                // gone, or renamed): its rows go; the drive is listed anew.
                let in_rows: HashSet<&str> = remembered
                    .stored
                    .drives
                    .iter()
                    .map(|(_, segment)| segment.as_str())
                    .collect();
                for segment in in_rows {
                    if !matched.contains(&segment.to_lowercase()) {
                        dropped.push(shared_drive_prefix(segment));
                    }
                }
            }
        }
        mem.drives = Some(next);
        Ok(())
    }

    /// Lists each of `roots` again, in the order of precedence, and notes
    /// what each found in `out`. A walk leaves to a root of a higher
    /// precedence what that root holds, so a file is listed once.
    async fn relist_roots(
        &self,
        adapter: &dyn DriveAdapter,
        excluded: &HashSet<String>,
        roots: &BTreeSet<RootKey>,
        rows: &[RemoteItemRow],
        mem: &mut WholeMemory,
        out: &mut Relisted,
    ) -> Result<(), RemoteError> {
        for root in roots {
            if out.done.contains(root) {
                continue;
            }
            if matches!(root, RootKey::Drive(id) if excluded.contains(id)) {
                continue;
            }
            let mut seen = Seen::default();
            // What the roots above this one hold: this poll's listing of
            // each that was listed again, the index's rows of the others.
            let higher: Vec<RootKey> = match root {
                RootKey::My => Vec::new(),
                RootKey::Drive(_) => vec![RootKey::My],
                RootKey::Shared => {
                    let mut all = vec![RootKey::My];
                    all.extend(
                        mem.drives
                            .iter()
                            .flat_map(|m| m.keys())
                            .map(|id| RootKey::Drive(id.clone())),
                    );
                    all
                }
            };
            for above in &higher {
                if let Some(ids) = out.by_root.get(above) {
                    seen.claim(ids.iter().cloned(), std::iter::empty());
                } else if let Some(prefix) = prefix_of(above, mem) {
                    seen.claim(
                        rows.iter()
                            .filter(|r| r.path.starts_with(&prefix))
                            .filter_map(|r| r.file_id.clone()),
                        std::iter::empty(),
                    );
                }
                if let Some(map) = mem.folders.get(above) {
                    seen.claim(std::iter::empty(), map.keys().cloned());
                }
            }
            let listing = match root {
                RootKey::My => list_my_drive(adapter, &mut seen).await?,
                RootKey::Drive(id) => {
                    let Some(segment) = mem.drives.as_ref().and_then(|m| m.get(id)).cloned() else {
                        continue;
                    };
                    list_one_shared_drive(adapter, id, &segment, &mut seen).await?
                }
                RootKey::Shared => {
                    let keep = mem.tops.clone();
                    let stored = stored_segments(rows);
                    let listing =
                        list_shared_with_me_root(adapter, &mut seen, &keep, &stored).await?;
                    mem.tops = listing.tops.clone();
                    listing
                }
            };
            let mut listing = listing;
            strip_root(&mut listing, excluded);
            mem.folders.insert(root.clone(), listing.folders);
            if let Some(prefix) = prefix_of(root, mem) {
                out.prefixes.push(prefix);
            }
            let ids: Vec<String> = listing.files.iter().map(|l| l.file.id.clone()).collect();
            out.ids.extend(ids.iter().cloned());
            out.by_root.insert(root.clone(), ids);
            out.files.extend(listing.files);
            out.fixed.extend(listing.fixed);
            out.done.insert(root.clone());
            tracing::info!(source = %self.name, root = ?root, "a root of the whole Drive is listed again");
        }
        Ok(())
    }
}

/// What the index's rows say of the segments of the Shared Drives and of the
/// top items of `Shared with me/`.
fn stored_segments(rows: &[RemoteItemRow]) -> StoredSegments {
    StoredSegments::from_rows(rows.iter().map(|r| (r.file_id.as_deref(), r.path.as_str())))
}

/// The roots that have no listing made in this run, for a change that could
/// be in any of them (a folder that is gone).
fn unlisted_roots(mem: &WholeMemory, scope: DriveScope) -> Vec<RootKey> {
    let mut roots = Vec::new();
    if !mem.folders.contains_key(&RootKey::My) {
        roots.push(RootKey::My);
    }
    if scope.include_shared_drives {
        for id in mem.drives.iter().flat_map(|m| m.keys()) {
            let root = RootKey::Drive(id.clone());
            if !mem.folders.contains_key(&root) {
                roots.push(root);
            }
        }
    }
    if scope.include_shared_with_me && !mem.folders.contains_key(&RootKey::Shared) {
        roots.push(RootKey::Shared);
    }
    roots
}
