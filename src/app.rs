//! Application context shared by the CLI and the TUI.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::config::{Config, Paths};
use crate::events::{CachedLog, EventBody, EventLog, Recorded, SetBy};
use crate::index::Db;
use crate::index::FileRow;
use crate::index::classify::{Classified, FileClass, classify_rows};
use crate::index::db::{AnilistCheck, MatchAttempt, OFFLINE_DB_VERSION, ScanStats, ScanTry, SeriesMeta};
use crate::index::scan::scan_root;
use crate::library::{Library, Series};
use crate::model::{EpNo, ItemKey, ItemKind, SeriesStatus, WatchState};
use crate::mpv::{Outcome, PlayFile, outcome};

/// Start of the message for a failed event log write.
pub const WRITE_FAILED: &str = "could not write event log";

/// Loaded configuration, paths, event log and cache.
pub struct Ctx {
    /// User configuration.
    pub cfg: Config,
    /// Resolved paths.
    pub paths: Paths,
    /// Event log for this device.
    pub log: EventLog,
    /// Cache database.
    pub db: Db,
}

/// Index rows loaded from the cache database: the files, each classified
/// when the index is made (so rebuilding the library does not parse every
/// file again), and the cached metadata.
#[derive(Debug, Clone, Default)]
pub struct Index {
    /// All indexed files.
    files: Vec<FileRow>,
    /// The classification of each of `files`, in the same order.
    classes: Vec<FileClass>,
    /// Cached metadata, which changes without the files changing.
    pub meta: MetaCache,
}

/// The metadata part of an [`Index`].
#[derive(Debug, Clone, Default)]
pub struct MetaCache {
    /// Cached metadata rows.
    pub rows: Vec<SeriesMeta>,
    /// The last match of each series that linked nothing, by the offline
    /// database (with the version it was made with) or by title.
    pub attempts: Vec<MatchAttempt>,
    /// The current offline database version (`lastUpdate`, `""` without one):
    /// an attempt made with another version is not current.
    pub db_version: String,
    /// What `AniList` said about how anime relate, by id: shared, not copied,
    /// by the libraries built from it.
    pub graph: std::sync::Arc<Graph>,
    /// When `AniList` was last asked about each id, and whether it knew it.
    pub anilist_checks: HashMap<u64, AnilistCheck>,
}

impl Graph {
    /// The entries a franchise walk goes on to from `id`: its prequels,
    /// sequels and related entries of the kinds in
    /// [`crate::meta::anilist::BRANCHES`] (followed), and its related entries
    /// of other kinds (reached, not followed further). The one place that
    /// decides the walk, for what is fetched and what is shown.
    pub fn walk_edges(&self, id: u64) -> (Vec<u64>, Vec<u64>) {
        let prequels = self.prequels.get(&id).into_iter().flatten().copied();
        let sequels = self.sequels.get(&id).into_iter().flat_map(|(ids, _)| ids).copied();
        let related = self.related.get(&id).into_iter().flatten();
        let branch = |kind: &str| crate::meta::anilist::BRANCHES.contains(&kind);
        let branches = related.clone().filter(|(kind, _)| branch(kind)).map(|e| e.1);
        let listed = related.filter(|(kind, _)| !branch(kind)).map(|e| e.1).collect();
        (prequels.chain(sequels).chain(branches).collect(), listed)
    }
}

/// What `AniList` said about how anime relate, by `AniList` id, as cached.
#[derive(Debug, Clone, Default)]
pub struct Graph {
    /// Prequel ids.
    pub prequels: HashMap<u64, Vec<u64>>,
    /// Sequel ids, with when they were fetched (when the relations were).
    pub sequels: HashMap<u64, (Vec<u64>, i64)>,
    /// Other related ids, with the relation (see
    /// [`crate::meta::anilist::Relations::related`]).
    pub related: HashMap<u64, Vec<(String, u64)>>,
    /// Data on anime no series links (franchise entries not in the library).
    pub media: HashMap<u64, SeriesMeta>,
}

impl Index {
    /// An index of `files`, classified under `cfg` (the configuration the
    /// library is then built with), and `meta`.
    pub fn new(cfg: &Config, files: Vec<FileRow>, meta: MetaCache) -> Self {
        Self { classes: classify_rows(cfg, &files, |_| None), files, meta }
    }

    /// [`Index::new`], reusing the classifications of `old` (made under the
    /// same `cfg`) for files it has too: after a scan, only new files are parsed.
    fn with_known(cfg: &Config, files: Vec<FileRow>, meta: MetaCache, old: &Self) -> Self {
        let known: HashMap<(&str, &Path), &FileClass> =
            old.files.iter().zip(&old.classes).map(|(f, c)| ((f.root.as_str(), f.rel.as_path()), c)).collect();
        let classes = classify_rows(cfg, &files, |f| known.get(&(f.root.as_str(), f.rel.as_path())).copied());
        Self { files, classes, meta }
    }

    /// Each file under a configured root with its classification.
    pub fn classified(&self) -> impl Iterator<Item = (&FileRow, crate::config::RootKind, &Classified)> {
        self.files.iter().zip(&self.classes).filter_map(|(row, c)| c.as_ref().map(|(kind, c)| (row, *kind, c)))
    }
}

/// Which roots `only` (a `scan ROOT` argument) names, as `scan` and
/// `scan --forget-gone` both take it: any case, but an exact name wins
/// (roots named `Anime` and `anime` in a hand-written config). Every root
/// without one.
pub fn root_picker<'a>(cfg: &Config, only: Option<&'a str>) -> impl Fn(&str) -> bool + 'a {
    let exact = only.is_some_and(|o| cfg.roots.iter().any(|r| r.name == o));
    move |name: &str| only.is_none_or(|o| if exact { o == name } else { o.eq_ignore_ascii_case(name) })
}

/// What [`Ctx::auto_complete`] recorded.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Automated {
    /// Titles of the series completed.
    pub completed: Vec<String>,
    /// Series followed as the next entry of their franchise: their title, and
    /// the completed entry's before them.
    pub followed: Vec<(String, String)>,
    /// Titles of the series whose rewatch was seen to the end.
    pub rewatched: Vec<String>,
}

impl Automated {
    /// Nothing was recorded.
    pub fn is_empty(&self) -> bool {
        self.completed.is_empty() && self.followed.is_empty() && self.rewatched.is_empty()
    }

    /// One line saying what was recorded, for a status message.
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        if !self.completed.is_empty() {
            parts.push(format!("completed: {completed} (all episodes watched)", completed = self.completed.join(", ")));
        }
        if !self.followed.is_empty() {
            let titles: Vec<&str> = self.followed.iter().map(|(t, _)| t.as_str()).collect();
            parts.push(format!("following the next entry: {titles}", titles = titles.join(", ")));
        }
        if !self.rewatched.is_empty() {
            parts.push(format!("rewatched {titles}", titles = self.rewatched.join(", ")));
        }
        format!("✓ {parts}", parts = parts.join(" · "))
    }
}

/// A library with the index and event log it was built from, so rebuilding
/// it after a write reads and classifies nothing again (see [`Ctx::loaded`]).
pub struct Session {
    /// The cached index.
    pub index: Index,
    /// The event log as read.
    pub log: CachedLog,
    /// The library.
    pub lib: Library,
}

impl Session {
    /// Keep events just recorded, without reading the log again.
    pub fn add(&mut self, ctx: &Ctx, recorded: Recorded) {
        ctx.log.merge(&mut self.log, recorded);
    }

    /// Rebuild the library with the events recorded and metadata cached since
    /// (anything recorded but not [`Session::add`]ed is read from the log).
    pub fn rebuild(&mut self, ctx: &Ctx) -> Result<()> {
        ctx.log.refresh(&mut self.log)?;
        self.index.meta = ctx.meta_cache()?;
        self.lib = ctx.migrated_library(&mut self.index, &mut self.log)?;
        Ok(())
    }
}

/// Outcome of scanning one root.
#[derive(Debug)]
pub struct RootScan {
    /// Root name.
    pub root: String,
    /// Counts, if the scan ran.
    pub stats: Result<ScanStats>,
    /// The root itself could not be scanned (not a directory we can reach:
    /// missing, unmounted or inaccessible), as opposed to failing to record
    /// the scan in the database.
    pub offline: bool,
    /// Directories that failed to list.
    pub errors: Vec<String>,
}

impl Ctx {
    /// Load everything from the default locations.
    pub fn load() -> Result<Self> {
        let paths = Paths::resolve(None)?;
        let cfg = Config::load(&paths.config_file)?;
        Self::with_config(cfg)
    }

    /// Build a context from an explicit config.
    pub fn with_config(cfg: Config) -> Result<Self> {
        let paths = Paths::resolve(Some(&cfg))?;
        Self::open(cfg, paths)
    }

    /// Build a context from explicit config and paths (tests, demos).
    pub fn open(cfg: Config, paths: Paths) -> Result<Self> {
        paths.ensure()?;
        let log = EventLog::open(&paths.events_dir, cfg.device_name())?.guarded(&paths.guard_dir, &paths.backups_dir);
        let db = Db::open(&paths.db_file)?;
        Ok(Self { cfg, paths, log, db })
    }

    /// Build the library from cache + events.
    ///
    /// This also makes the mapping of keys from before kana voiced marks were
    /// kept permanent (see `docs/events.md`): it records an alias from each
    /// mapped legacy key that has history to its current key (once; see
    /// [`Library::legacy_aliases`]) and moves metadata cached under legacy
    /// keys to the current ones (see [`Db::rekey_legacy`]).
    ///
    /// Any [`Library::warnings`] are printed to stderr: only the CLI builds the
    /// library this way (the TUI uses [`Ctx::library_completed`] and shows
    /// them itself).
    pub fn library(&self) -> Result<Library> {
        Ok(self.loaded()?.lib)
    }

    /// [`Ctx::library`], with the index and event log it was built from.
    #[expect(clippy::print_stderr, reason = "CLI warnings go to the terminal, not to command output")]
    pub fn loaded(&self) -> Result<Session> {
        let s = self.session()?;
        for w in &s.lib.warnings {
            eprintln!("warning: {w}");
        }
        Ok(s)
    }

    /// [`Ctx::loaded`] without printing the warnings.
    pub fn session(&self) -> Result<Session> {
        let mut index = self.index()?;
        let mut log = self.log.load_cached()?;
        let lib = self.migrated_library(&mut index, &mut log)?;
        Ok(Session { index, log, lib })
    }

    /// The cached index (files and metadata), which only changes on scans and
    /// metadata updates. The files are classified here, once per load.
    pub fn index(&self) -> Result<Index> {
        Ok(Index::new(&self.cfg, self.db.files()?, self.meta_cache()?))
    }

    /// [`Ctx::index`] after a scan: the files that `old` has keep their
    /// classification, so only new ones are parsed. The metadata is read again
    /// (another anipv process may have updated it meanwhile).
    pub fn index_from(&self, old: &Index) -> Result<Index> {
        Ok(Index::with_known(&self.cfg, self.db.files()?, self.meta_cache()?, old))
    }

    /// The metadata part of [`Ctx::index`], for after metadata updates.
    ///
    /// Every match attempt is read, with the current offline database version
    /// (a database without a `lastUpdate` is version `""`): one made with an
    /// older version is not current (see [`crate::library::LastMatch::current`]),
    /// so the series is matched against the newer database again.
    pub fn meta_cache(&self) -> Result<MetaCache> {
        self.db.snapshot(|db| {
            Ok(MetaCache {
                rows: db.all_meta()?,
                attempts: db.match_attempts()?,
                graph: std::sync::Arc::new(Graph {
                    prequels: db.prequels()?,
                    sequels: db.sequels()?,
                    related: db.related()?,
                    media: db.anilist_media()?,
                }),
                anilist_checks: db.anilist_checks()?,
                db_version: db.get_kv(OFFLINE_DB_VERSION)?.unwrap_or_default(),
            })
        })
    }

    /// [`Ctx::migrated_library`], then
    /// [`Ctx::auto_complete`] on it. When anything was completed, the library
    /// is rebuilt from the same events plus the recorded ones. Whatever is
    /// recorded is merged into `log`. Returns the library and the completed
    /// titles; a failure to record them is a [`Library::warnings`] entry.
    pub fn library_completed(&self, index: &mut Index, log: &mut CachedLog) -> Result<(Library, Automated)> {
        let mut lib = self.migrated_library(index, log)?;
        let (recorded, done) = match self.auto_complete(&lib) {
            Ok(x) => x,
            Err(e) => {
                lib.warnings.push(format!("{WRITE_FAILED}: {e:#}"));
                return Ok((lib, Automated::default()));
            }
        };
        if recorded.events.is_empty() {
            return Ok((lib, done));
        }
        self.log.merge(log, recorded);
        let mut rebuilt = Library::build(&self.cfg, log.events(), index);
        rebuilt.warnings = lib.warnings;
        Ok((rebuilt, done))
    }

    /// Build the library from an already loaded index and the events in `log`
    /// (read with [`EventLog::load_cached`] and kept up to date by the
    /// caller), and migrate legacy keys (like [`Ctx::library`]), merging the
    /// aliases it records into `log`.
    ///
    /// Rows moved in the database are moved in `index` too.
    ///
    /// Moving cache rows touches the database only for legacy keys that have
    /// rows in `index` (and writes only when they still have them). If that,
    /// or recording the aliases, fails (e.g. the database is locked), the
    /// library is returned anyway with a message in [`Library::warnings`]: it
    /// already reads those keys and rows as the current ones, and the next
    /// build tries again.
    ///
    /// Log files that could not be read are a warning each, and make the
    /// library a [`Library::partial_history`] (no aliases are recorded then).
    pub fn migrated_library(&self, index: &mut Index, log: &mut CachedLog) -> Result<Library> {
        let mut lib = Library::build(&self.cfg, log.events(), index);
        let mut warnings: Vec<String> =
            log.unreadable().iter().map(|e| format!("event log file left out, it could not be read: {e}")).collect();
        lib.partial_history = !warnings.is_empty();
        let legacy = lib.legacy_keys();
        if !legacy.is_empty() {
            // Under the legacy mapping these aliases change nothing, so the
            // library just built stays as it is, and a failed write (e.g. a
            // read-only events folder) only means the next build tries again.
            match self.log.append(if lib.partial_history { Vec::new() } else { lib.legacy_aliases() }) {
                Ok(recorded) => self.log.merge(log, recorded),
                Err(e) => warnings.push(format!("could not record the current series keys in the event log: {e:#}")),
            }
            // Only keys with rows in the index can have any to move, so
            // rebuilds after the migration don't query for each key.
            let cached: HashSet<&str> = index
                .meta
                .rows
                .iter()
                .map(|m| m.series.as_str())
                .chain(index.meta.attempts.iter().map(|a| a.series.as_str()))
                .collect();
            let pairs: Vec<(&str, &str)> = legacy
                .iter()
                .filter(|(old, _)| cached.contains(old.as_str()))
                .map(|(old, new)| (old.as_str(), new.as_str()))
                .collect();
            if !pairs.is_empty() {
                // The library already reads them as moved; the index reads
                // the moved rows again (if another process hasn't moved them).
                match self.db.rekey_legacy(pairs.iter().copied()) {
                    Ok(0) => {}
                    Ok(_) => match self.meta_cache() {
                        Ok(meta) => index.meta = meta,
                        Err(e) => warnings.push(format!("could not read the moved metadata again: {e:#}")),
                    },
                    Err(e) => {
                        warnings.push(format!("could not move cached metadata to the current series keys: {e:#}"));
                    }
                }
            }
        }
        lib.warnings.extend(warnings);
        Ok(lib)
    }

    /// Split merged-away keys off their series again (with their legacy
    /// spellings, see [`Library::unmerge_events`]), without reading the
    /// event log again: `lib` knows which spellings it names. Returns the
    /// recorded events.
    pub fn unmerge<'a>(&self, lib: &Library, keys: impl IntoIterator<Item = &'a str>) -> Result<Recorded> {
        self.record(keys.into_iter().flat_map(|k| lib.unmerge_events(k)))
    }

    /// Store everything a [`crate::meta::sync`] produced in the cache.
    pub fn store_sync(&self, res: &crate::meta::SyncResult) -> Result<()> {
        let ts = crate::events::now();
        let (rows, attempts, version) = (&res.rows, &res.attempts, res.db_version.as_deref());
        let fetched = crate::index::db::Fetched {
            prequels: &res.prequels,
            sequels: &res.sequels,
            related: &res.related,
            media: &res.media,
            checks: &res.checked,
        };
        self.db.store_sync(rows, attempts, version, &fetched, ts)
    }

    /// Scan all configured roots (or only `only`), calling `progress(root, count)`.
    pub fn scan(&mut self, only: Option<&str>, progress: &(dyn Fn(&str, usize) + Sync)) -> Result<Vec<RootScan>> {
        scan_all(&self.cfg, &mut self.db, only, progress)
    }

    /// Record events for this device. Returns them as recorded.
    pub fn record(&self, bodies: impl IntoIterator<Item = EventBody>) -> Result<Recorded> {
        self.log.append(bodies)
    }

    /// Link a series to an `AniList` id by hand, or unlink it (`None`), and
    /// forget its cached metadata so the next sync fetches it fresh.
    ///
    /// `series` is resolved through `lib` first, so a key held from before a
    /// merge or reload links the series it is now. Returns the recorded events.
    pub fn link(&self, lib: &Library, series: &str, anilist: Option<u64>) -> Result<Recorded> {
        let series = lib.resolve(series).to_string();
        // The cache goes first: it is disposable, so an error here leaves the
        // link unrecorded (and the caller's "not linked" accurate) rather than
        // reporting a failure for a link that is already in the log.
        // Rows cached under a key from before kana voiced marks were kept go
        // too, but only keys that stand for this series: any other is another
        // series' own row.
        for key in lib.spellings(&series) {
            self.db.delete_meta(key)?;
        }
        self.record([match anilist {
            Some(id) => EventBody::Meta { series, anilist: Some(id), episodes: None },
            None => EventBody::Unlink { series },
        }])
    }

    /// Set a series' status. Returns the recorded events. Dropping, skipping
    /// or untracking it ends a rewatch; pausing it keeps your place.
    ///
    /// A status other than completed chosen for a series that is already
    /// finished and all watched (see [`Series::is_all_watched`]; in `lib`,
    /// which is what the user is looking at, so actions need not read
    /// anything again) is kept: it is not auto-completed (see [`Ctx::auto_complete`]) until the status
    /// changes again, so the series can be followed for a rewatch.
    pub fn set_status(
        &self,
        lib: &Library,
        series: &str,
        status: SeriesStatus,
        note: Option<String>,
    ) -> Result<Recorded> {
        let keep = status != SeriesStatus::Completed && lib.get(series).is_some_and(Series::is_all_watched);
        let mut bodies = Vec::new();
        // An entry only on AniList is recorded with its link, so it becomes
        // a series of that anime.
        if let Some(s) = lib.get_any(series).filter(|s| s.remote) {
            if status == SeriesStatus::Untracked {
                bail!("{title} is only on AniList: it is untracked already", title = s.title);
            }
            bodies.push(remote_link(s));
        }
        if matches!(status, SeriesStatus::Dropped | SeriesStatus::Skipped | SeriesStatus::Untracked) {
            bodies.extend(lib.get(series).and_then(rewatch_end));
        }
        bodies.push(EventBody::SeriesStatus { series: series.into(), status, note, auto: false, keep, via: None });
        self.record(bodies)
    }

    /// Mark followed series that are finished and fully watched as completed,
    /// and roll on: follow the entry after the last completed one of each
    /// franchise (see [`Library::franchises`]) when it is on disk and
    /// undecided (untracked), and anipv hasn't followed it before. A followed
    /// entry that is done already is completed in turn, and so on. Nothing
    /// is recorded while part of the history is unreadable (see
    /// [`Library::partial_history`]). Returns the recorded events and what
    /// they did.
    ///
    /// Also ends rewatches with nothing left to see.
    ///
    /// Due after anything that changes watch state, statuses or metadata: the
    /// TUI runs it on every reload ([`Ctx::library_completed`], which also
    /// returns the library with them recorded), the CLI after every command
    /// that writes.
    pub fn auto_complete(&self, lib: &Library) -> Result<(Recorded, Automated)> {
        let mut done = Automated::default();
        let mut bodies = Vec::new();
        if !lib.partial_history {
            for s in lib.series.iter().filter(|s| s.rewatch_over()) {
                bodies.extend(rewatch_end(s));
                done.rewatched.push(s.title.clone());
            }
            // Statuses as they will be once what is decided here is recorded.
            // Over every entry franchise stops name (see `Library::entry`).
            let mut status: Vec<SeriesStatus> = lib.series.iter().chain(&lib.remote).map(|s| s.status).collect();
            let mut by: Vec<SetBy> = lib.series.iter().chain(&lib.remote).map(|s| s.status_by).collect();
            loop {
                let mut changed = false;
                for (i, s) in lib.series.iter().enumerate() {
                    // Followed (with the statuses decided so far) and done.
                    if status[i] == SeriesStatus::Following && s.may_auto_complete() {
                        (status[i], by[i]) = (SeriesStatus::Completed, SetBy::Anipv);
                        done.completed.push(s.title.clone());
                        let what = s.counted_kind().as_str();
                        let note = match s.whole_watched_count() {
                            1 => format!("{what} watched"),
                            n => format!("all {n} {what}s watched"),
                        };
                        bodies.push(status_event(s, SeriesStatus::Completed, note));
                        changed = true;
                    }
                }
                for f in &lib.franchises {
                    // A stop is behind you once its series is completed, or
                    // (a part of one you follow) every item in it is watched,
                    // or only its specials and movies are left: those keep
                    // it followed, not the next entry waiting.
                    let behind = |stop: &crate::franchise::Stop| match status[stop.series] {
                        SeriesStatus::Completed => true,
                        SeriesStatus::Following => {
                            (!stop.items.is_empty() && stop.watched) || lib.entry(stop.series).only_specials_left()
                        }
                        _ => false,
                    };
                    let Some(last) = f.stops.iter().rposition(behind) else { continue };
                    // Entries only on AniList are passed over: S3 on disk
                    // follows S1 without S2.
                    let after = f.stops[last + 1..].iter().find(|stop| !lib.entry(stop.series).remote);
                    let Some(next) = after.map(|stop| stop.series) else { continue };
                    let s = lib.entry(next);
                    // Undecided: not left untracked by the user, nor followed by anipv before.
                    let undecided = status[next] == SeriesStatus::Untracked && by[next] != SetBy::User;
                    if undecided && !s.auto_followed && s.present() {
                        (status[next], by[next]) = (SeriesStatus::Following, SetBy::Anipv);
                        let after = lib.stop_label(&f.stops[last]).to_string();
                        bodies.push(status_event(s, SeriesStatus::Following, format!("next after {after}")));
                        done.followed.push((s.title.clone(), after));
                        changed = true;
                    }
                }
                if !changed {
                    break;
                }
            }
        }
        Ok((self.log.append(bodies)?, done))
    }

    /// Mark items of `s` watched (or unwatched), recording their file names.
    ///
    /// Items already in that state are left alone, so re-marking a range keeps
    /// when you actually watched them. Unwatching clears a resume point too,
    /// and skips items anipv has never heard of. An item named twice is
    /// recorded once. Returns the recorded events, one per item that changed.
    pub fn mark(&self, s: &Series, items: &[ItemKey], watched: bool) -> Result<Recorded> {
        self.record(mark_events(s, items, watched))
    }

    /// Start watching `s` again from the start (see
    /// [`crate::events::Rewatch`]); an error when it can't (see
    /// [`Series::rewatch_refusal`]) or is being rewatched.
    pub fn start_rewatch(&self, s: &Series) -> Result<Recorded> {
        if let Some(progress) = s.rewatch_progress() {
            bail!("{title} is being rewatched already ({progress})", title = s.title);
        }
        if let Some(why) = s.rewatch_refusal() {
            bail!(why);
        }
        self.record([EventBody::Rewatch { series: s.key.clone() }])
    }

    /// End the rewatch of `s`: finished if only specials and movies are
    /// left, else stopped early.
    pub fn end_rewatch(&self, s: &Series) -> Result<Recorded> {
        let end = rewatch_end(s).with_context(|| format!("{title} isn't being rewatched", title = s.title))?;
        self.record([end])
    }

    /// Record a [`CatchUp`] (see [`catch_up`]).
    pub fn catch_up(&self, plan: CatchUp) -> Result<Recorded> {
        self.record(plan.events)
    }
}

/// The event that ends the rewatch of `s`, if there is one.
fn rewatch_end(s: &Series) -> Option<EventBody> {
    s.rewatch.map(|started| EventBody::RewatchEnd { series: s.key.clone(), started, finished: s.rewatch_seen() })
}

/// The events [`Ctx::mark`] records. During a rewatch, they are about it:
/// unwatching leaves what was watched before alone.
pub fn mark_events(s: &Series, items: &[ItemKey], watched: bool) -> Vec<EventBody> {
    let changes = |k: &ItemKey| match (s.item(k), watched) {
        (None, watched) => watched,
        (Some(i), true) => !i.current().is_watched(),
        (Some(i), false) => !matches!(i.current(), WatchState::Unwatched),
    };
    let mut seen = HashSet::new();
    let items: Vec<&ItemKey> = items.iter().filter(|&k| seen.insert(k) && changes(k)).collect();
    items
        .iter()
        .map(|&item| {
            let (series, item, file) =
                (s.key.clone(), item.clone(), s.item(item).and_then(crate::library::Item::file_name));
            if watched {
                EventBody::Watched { series, item, file }
            } else if s.rewatch.is_some() {
                EventBody::RewatchReset { series, item, file }
            } else {
                EventBody::Unwatched { series, item, file }
            }
        })
        .collect()
}

/// What catching up to a series records (see [`catch_up`]).
#[derive(Debug, Clone, PartialEq)]
pub struct CatchUp {
    /// What is caught up, in watch order: the franchise's stops up to the
    /// one named (see [`crate::franchise::Stop`]), or the series alone.
    pub entries: Vec<String>,
    /// Episodes it marks watched.
    pub episodes: usize,
    /// How many of the entries are only on `AniList` (completed with their
    /// link, nothing marked watched): a franchise's chain has its movies and
    /// OVAs too.
    pub remote: usize,
    /// The events to record.
    pub events: Vec<EventBody>,
}

/// Catch up to the series `key`: all of it and everything before it in its
/// franchise (see [`Library::franchises`]); see [`catch_up_to`].
pub fn catch_up(lib: &Library, key: &str) -> Result<CatchUp> {
    let i = lib.index_any(key).with_context(|| format!("no series {key:?}"))?;
    let s = lib.entry(i);
    let Some((f, _)) = lib.franchise_pos(i) else {
        // A series of its own: a franchise of one stop.
        let stop =
            crate::franchise::Stop { series: i, folder: None, items: Vec::new(), watched: false, short: String::new() };
        let alone = crate::franchise::Franchise { name: s.title.clone(), stops: vec![stop] };
        return Ok(catch_up_to(lib, &alone, 0));
    };
    let last = f
        .stops_of(i)
        .last()
        .with_context(|| format!("{title} has no place in {name}", title = s.title, name = f.name))?;
    Ok(catch_up_to(lib, f, last))
}

/// Catch up to stop `pos` of franchise `f`: the stops up to it marked
/// watched (a whole series: the episodes that count toward its total, up to
/// the total when known), a series all of whose stops are among them
/// completed, and one only partly among them followed, so anipv goes on with
/// the stop after it (see [`Ctx::auto_complete`]). Nothing is recorded yet:
/// [`Ctx::catch_up`] does.
pub fn catch_up_to(lib: &Library, f: &crate::franchise::Franchise, pos: usize) -> CatchUp {
    let upto = &f.stops[..=pos.min(f.stops.len().saturating_sub(1))];
    let mut events = Vec::new();
    let (mut episodes, mut remote) = (0, 0);
    for i in f.series().into_iter().filter(|i| upto.iter().any(|s| s.series == *i)) {
        let s = lib.entry(i);
        // Completed with nothing on disk or in history (an entry only on
        // AniList caught up before): nothing to mark.
        if s.items.is_empty() && s.status == SeriesStatus::Completed {
            continue;
        }
        if s.remote {
            // Nothing on disk or watched here: its link and status only.
            remote += 1;
            events.push(remote_link(s));
            events.push(EventBody::status_via(
                s.key.clone(),
                SeriesStatus::Completed,
                crate::events::StatusVia::CatchUp,
            ));
            continue;
        }
        let mine: Vec<&crate::franchise::Stop> = upto.iter().filter(|stop| stop.series == i).collect();
        let items: Vec<ItemKey> = if s.rewatch.is_some() {
            // Seen before; the rewatch goes on where it is.
            Vec::new()
        } else if mine.iter().any(|stop| stop.items.is_empty()) {
            whole_series_items(s)
        } else {
            mine.iter().flat_map(|stop| stop.items.iter().cloned()).collect()
        };
        let marks = mark_events(s, &items, true);
        episodes += marks.len();
        events.extend(marks);
        let all = f.stops_of(i).all(|n| n <= pos);
        let status = match (all, s.status) {
            (true, SeriesStatus::Completed) | (false, SeriesStatus::Following | SeriesStatus::Completed) => None,
            (true, _) => Some(SeriesStatus::Completed),
            (false, _) => Some(SeriesStatus::Following),
        };
        if let Some(status) = status {
            events.push(EventBody::status_via(s.key.clone(), status, crate::events::StatusVia::CatchUp));
        }
    }
    let entries = upto.iter().map(|stop| lib.stop_label(stop).to_string()).collect();
    CatchUp { entries, episodes, remote, events }
}

/// The link that makes an entry only on `AniList` (see
/// [`Library::remote`]) a series of its anime, once a status is recorded.
fn remote_link(s: &Series) -> EventBody {
    EventBody::Meta { series: s.key.clone(), anilist: s.anilist_id(), episodes: None }
}

/// A status change of `s` anipv makes on its own (`auto`), saying why.
fn status_event(s: &Series, status: SeriesStatus, note: String) -> EventBody {
    EventBody::status_auto(s.key.clone(), status, Some(note))
}

/// Everything that counts toward a series' total: its items that do, and
/// episodes up to the total when it is known.
fn whole_series_items(s: &Series) -> Vec<ItemKey> {
    let mut items: Vec<ItemKey> = s.counted_items().map(|i| i.key.clone()).collect();
    // Movies and specials have no numbers to fill in.
    if s.counted_kind() != ItemKind::Episode {
        return items;
    }
    // Numbered from 1 up to the total: the episodes not on disk too. A season
    // numbered on from the last (13–24 of a 12-episode season) has no 1–12.
    let total = s.total().unwrap_or(0);
    if s.episodes().filter_map(|i| i.key.ep).all(|ep| ep.whole() <= total) {
        items.extend((1..=total).map(|n| ItemKey::episode(EpNo::new(n))));
    }
    items
}

/// Scan configured roots into `db` (usable from a background thread with its own connection).
pub fn scan_all(
    cfg: &Config,
    db: &mut Db,
    only: Option<&str>,
    progress: &(dyn Fn(&str, usize) + Sync),
) -> Result<Vec<RootScan>> {
    if cfg.roots.is_empty() {
        bail!("no media roots configured; run `anipv init` first");
    }
    let names: Vec<&str> = cfg.roots.iter().map(|r| r.name.as_str()).collect();
    let picked = root_picker(cfg, only);
    db.retain_roots(&names)?;
    let mut out = Vec::new();
    for root in &cfg.roots {
        if !picked(&root.name) {
            continue;
        }
        let ts = crate::events::now();
        let res = scan_root(cfg, root, &|n| progress(&root.name, n));
        let offline = res.is_err();
        let (stats, errors) = match res {
            Ok(r) => {
                let complete = r.complete();
                (db.apply_scan(&root.name, &r.files, ts, complete, &r.base, r.mounted), r.errors)
            }
            Err(e) => (Err(e), Vec::new()),
        };
        // An unreachable root was looked at too (see `index_fresh`); a scan
        // that could not be stored was not. Failing to remember it only
        // costs the TUI a scan on start, so it doesn't fail the scan.
        if offline || stats.is_ok() {
            let tried = ScanTry { at: ts, offline, fingerprint: scan_fingerprint(cfg, root) };
            let _ = db.set_scan_tried(&root.name, &tried);
        }
        out.push(RootScan { root: root.name.clone(), stats, offline, errors });
    }
    if let (Some(o), true) = (only, out.is_empty()) {
        bail!("no root named {o:?} (roots: {names})", names = names.join(", "));
    }
    Ok(out)
}

/// What the index knows about how recent it is (see [`index_fresh`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FreshIndex {
    /// When the root looked at longest ago was last looked at.
    pub oldest: i64,
    /// Roots that could not be reached then.
    pub offline_roots: Vec<String>,
}

/// What a scan of `root` depends on: its folder and the folders left out.
/// A scan made with others (the config changed since) says nothing about
/// what a scan now would find.
pub fn scan_fingerprint(cfg: &Config, root: &crate::config::Root) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (root.resolved(), &cfg.ignore_dirs).hash(&mut h);
    format!("{h:016x}", h = h.finish())
}

/// Whether every configured root was looked at (scanned, or found
/// unreachable) within `scan_fresh_for` minutes of `now`, as configured now
/// (see [`scan_fingerprint`]), and the index holds no files of roots no
/// longer configured, so that the TUI can do without a scan on start; `None`
/// if not, or if that is turned off.
pub fn index_fresh(cfg: &Config, db: &Db, now: i64) -> Result<Option<FreshIndex>> {
    let window = i64::try_from(cfg.scan_fresh_for.saturating_mul(60)).unwrap_or(i64::MAX);
    if window == 0 || cfg.roots.is_empty() {
        return Ok(None);
    }
    // A scan forgets them (see `Db::retain_roots`).
    if db.indexed_roots()?.iter().any(|r| !cfg.roots.iter().any(|c| &c.name == r)) {
        return Ok(None);
    }
    let mut fresh = FreshIndex { oldest: now, offline_roots: Vec::new() };
    for root in &cfg.roots {
        let Some(tried) = db.scan_tried(&root.name)? else { return Ok(None) };
        // One from the future (the clock was ahead then) says nothing.
        if !(0..window).contains(&now.saturating_sub(tried.at)) || tried.fingerprint != scan_fingerprint(cfg, root) {
            return Ok(None);
        }
        fresh.oldest = fresh.oldest.min(tried.at);
        if tried.offline {
            fresh.offline_roots.push(root.name.clone());
        }
    }
    Ok(Some(fresh))
}

/// Roots that could not be reached when they were last looked at.
pub fn offline_roots(cfg: &Config, db: &Db) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for root in &cfg.roots {
        if db.scan_tried(&root.name)?.is_some_and(|t| t.offline) {
            out.push(root.name.clone());
        }
    }
    Ok(out)
}

/// One entry in a play queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueEntry {
    /// Series key.
    pub series: String,
    /// Item to play.
    pub item: ItemKey,
    /// File chosen for it.
    pub file: PathBuf,
}

impl Ctx {
    /// mpv files for a queue, resuming started items (with `resume`; else
    /// all from the beginning).
    ///
    /// Each file is played once, even if the queue holds several of its
    /// episodes (multi-episode files): watching it marks all of them.
    pub fn play_files(&self, lib: &Library, queue: &[QueueEntry], resume: bool) -> Vec<PlayFile> {
        let mut seen = HashSet::new();
        queue
            .iter()
            .filter(|q| seen.insert(&q.file))
            .map(|q| {
                let start = if resume {
                    lib.get(&q.series).and_then(|s| s.item(&q.item)).and_then(|i| i.current().resume_at())
                } else {
                    None
                };
                PlayFile { path: q.file.clone(), start }
            })
            .collect()
    }

    /// Fresh IPC socket path for a new mpv instance (its directory is created
    /// by [`Paths::ensure`]). When that path is too long for a Unix socket, it
    /// is in a private `anipv-<uid>` directory in the temporary directory (or
    /// `/tmp`) instead.
    pub fn socket_path(&self) -> PathBuf {
        let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
        let name = format!("anipv-{id}-{n}.sock", id = std::process::id());
        let path = self.paths.runtime_dir.join(&name);
        if fits_socket_path(&path) {
            return path;
        }
        short_socket_dir(&self.paths.runtime_dir, &name).map_or(path, |dir| dir.join(name))
    }

    /// What a finished file means for the watch log (see [`outcome`]), by the
    /// configured threshold.
    pub fn outcome(&self, pos: f64, furthest: f64, dur: Option<f64>, eof: bool) -> Outcome {
        outcome(pos, furthest, dur, eof, self.cfg.watched_threshold)
    }

    /// Record the outcome of a finished file, merging what is recorded into
    /// `log`. Returns a label for what was played (see [`Library::label`]).
    pub fn record_playback(&self, lib: &Library, log: &mut CachedLog, path: &Path, out: Outcome) -> Result<String> {
        let (series, items) = lib.identify(&self.cfg, path);
        let file = Some(crate::library::file_name_lossy(path)).filter(|f| !f.is_empty());
        let recorded = self.record(items.iter().filter_map(|i| {
            let (series, item, file) = (series.clone(), i.clone(), file.clone());
            match out {
                Outcome::Watched => Some(EventBody::Watched { series, item, file }),
                Outcome::Partial { pos, dur } => Some(EventBody::Progress { series, item, pos, dur, file }),
                Outcome::Nothing => None,
            }
        }))?;
        self.log.merge(log, recorded);
        Ok(lib.label(&series, &items))
    }
}

/// A new-episode message claimed by [`Ctx::claim_new_episodes`].
#[derive(Debug)]
pub struct Announcement {
    /// What to say (`Frieren: ep 7 is on disk`, say).
    pub message: String,
    /// The series.
    series: String,
    /// Its mark before the claim, put back by [`Ctx::unclaim`].
    before: EpNo,
    /// Its mark after the claim.
    claimed: EpNo,
}

impl Ctx {
    /// Move each series' mark up to its highest episode on disk, and return
    /// what to announce: followed series with unwatched episodes on disk
    /// numbered past their mark.
    ///
    /// Marks move for every series, whatever its status and whether anything
    /// is announced, so a series followed again or announcements turned on
    /// later don't announce what came meanwhile. A series seen for the first
    /// time (the first run, a rebuilt index) only gets its mark: what is on
    /// disk already is never announced. All in one transaction, so two
    /// updates at once don't both claim an episode. Refused while part of the
    /// event log can't be read: what is watched isn't known then.
    pub fn claim_new_episodes(&self, lib: &Library) -> Result<Vec<Announcement>> {
        if lib.partial_history {
            bail!("not checked, part of the event log can't be read");
        }
        self.db.atomically(|db| {
            let marks = db.notified_marks()?;
            let mut claimed = Vec::new();
            for s in &lib.series {
                let Some(latest) = s.latest_on_disk() else { continue };
                let mark = marks.get(&s.key).copied();
                if mark.is_some_and(|m| latest <= m) {
                    continue;
                }
                if let Some(before) = mark
                    && s.status == SeriesStatus::Following
                    && let Some(message) = new_episode_message(s, before)
                {
                    claimed.push(Announcement { message, series: s.key.clone(), before, claimed: latest });
                }
                db.set_notified_mark(&s.key, latest)?;
            }
            Ok(claimed)
        })
    }

    /// Put back the mark of an announcement that couldn't be made, so the
    /// next update claims it again (unless another update moved it on).
    pub fn unclaim(&self, a: &Announcement) -> Result<()> {
        self.db.restore_notified_mark(&a.series, a.claimed, a.before)
    }
}

/// What to say about `s`'s unwatched episodes on disk numbered past `seen`:
/// `Frieren: ep 7 is on disk`, `Frieren: 3 new (ep 5–7)`, or with gaps
/// `Frieren: 2 new (ep 5, 7)`. `None` when there are none (watched already).
fn new_episode_message(s: &Series, seen: EpNo) -> Option<String> {
    let eps = s.unwatched_on_disk_after(seen);
    let (title, n) = (&s.title, eps.len());
    let (first, last) = (eps.first()?, eps.last()?);
    let run = eps.iter().all(|e| e.is_whole()) && eps.windows(2).all(|w| w[1] == w[0].plus(1));
    Some(match n {
        1 => format!("{title}: ep {first} is on disk"),
        _ if run => format!("{title}: {n} new (ep {first}–{last})"),
        _ => {
            let shown: Vec<String> = eps.iter().take(5).map(ToString::to_string).collect();
            let more = if n > 5 { ", …" } else { "" };
            format!("{title}: {n} new (ep {shown}{more})", shown = shown.join(", "))
        }
    })
}

/// Queue entries for up to `n` new episodes of `s`, skipping items for which `skip` is true.
pub fn queue_new(s: &Series, n: usize, skip: impl Fn(&ItemKey) -> bool) -> Vec<QueueEntry> {
    s.queue_candidates(n, skip)
        .into_iter()
        .map(|(item, file)| QueueEntry { series: s.key.clone(), item, file })
        .collect()
}

/// Find a series by key, exact title, or fuzzy match on title/key/aliases.
pub fn find_series<'a>(lib: &'a Library, query: &str) -> Result<&'a Series> {
    if let Some(s) = lib.get(query) {
        return Ok(s);
    }
    let key = crate::identity::series_key(query);
    if let Some(s) = lib.get(&key) {
        return Ok(s);
    }
    let ranked = fuzzy_rank(lib.series.iter(), query, |s| s.search_text().into());
    let Some(&(_, best_score)) = ranked.first() else { bail!("no series matches {query:?}") };
    // Equally good matches: prefer a series you follow or have watched over,
    // say, a new season sitting untouched in the inbox.
    let tied: Vec<&Series> = ranked.iter().take_while(|(_, s)| *s == best_score).map(|(s, _)| *s).collect();
    let rank = |s: &Series| (s.status == SeriesStatus::Following, s.engaged());
    let top = tied.iter().map(|s| rank(s)).max().unwrap_or_default();
    let best: Vec<&Series> = tied.into_iter().filter(|s| rank(s) == top).collect();
    if let [one] = best[..] {
        Ok(one)
    } else {
        // Name the candidates that actually tied, not just the top of the ranking.
        let names: Vec<_> = best.iter().take(5).map(|s| s.title.as_str()).collect();
        bail!("{query:?} is ambiguous: {names}", names = names.join(", "))
    }
}

/// Rank items by fuzzy match score (best first); non-matches are dropped.
///
/// The matcher (and its scratch memory) is kept per thread between calls, so
/// ranking on every keystroke does not set one up each time.
pub fn fuzzy_rank<'a, T>(
    items: impl Iterator<Item = &'a T>,
    query: &str,
    text: impl Fn(&T) -> Cow<'_, str>,
) -> Vec<(&'a T, u32)>
where
    T: 'a,
{
    use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
    use nucleo_matcher::{Config as MConfig, Matcher, Utf32Str};
    thread_local! {
        // Taken out while in use, so a `text` that ranks something itself
        // just gets a fresh matcher instead of a borrow panic.
        static MATCHER: std::cell::Cell<Option<Matcher>> = const { std::cell::Cell::new(None) };
    }
    let mut matcher = MATCHER.take().unwrap_or_else(|| Matcher::new(MConfig::DEFAULT));
    let pattern = Pattern::parse(query, CaseMatching::Ignore, Normalization::Smart);
    let mut buf = Vec::new();
    let mut out: Vec<(&T, u32)> = items
        .filter_map(|it| {
            let t = text(it);
            pattern.score(Utf32Str::new(&t, &mut buf), &mut matcher).map(|s| (it, s))
        })
        .collect();
    MATCHER.set(Some(matcher));
    out.sort_by_key(|x| std::cmp::Reverse(x.1));
    out
}

/// Parse `"7"`, `"1-3"`, `"5,7"` into episode keys.
pub fn parse_episode_list(spec: &str) -> Result<Vec<ItemKey>> {
    let mut out = Vec::new();
    for part in spec.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        match part.split_once('-') {
            Some((a, b)) => {
                let a: u32 = a.trim().parse().context("bad range start")?;
                let b: u32 = b.trim().parse().context("bad range end")?;
                if b < a || b - a > 5000 || b > EpNo::MAX {
                    bail!("bad range {part}");
                }
                out.extend((a..=b).map(|n| ItemKey::episode(EpNo::new(n))));
            }
            None => out.push(ItemKey::episode(part.parse().map_err(anyhow::Error::msg)?)),
        }
    }
    // `1-3,2` names episode 2 once: no duplicate events, and counts stay right.
    let mut seen = HashSet::new();
    out.retain(|k| seen.insert(k.clone()));
    Ok(out)
}

/// Longest IPC socket path used as is: a Unix socket address holds 104 to 108
/// bytes depending on the platform.
const MAX_SOCKET_PATH: usize = 100;

/// Whether `path` is short enough for a Unix socket address.
fn fits_socket_path(path: &Path) -> bool {
    path.as_os_str().len() <= MAX_SOCKET_PATH
}

/// The temporary directory, or `/tmp` when `rel` in it would be too long a
/// socket path (a deep `TMPDIR`).
pub(crate) fn socket_temp_dir(rel: &Path) -> PathBuf {
    let tmp = std::env::temp_dir();
    if fits_socket_path(&tmp.join(rel)) { tmp } else { PathBuf::from("/tmp") }
}

/// A short private directory for the IPC socket `name`: `anipv-<uid>` in
/// [`socket_temp_dir`], created with mode 0700. `None` if it can't be
/// created or isn't private (a symlink, another user's, not mode 0700).
fn short_socket_dir(runtime_dir: &Path, name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    let uid = std::fs::metadata(runtime_dir).ok()?.uid();
    let sub = PathBuf::from(format!("anipv-{uid}"));
    let dir = socket_temp_dir(&sub.join(name)).join(sub);
    // Already existing is fine if it passes the checks below.
    let _ = std::fs::DirBuilder::new().mode(0o700).create(&dir);
    let m = std::fs::symlink_metadata(&dir).ok()?;
    (m.is_dir() && m.uid() == uid && m.mode() & 0o777 == 0o700).then_some(dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::EpNo;

    /// `scan ROOT` (and `--forget-gone`) names a root in any case, an exact
    /// name first.
    #[test]
    fn roots_are_picked_exactly_first() {
        use crate::config::{Root, RootKind};
        let cfg = Config {
            roots: vec![Root::test("Anime", "/a", RootKind::Archive), Root::test("anime", "/b", RootKind::Archive)],
            ..Config::default()
        };
        let picked = |only| ["Anime", "anime"].into_iter().filter(|n| root_picker(&cfg, only)(n)).collect::<Vec<_>>();
        assert_eq!(picked(Some("anime")), ["anime"]);
        assert_eq!(picked(Some("ANIME")), ["Anime", "anime"]);
        assert_eq!(picked(None), ["Anime", "anime"]);
    }

    #[test]
    fn episode_lists() {
        let e = |n| ItemKey::episode(EpNo::new(n));
        assert_eq!(parse_episode_list("7").unwrap(), vec![e(7)]);
        assert_eq!(parse_episode_list("1-3, 5").unwrap(), vec![e(1), e(2), e(3), e(5)]);
        assert_eq!(parse_episode_list("1-3,2,1").unwrap(), vec![e(1), e(2), e(3)], "each episode once");
        assert_eq!(parse_episode_list("12.5").unwrap(), vec![ItemKey::episode("12.5".parse().unwrap())]);
        assert!(parse_episode_list("3-1").is_err());
        assert!(parse_episode_list("x").is_err());
        assert!(parse_episode_list("500000000").is_err());
        assert!(parse_episode_list("400000000-400000001").is_err());
    }

    #[test]
    fn opening_creates_all_directories() {
        let dir = tempfile::tempdir().unwrap();
        let mut paths = Paths::under(dir.path());
        paths.runtime_dir = dir.path().join("not/yet/there");
        let ctx = Ctx::open(Config::default(), paths).unwrap();
        assert!(ctx.socket_path().parent().unwrap().is_dir());
        assert!(ctx.paths.cache_dir.is_dir());
    }

    /// Regression: a socket path too long for a Unix socket address (a deep
    /// `XDG_RUNTIME_DIR` or cache directory) moves to a short directory.
    #[test]
    fn long_socket_paths_are_not_used() {
        let p = |n: usize| PathBuf::from(format!("/{name}", name = "x".repeat(n - 1)));
        assert!(fits_socket_path(&p(30)));
        assert!(fits_socket_path(&p(MAX_SOCKET_PATH)));
        assert!(!fits_socket_path(&p(MAX_SOCKET_PATH + 1)));
        // Too deep for the temporary directory: `/tmp`.
        assert_eq!(socket_temp_dir(Path::new(&"x".repeat(MAX_SOCKET_PATH))), Path::new("/tmp"));
    }

    /// A scan's new index has the metadata written since the old one was
    /// read, by this process or another.
    #[test]
    fn index_from_reads_the_metadata_again() {
        let (_dir, ctx) = crate::demo::ctx();
        let old = ctx.index().unwrap();
        assert!(old.meta.attempts.is_empty());
        let attempt = MatchAttempt {
            series: "yuru camp".into(),
            db_version: "v1".into(),
            at: 1,
            result: crate::index::db::MatchResult::None,
        };
        ctx.db.put_match_results(&[], &[attempt]).unwrap();
        let new = ctx.index_from(&old).unwrap();
        assert_eq!(new.meta.attempts.len(), 1);
        assert_eq!(new.classified().count(), old.classified().count());
    }

    /// A link a title search made is kept across database versions (unlike
    /// "no match" attempts, which are matched again).
    #[test]
    fn search_links_outlive_the_database_version() {
        let (_dir, ctx) = crate::demo::ctx();
        let row = SeriesMeta { series: "a".into(), anilist: Some(5), search_linked: true, ..SeriesMeta::default() };
        ctx.db.put_metas(std::slice::from_ref(&row)).unwrap();
        ctx.db.set_kv(OFFLINE_DB_VERSION, "2026-10").unwrap();
        assert!(ctx.index().unwrap().meta.rows.contains(&row));
    }

    /// Every attempt is read, and is current only under the offline database
    /// version it was made with (`""` for none on record): a newer database
    /// matches the series again.
    #[test]
    fn attempts_are_current_under_their_own_version() {
        use crate::index::db::MatchResult;
        let (_dir, ctx) = crate::demo::ctx();
        let attempt = |series: &str, version: &str| MatchAttempt {
            series: series.into(),
            db_version: version.into(),
            at: 1,
            result: MatchResult::None,
        };
        ctx.db.put_match_results(&[], &[attempt("yuru camp", "2026-07"), attempt("one piece", "")]).unwrap();
        let current = |key| ctx.library().unwrap().get(key).unwrap().last_match.unwrap().current;
        assert_eq!(ctx.index().unwrap().meta.attempts.len(), 2);
        assert!(!current("yuru camp") && current("one piece"), "no version on record: \"\"");
        ctx.db.set_kv(OFFLINE_DB_VERSION, "2026-07").unwrap();
        assert!(current("yuru camp") && !current("one piece"));
        ctx.db.set_kv(OFFLINE_DB_VERSION, "2026-10").unwrap();
        assert!(!current("yuru camp"), "a newer database re-matches");
    }

    #[test]
    fn finished_and_fully_watched_series_complete_once() {
        let (_dir, ctx) = crate::demo::ctx();
        // Yuru Camp: 12 episodes, finished airing (demo metadata).
        let lib = ctx.library().unwrap();
        let yc = lib.get("yuru camp").unwrap();
        ctx.set_status(&ctx.library().unwrap(), "yuru camp", SeriesStatus::Following, None).unwrap();
        ctx.mark(yc, &parse_episode_list("1-11").unwrap(), true).unwrap();
        assert!(ctx.auto_complete(&ctx.library().unwrap()).unwrap().1.is_empty(), "one episode left");

        let lib = ctx.library().unwrap();
        ctx.mark(lib.get("yuru camp").unwrap(), &parse_episode_list("12").unwrap(), true).unwrap();
        assert_eq!(ctx.auto_complete(&ctx.library().unwrap()).unwrap().1.completed, vec!["Yuru Camp"]);
        let lib = ctx.library().unwrap();
        let yc = lib.get("yuru camp").unwrap();
        assert_eq!(yc.status, SeriesStatus::Completed);
        assert_eq!(yc.note.as_deref(), Some("all 12 episodes watched"));

        // The user puts it back to following: anipv doesn't override that.
        ctx.set_status(&ctx.library().unwrap(), "yuru camp", SeriesStatus::Following, None).unwrap();
        assert!(ctx.auto_complete(&ctx.library().unwrap()).unwrap().1.is_empty());
        assert_eq!(ctx.library().unwrap().get("yuru camp").unwrap().status, SeriesStatus::Following);
    }

    /// A status chosen once the series is finished and fully watched stays:
    /// it is not completed again, so it can be followed for a rewatch.
    #[test]
    fn status_chosen_on_a_finished_series_is_not_overridden() {
        let (_dir, ctx) = crate::demo::ctx();
        let lib = ctx.library().unwrap();
        ctx.mark(lib.get("yuru camp").unwrap(), &parse_episode_list("1-12").unwrap(), true).unwrap();
        for status in [SeriesStatus::Following, SeriesStatus::Paused, SeriesStatus::Following] {
            ctx.set_status(&ctx.library().unwrap(), "yuru camp", status, None).unwrap();
            assert!(ctx.auto_complete(&ctx.library().unwrap()).unwrap().1.is_empty());
            assert_eq!(ctx.library().unwrap().get("yuru camp").unwrap().status, status);
        }
        let events = ctx.log.load_all().unwrap().events;
        let kept = |e: &crate::events::Event| matches!(e.body, EventBody::SeriesStatus { keep: true, .. });
        assert_eq!(events.iter().filter(|e| kept(e)).count(), 3);
        // Choosing a status again while it is not finished is not "keeping": it
        // completes when it is finished (the series is back to following).
        let lib = ctx.library().unwrap();
        ctx.mark(lib.get("yuru camp").unwrap(), &parse_episode_list("12").unwrap(), false).unwrap();
        ctx.set_status(&ctx.library().unwrap(), "yuru camp", SeriesStatus::Following, None).unwrap();
        let lib = ctx.library().unwrap();
        ctx.mark(lib.get("yuru camp").unwrap(), &parse_episode_list("12").unwrap(), true).unwrap();
        assert_eq!(ctx.auto_complete(&ctx.library().unwrap()).unwrap().1.completed, vec!["Yuru Camp"]);
        // Completing is not "keeping".
        ctx.set_status(&ctx.library().unwrap(), "yuru camp", SeriesStatus::Completed, None).unwrap();
        assert_eq!(ctx.log.load_all().unwrap().events.iter().filter(|e| kept(e)).count(), 3);
    }

    /// An event log file that can't be read is a warning, and nothing is
    /// completed automatically from the rest of the history: the missing
    /// part may hold a status chosen since. Once readable, all is as usual.
    #[test]
    fn an_unreadable_log_file_is_a_warning_and_completes_nothing() {
        use std::os::unix::fs::PermissionsExt as _;
        let (_dir, ctx) = crate::demo::ctx();
        let lib = ctx.library().unwrap();
        ctx.set_status(&lib, "yuru camp", SeriesStatus::Following, None).unwrap();
        ctx.mark(lib.get("yuru camp").unwrap(), &parse_episode_list("1-12").unwrap(), true).unwrap();
        let other = ctx.paths.events_dir.join("laptop.jsonl");
        std::fs::write(&other, "").unwrap();
        std::fs::set_permissions(&other, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::File::open(&other).is_ok() {
            return; // Running as root: nothing is unreadable.
        }
        let lib = ctx.library().unwrap();
        assert!(lib.partial_history, "{warnings:?}", warnings = lib.warnings);
        assert!(lib.warnings.iter().any(|w| w.contains("laptop.jsonl")), "{warnings:?}", warnings = lib.warnings);
        assert!(ctx.auto_complete(&lib).unwrap().1.is_empty());
        let (lib, done) =
            ctx.library_completed(&mut ctx.index().unwrap(), &mut ctx.log.load_cached().unwrap()).unwrap();
        assert!(done.is_empty() && lib.get("yuru camp").unwrap().status == SeriesStatus::Following);

        std::fs::set_permissions(&other, std::fs::Permissions::from_mode(0o644)).unwrap();
        let lib = ctx.library().unwrap();
        assert!(!lib.partial_history && lib.warnings.is_empty(), "{warnings:?}", warnings = lib.warnings);
        assert_eq!(ctx.auto_complete(&lib).unwrap().1.completed, vec!["Yuru Camp"]);
    }

    #[test]
    fn marking_an_item_twice_records_it_once() {
        let (_dir, ctx) = crate::demo::ctx();
        let ep = ItemKey::episode(EpNo::new(11));
        ctx.mark(ctx.library().unwrap().get("yuru camp").unwrap(), std::slice::from_ref(&ep), false).unwrap();
        let before = ctx.log.load_all().unwrap().events.len();
        let lib = ctx.library().unwrap();
        assert_eq!(ctx.mark(lib.get("yuru camp").unwrap(), &[ep.clone(), ep], true).unwrap().events.len(), 1);
        assert_eq!(ctx.log.load_all().unwrap().events.len(), before + 1);
    }

    /// The TUI's reload: completing rebuilds from the events already loaded
    /// plus the recorded ones, the same library a fresh build gives.
    #[test]
    fn library_completed_rebuilds_with_the_completions() {
        let (_dir, ctx) = crate::demo::ctx();
        let lib = ctx.library().unwrap();
        ctx.set_status(&ctx.library().unwrap(), "yuru camp", SeriesStatus::Following, None).unwrap();
        ctx.mark(lib.get("yuru camp").unwrap(), &parse_episode_list("1-12").unwrap(), true).unwrap();
        let mut index = ctx.index().unwrap();
        let mut log = ctx.log.load_cached().unwrap();
        let (lib, done) = ctx.library_completed(&mut index, &mut log).unwrap();
        assert_eq!(done.completed, vec!["Yuru Camp"]);
        assert_eq!(lib.get("yuru camp").unwrap().status, SeriesStatus::Completed);
        let fresh = ctx.migrated_library(&mut index, &mut ctx.log.load_cached().unwrap()).unwrap();
        let summary =
            |l: &Library| -> Vec<_> { l.series.iter().map(|s| (s.key.clone(), s.status, s.note.clone())).collect() };
        assert_eq!(summary(&lib), summary(&fresh));
        let (_, done) = ctx.library_completed(&mut index, &mut log).unwrap();
        assert!(done.is_empty(), "once");
    }

    /// Add video files to the demo's first root (Downloads) and scan them.
    fn add_downloads(ctx: &mut Ctx, names: &[&str]) {
        for name in names {
            std::fs::write(ctx.cfg.roots[0].path.join(name), "").unwrap();
        }
        ctx.scan(None, &|_, _| {}).unwrap();
    }

    /// The items up next in series `key`, as they are described.
    fn up_next_items(ctx: &Ctx, key: &str) -> Vec<String> {
        ctx.library().unwrap().get(key).unwrap().new_episodes().iter().map(|i| i.key.describe()).collect()
    }

    /// OVAs are up next after the episodes (extras never), and the series
    /// isn't completed before they are watched, or gone.
    #[test]
    fn specials_are_up_next_after_the_episodes() {
        let (_dir, mut ctx) = crate::demo::ctx();
        add_downloads(
            &mut ctx,
            &["[G] Yuru Camp - OVA 1.mkv", "[G] Yuru Camp - OVA 2.mkv", "[G] Yuru Camp - NCOP.mkv"],
        );
        let lib = ctx.library().unwrap();
        ctx.set_status(&lib, "yuru camp", SeriesStatus::Following, None).unwrap();
        ctx.mark(lib.get("yuru camp").unwrap(), &parse_episode_list("1-11").unwrap(), true).unwrap();
        assert_eq!(up_next_items(&ctx, "yuru camp"), ["12", "ova 01", "ova 02"]);

        let mark = |n: usize| {
            let lib = ctx.library().unwrap();
            let s = lib.get("yuru camp").unwrap();
            let next: Vec<ItemKey> = s.new_episodes().iter().take(n).map(|i| i.key.clone()).collect();
            ctx.mark(s, &next, true).unwrap();
            ctx.auto_complete(&ctx.library().unwrap()).unwrap().1.completed
        };
        assert!(mark(1).is_empty(), "the OVAs are left");
        assert_eq!(up_next_items(&ctx, "yuru camp"), ["ova 01", "ova 02"]);
        assert!(mark(1).is_empty(), "one OVA is left");
        assert_eq!(mark(1), ["Yuru Camp"]);
    }

    /// An entry with only OVAs left doesn't hold up the next one.
    #[test]
    fn specials_left_do_not_hold_up_the_franchise() {
        let (_dir, mut ctx) = crate::demo::ctx();
        add_downloads(&mut ctx, &["[G] Nisemonogatari - OVA 1.mkv"]);
        let lib = ctx.library().unwrap();
        ctx.mark(lib.get("nisemonogatari").unwrap(), &parse_episode_list("1-11").unwrap(), true).unwrap();
        let (_, done) = ctx.auto_complete(&ctx.library().unwrap()).unwrap();
        assert!(done.completed.is_empty(), "{done:?}");
        assert_eq!(done.followed, vec![("Nekomonogatari".to_string(), "Nisemonogatari".to_string())]);
        assert!(ctx.auto_complete(&ctx.library().unwrap()).unwrap().1.is_empty(), "settled");
    }

    /// A rewatch: from the first episode, next to a history and status it
    /// leaves alone, until the last episode ends it and counts it.
    #[test]
    fn rewatching_a_finished_series() {
        let (_dir, ctx) = crate::demo::ctx();
        let key = "cowboy bebop";
        let get = || ctx.library().unwrap().get(key).unwrap().clone();
        let before = get();
        assert!(ctx.end_rewatch(&before).is_err(), "nothing to end");
        ctx.start_rewatch(&before).unwrap();
        assert!(ctx.start_rewatch(&get()).is_err(), "one at a time");
        let up_next = || ctx.library().unwrap().up_next(false).iter().any(|s| s.key == key);
        assert!(up_next());
        ctx.mark(&get(), &parse_episode_list("1-5").unwrap(), true).unwrap();
        let s = get();
        assert_eq!(s.rewatch_progress().unwrap(), "↻ 5/26");
        assert_eq!((s.progress(), s.new_count(), s.status), ("26/26".into(), 21, SeriesStatus::Completed));
        assert_eq!(s.next_up().unwrap().key, ItemKey::episode(EpNo::new(6)));
        assert!(s.items.iter().zip(&before.items).all(|(now, then)| now.state == then.state));
        // Taking back a mark, and catching up, are about the rewatch and not.
        ctx.mark(&s, &parse_episode_list("5").unwrap(), false).unwrap();
        assert_eq!((get().rewatch_progress().unwrap(), get().progress()), ("↻ 4/26".into(), "26/26".into()));
        assert!(catch_up(&ctx.library().unwrap(), key).unwrap().events.is_empty());
        ctx.mark(&get(), &parse_episode_list("5-25").unwrap(), true).unwrap();
        assert!(ctx.auto_complete(&ctx.library().unwrap()).unwrap().1.is_empty(), "one left");
        ctx.mark(&get(), &parse_episode_list("26").unwrap(), true).unwrap();
        let done = ctx.auto_complete(&ctx.library().unwrap()).unwrap().1;
        assert_eq!((done.rewatched.len(), done.completed.len(), done.followed.len()), (1, 0, 0));
        let s = get();
        assert_eq!((s.rewatched, s.rewatch, s.status), (1, None, SeriesStatus::Completed));
        assert!(!up_next());
        assert!(ctx.auto_complete(&ctx.library().unwrap()).unwrap().1.is_empty(), "once");
    }

    /// Only a series finished, seen and on disk in full can be rewatched.
    #[test]
    fn rewatches_need_the_whole_series() {
        let (_dir, mut ctx) = crate::demo::ctx();
        let why = |ctx: &Ctx, key: &str| ctx.library().unwrap().get(key).unwrap().rewatch_refusal();
        assert_eq!(why(&ctx, "yuru camp").unwrap(), "can't rewatch Yuru Camp: you haven't seen all of it yet");
        assert_eq!(
            why(&ctx, "sousou no frieren").unwrap(),
            "can't rewatch Sousou no Frieren: it isn't known to have finished airing"
        );
        assert_eq!(why(&ctx, "cowboy bebop"), None);
        let lib = ctx.library().unwrap();
        let file = lib.get("cowboy bebop").unwrap().items[3].best_file().unwrap().path.clone();
        std::fs::remove_file(file).unwrap();
        ctx.scan(None, &|_, _| {}).unwrap();
        assert_eq!(why(&ctx, "cowboy bebop").unwrap(), "can't rewatch Cowboy Bebop: 1 of 26 episodes aren't on disk");
        assert!(ctx.start_rewatch(ctx.library().unwrap().get("cowboy bebop").unwrap()).is_err());
    }

    /// An episode first seen in a rewatch counts as watched right away, one
    /// skipped is offered again after the rest, and neither catching up nor
    /// pausing loses the place; dropping the series ends the rewatch.
    #[test]
    fn a_rewatch_keeps_its_place() {
        let (_dir, ctx) = crate::demo::ctx();
        let key = "yuru camp";
        let get = || ctx.library().unwrap().get(key).unwrap().clone();
        // Completed by hand, never marked: seen elsewhere.
        ctx.set_status(&ctx.library().unwrap(), key, SeriesStatus::Completed, None).unwrap();
        ctx.start_rewatch(&get()).unwrap();
        ctx.mark(&get(), &parse_episode_list("1-3").unwrap(), true).unwrap();
        let progress = || (get().rewatch_progress().unwrap(), get().progress());
        let here = progress();
        assert_eq!(here.0, "↻ 3/12");
        assert!(here.1.ends_with("/12") && !here.1.starts_with("0/"), "{here:?}");
        ctx.catch_up(catch_up(&ctx.library().unwrap(), key).unwrap()).unwrap();
        assert_eq!(progress(), here);
        let up_next = |paused| ctx.library().unwrap().up_next(paused).iter().any(|s| s.key == key);
        ctx.set_status(&ctx.library().unwrap(), key, SeriesStatus::Paused, None).unwrap();
        assert_eq!((up_next(false), up_next(true), progress()), (false, true, here));
        ctx.set_status(&ctx.library().unwrap(), key, SeriesStatus::Completed, None).unwrap();
        ctx.mark(&get(), &parse_episode_list("5-12").unwrap(), true).unwrap();
        assert!(ctx.auto_complete(&ctx.library().unwrap()).unwrap().1.is_empty(), "04 was skipped");
        assert_eq!(up_next_items(&ctx, key), ["04"]);
        ctx.set_status(&ctx.library().unwrap(), key, SeriesStatus::Dropped, None).unwrap();
        assert_eq!((get().rewatch, get().rewatched, up_next(true)), (None, 0, false));
    }

    /// OVAs are offered after the episodes of a rewatch too; it can be ended
    /// without them, and still counts.
    #[test]
    fn a_rewatch_can_end_without_the_specials() {
        let (_dir, mut ctx) = crate::demo::ctx();
        add_downloads(&mut ctx, &["[G] Yuru Camp OVA - 01.mkv"]);
        let get = || ctx.library().unwrap().get("yuru camp").unwrap().clone();
        ctx.mark(&get(), &parse_episode_list("1-12").unwrap(), true).unwrap();
        ctx.start_rewatch(&get()).unwrap();
        ctx.mark(&get(), &parse_episode_list("1-12").unwrap(), true).unwrap();
        assert!(ctx.auto_complete(&ctx.library().unwrap()).unwrap().1.rewatched.is_empty());
        assert_eq!(up_next_items(&ctx, "yuru camp"), ["ova 01"]);
        ctx.end_rewatch(&get()).unwrap();
        let s = get();
        assert_eq!((s.rewatched, s.rewatch), (1, None));
        assert!(!s.is_all_watched(), "the OVA is still unwatched");
    }

    /// Link `key` to an entry of `format` that finished airing.
    fn link_finished(ctx: &Ctx, key: &str, format: &str, episodes: u32) {
        let meta = SeriesMeta {
            series: key.into(),
            anilist: Some(7),
            episodes: Some(episodes),
            status: Some("FINISHED".into()),
            format: Some(format.into()),
            ..SeriesMeta::default()
        };
        ctx.db.put_metas(&[meta]).unwrap();
    }

    /// What a total counts follows the linked entry: the OVAs of an OVA, all
    /// films under one name, but a show's episodes even with only its film
    /// on disk.
    #[test]
    fn totals_count_what_the_entry_is() {
        let (_dir, mut ctx) = crate::demo::ctx();
        let files = ["[G] Kumo OVA - 01.mkv", "[G] Kumo OVA - 02.mkv", "[G] Hana Movie 1.mkv", "[G] Hana Movie 2.mkv"];
        add_downloads(&mut ctx, &files);
        add_downloads(&mut ctx, &["[G] Mizu Movie 2.mkv"]);
        for (key, format, episodes) in [("kumo", "OVA", 2), ("hana", "MOVIE", 1), ("mizu", "TV", 12)] {
            link_finished(&ctx, key, format, episodes);
            ctx.set_status(&ctx.library().unwrap(), key, SeriesStatus::Following, None).unwrap();
        }
        let watch_next = |key: &str| {
            let lib = ctx.library().unwrap();
            let s = lib.get(key).unwrap();
            ctx.mark(s, &[s.next_up().unwrap().key.clone()], true).unwrap();
            let lib = ctx.library().unwrap();
            let progress = lib.get(key).unwrap().progress();
            (progress, ctx.auto_complete(&lib).unwrap().1.completed.len())
        };
        for key in ["kumo", "hana"] {
            assert_eq!(watch_next(key), ("1/2".into(), 0), "{key}");
            assert_eq!(watch_next(key), ("2/2".into(), 1), "{key}");
        }
        assert_eq!(watch_next("mizu"), ("0/12".into(), 0));
        assert_eq!(catch_up(&ctx.library().unwrap(), "mizu").unwrap().episodes, 12);
    }

    /// A followed movie is up next, and watching it completes it.
    #[test]
    fn movies_are_up_next_and_complete() {
        let (_dir, ctx) = crate::demo::ctx();
        let key = "laid back camp the movie 2022";
        let lib = ctx.library().unwrap();
        link_finished(&ctx, key, "MOVIE", 1);
        ctx.set_status(&lib, key, SeriesStatus::Following, None).unwrap();
        let lib = ctx.library().unwrap();
        let s = lib.get(key).unwrap();
        let next = s.next_up().unwrap().key.clone();
        assert_eq!((next.kind, s.progress().as_str()), (ItemKind::Movie, "0/1"));
        assert_eq!(queue_new(s, 1, |_| false).len(), 1);
        // An episode 1 marked by an older version doesn't stand for it.
        ctx.mark(s, &[ItemKey::episode(EpNo::new(1))], true).unwrap();
        let lib = ctx.library().unwrap();
        let s = lib.get(key).unwrap();
        assert_eq!(s.progress(), "0/1");
        // Catching up marks the movie itself, not an episode 1.
        let marks = catch_up(&lib, key).unwrap().events;
        assert!(matches!(&marks[0], EventBody::Watched { item, .. } if *item == next), "{marks:?}");

        ctx.mark(s, &[next], true).unwrap();
        let lib = ctx.library().unwrap();
        assert_eq!(lib.get(key).unwrap().progress(), "1/1");
        assert_eq!(ctx.auto_complete(&lib).unwrap().1.completed.len(), 1);
        assert_eq!(ctx.library().unwrap().get(key).unwrap().note.as_deref(), Some("movie watched"));
    }

    /// The note counts episodes the way completing does: a watched `12.5`
    /// recap does not make it "all 13 episodes".
    #[test]
    fn auto_complete_note_counts_whole_episodes() {
        let (_dir, ctx) = crate::demo::ctx();
        let lib = ctx.library().unwrap();
        ctx.set_status(&ctx.library().unwrap(), "yuru camp", SeriesStatus::Following, None).unwrap();
        let mut eps = parse_episode_list("1-12").unwrap();
        eps.push(ItemKey::episode("12.5".parse().unwrap()));
        ctx.mark(lib.get("yuru camp").unwrap(), &eps, true).unwrap();
        let lib = ctx.library().unwrap();
        assert_eq!(lib.get("yuru camp").unwrap().watched_count(), 13);
        assert_eq!(ctx.auto_complete(&lib).unwrap().1.completed, vec!["Yuru Camp"]);
        let note = ctx.library().unwrap().get("yuru camp").unwrap().note.clone();
        assert_eq!(note.as_deref(), Some("all 12 episodes watched"));
    }

    /// Finishing an entry of a franchise follows the next one; a next entry
    /// that is done already completes in turn, and the walk goes on.
    #[test]
    fn completing_an_entry_rolls_on_to_the_next() {
        let (_dir, ctx) = crate::demo::ctx();
        let lib = ctx.library().unwrap();
        // Settled demo: Bakemonogatari completed, Nisemonogatari followed.
        assert!(ctx.auto_complete(&lib).unwrap().1.is_empty());
        let nise = lib.get("nisemonogatari").unwrap();
        ctx.mark(nise, &parse_episode_list("1-11").unwrap(), true).unwrap();
        let (_, done) = ctx.auto_complete(&ctx.library().unwrap()).unwrap();
        assert_eq!(done.completed, vec!["Nisemonogatari"]);
        assert_eq!(done.followed, vec![("Nekomonogatari".to_string(), "Nisemonogatari".to_string())]);
        let lib = ctx.library().unwrap();
        let neko = lib.get("nekomonogatari").unwrap();
        assert_eq!((neko.status, neko.note.as_deref()), (SeriesStatus::Following, Some("next after Nisemonogatari")));
        assert!(ctx.auto_complete(&lib).unwrap().1.is_empty(), "settled");

        // Unfollowed by the user: not followed again.
        ctx.set_status(&lib, "nekomonogatari", SeriesStatus::Untracked, None).unwrap();
        assert!(ctx.auto_complete(&ctx.library().unwrap()).unwrap().1.is_empty());
    }

    /// An entry the user left untracked themselves is their decision: roll-on
    /// doesn't follow it.
    #[test]
    fn roll_on_leaves_an_entry_the_user_untracked() {
        let (_dir, ctx) = crate::demo::ctx();
        let lib = ctx.library().unwrap();
        ctx.set_status(&lib, "nekomonogatari", SeriesStatus::Following, None).unwrap();
        ctx.set_status(&ctx.library().unwrap(), "nekomonogatari", SeriesStatus::Untracked, None).unwrap();
        let lib = ctx.library().unwrap();
        ctx.mark(lib.get("nisemonogatari").unwrap(), &parse_episode_list("1-11").unwrap(), true).unwrap();
        let (_, done) = ctx.auto_complete(&ctx.library().unwrap()).unwrap();
        assert_eq!((done.completed, done.followed), (vec!["Nisemonogatari".to_string()], vec![]));
    }

    /// Catching up to Dandadan S2 completes S1, which is only on AniList,
    /// with its link and no episodes marked.
    #[test]
    fn catching_up_completes_remote_entries_with_their_link() {
        let (_dir, ctx) = crate::demo::ctx();
        let lib = ctx.library().unwrap();
        assert!(lib.get_any("dandadan").is_some_and(|s| s.remote));
        let plan = catch_up(&lib, "dandadan s2").unwrap();
        assert_eq!((plan.entries.clone(), plan.remote), (vec!["Dandadan".to_string(), "Dandadan S2".to_string()], 1));
        let mine: Vec<&EventBody> = plan.events.iter().filter(|e| e.series() == Some("dandadan")).collect();
        assert_eq!(
            mine,
            [
                &EventBody::Meta { series: "dandadan".into(), anilist: Some(171_018), episodes: None },
                &EventBody::status_via("dandadan", SeriesStatus::Completed, crate::events::StatusVia::CatchUp),
            ]
        );
        ctx.catch_up(plan).unwrap();
        let lib = ctx.library().unwrap();
        let s1 = lib.get("dandadan").unwrap();
        assert_eq!((s1.remote, s1.status, s1.title.as_str()), (false, SeriesStatus::Completed, "Dandadan"));
        assert!(s1.items.is_empty(), "nothing marked watched");
    }

    /// Caught up once, an entry that was only on AniList is a completed
    /// series without items: catching up again records nothing for it.
    #[test]
    fn catching_up_again_marks_nothing_for_completed_entries_without_items() {
        let (_dir, ctx) = crate::demo::ctx();
        ctx.catch_up(catch_up(&ctx.library().unwrap(), "dandadan s2").unwrap()).unwrap();
        let again = catch_up(&ctx.library().unwrap(), "dandadan s2").unwrap();
        assert!(again.events.iter().all(|e| e.series() != Some("dandadan")), "{events:?}", events = again.events);
    }

    /// A status set on a remote entry links it; untracking one does nothing.
    #[test]
    fn statuses_on_remote_entries_link_them() {
        let (_dir, ctx) = crate::demo::ctx();
        let lib = ctx.library().unwrap();
        assert!(ctx.set_status(&lib, "dandadan", SeriesStatus::Untracked, None).is_err());
        assert!(ctx.library().unwrap().get("dandadan").is_none());
        ctx.set_status(&lib, "dandadan", SeriesStatus::Completed, None).unwrap();
        let lib = ctx.library().unwrap();
        let s1 = lib.get("dandadan").unwrap();
        assert_eq!((s1.anilist_id(), s1.status), (Some(171_018), SeriesStatus::Completed));
        assert!(lib.remote.iter().all(|r| r.key != "dandadan"));
    }

    /// Roll-on passes over an entry only on AniList: the next one on disk is
    /// followed.
    #[test]
    fn roll_on_crosses_a_remote_entry() {
        let (_dir, ctx) = crate::demo::ctx();
        // Nisemonogatari → (only on AniList) → Nekomonogatari.
        let media = [SeriesMeta {
            anilist: Some(990_002),
            title: Some("Nisemonogatari Gaiden".into()),
            refreshed_at: Some(1),
            ..SeriesMeta::default()
        }];
        let fetched = crate::index::db::Fetched {
            prequels: &[(990_002, vec![11597]), (15689, vec![990_002])],
            sequels: &[(11597, vec![990_002]), (990_002, vec![15689])],
            media: &media,
            ..crate::index::db::Fetched::default()
        };
        ctx.db.store_sync(&[], &[], None, &fetched, 1).unwrap();
        let lib = ctx.library().unwrap();
        let (f, _) = lib.franchise_of("nisemonogatari").unwrap();
        let labels: Vec<&str> = f.stops.iter().map(|s| lib.stop_label(s)).collect();
        let at = labels.iter().position(|l| *l == "Nisemonogatari Gaiden").unwrap();
        assert_eq!(labels[at + 1], "Nekomonogatari (Black)", "{labels:?}");
        ctx.mark(lib.get("nisemonogatari").unwrap(), &parse_episode_list("1-11").unwrap(), true).unwrap();
        let (_, done) = ctx.auto_complete(&ctx.library().unwrap()).unwrap();
        assert_eq!(done.followed, vec![("Nekomonogatari".to_string(), "Nisemonogatari".to_string())]);
    }

    /// A fully watched next entry is followed and completed in one go, and
    /// the one after it followed.
    #[test]
    fn roll_on_cascades_through_watched_entries() {
        let (_dir, ctx) = crate::demo::ctx();
        let lib = ctx.library().unwrap();
        // Nekomonogatari, never decided on, is watched already.
        ctx.mark(lib.get("nekomonogatari").unwrap(), &parse_episode_list("1-4").unwrap(), true).unwrap();
        ctx.mark(lib.get("nisemonogatari").unwrap(), &parse_episode_list("1-11").unwrap(), true).unwrap();
        let (_, done) = ctx.auto_complete(&ctx.library().unwrap()).unwrap();
        assert_eq!(done.completed, vec!["Nisemonogatari", "Nekomonogatari"]);
        let followed: Vec<&str> = done.followed.iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(followed, ["Nekomonogatari"]);
        // Dropping an entry stops the walk at it.
        let (_dir, ctx) = crate::demo::ctx();
        let lib = ctx.library().unwrap();
        ctx.set_status(&lib, "nisemonogatari", SeriesStatus::Dropped, None).unwrap();
        assert!(ctx.auto_complete(&ctx.library().unwrap()).unwrap().1.is_empty());
    }

    #[test]
    fn airing_or_unknown_length_series_are_not_completed() {
        let (_dir, ctx) = crate::demo::ctx();
        let lib = ctx.library().unwrap();
        // Frieren is still airing in the demo; One Piece has no known total.
        for key in ["sousou no frieren", "one piece"] {
            let s = lib.get(key).unwrap();
            let all: Vec<ItemKey> = s.episodes().map(|i| i.key.clone()).collect();
            ctx.mark(s, &all, true).unwrap();
        }
        assert!(ctx.auto_complete(&ctx.library().unwrap()).unwrap().1.is_empty());
    }

    #[test]
    fn a_file_is_played_once_even_if_queued_for_several_episodes() {
        let (_dir, ctx) = crate::demo::ctx();
        let lib = ctx.library().unwrap();
        let file = PathBuf::from("/m/Show - 001&002.mkv");
        let entry = |n| QueueEntry { series: "show".into(), item: ItemKey::episode(EpNo::new(n)), file: file.clone() };
        assert_eq!(ctx.play_files(&lib, &[entry(1), entry(2)], true).len(), 1);
    }

    // ---- keys from before kana voiced marks were kept (`バカ` was `ハカ`) ----

    /// A demo context with `Anime/<name>/<name> - 01.mkv` on disk for each name.
    fn with_shows(dir: &Path, names: &[&str]) -> Ctx {
        let mut ctx = crate::demo::setup(dir, 0).unwrap();
        add_shows(&mut ctx, names);
        ctx
    }

    fn add_shows(ctx: &mut Ctx, names: &[&str]) {
        let anime = ctx.cfg.roots.iter().find(|r| r.name == "Anime").unwrap().resolved();
        for name in names {
            std::fs::create_dir_all(anime.join(name)).unwrap();
            std::fs::write(anime.join(format!("{name}/{name} - 01.mkv")), b"x").unwrap();
        }
        ctx.scan(None, &|_, _| {}).unwrap();
    }

    fn meta(series: &str, anilist: u64) -> SeriesMeta {
        SeriesMeta { series: series.into(), anilist: Some(anilist), ..Default::default() }
    }

    /// `バカ` on disk, with an episode watched under its legacy key `ハカ`.
    fn legacy_ctx() -> (tempfile::TempDir, Ctx) {
        let dir = tempfile::tempdir().unwrap();
        let ctx = with_shows(dir.path(), &["バカ"]);
        ctx.record([EventBody::watched("ハカ", ItemKey::episode(EpNo::new(1)))]).unwrap();
        (dir, ctx)
    }

    /// Cached metadata rows as `(series, anilist)`.
    fn meta_rows(ctx: &Ctx) -> Vec<(String, Option<u64>)> {
        ctx.db.all_meta().unwrap().into_iter().map(|m| (m.series, m.anilist)).collect()
    }

    /// True if no metadata row is cached under `ハカ`.
    fn no_legacy_row(ctx: &Ctx) -> bool {
        meta_rows(ctx).iter().all(|(s, _)| s != "ハカ")
    }

    fn legacy_aliases(ctx: &Ctx) -> Vec<EventBody> {
        let events = ctx.log.load_all().unwrap().events;
        events
            .into_iter()
            .map(|e| e.body)
            .filter(|b| matches!(b, EventBody::Alias { from, .. } if from == "ハカ"))
            .collect()
    }

    #[test]
    fn legacy_keys_are_made_permanent_once() {
        let (_dir, ctx) = legacy_ctx();
        let ep1 = ItemKey::episode(EpNo::new(1));
        let attempt = |s: &str| MatchAttempt {
            series: s.into(),
            db_version: "v".into(),
            at: 1,
            result: crate::index::db::MatchResult::None,
        };
        ctx.db.put_match_results(&[meta("ハカ", 1), meta("バカ", 2)], &[]).unwrap();
        ctx.db.put_match_results(&[], &[attempt("ハカ")]).unwrap();
        ctx.db.set_kv(OFFLINE_DB_VERSION, "v").unwrap();

        let lib = ctx.library().unwrap();
        assert!(lib.get("バカ").unwrap().item(&ep1).unwrap().state.is_watched());
        assert_eq!(legacy_aliases(&ctx), vec![EventBody::Alias { from: "ハカ".into(), to: "バカ".into() }]);
        // Cache rows moved: the row already under the new key wins, the old one is gone.
        assert!(meta_rows(&ctx).contains(&("バカ".into(), Some(2))));
        assert!(no_legacy_row(&ctx), "{meta_rows:?}", meta_rows = meta_rows(&ctx));
        assert!(ctx.db.match_attempts().unwrap().iter().all(|a| a.series != "ハカ"), "dropped, not moved");
        assert!(lib.get("バカ").unwrap().last_match.is_none(), "so the new key gets matched");

        // Idempotent across rebuilds, and a second device sharing the log
        // sees the alias instead of writing its own.
        for _ in 0..3 {
            ctx.library().unwrap();
        }
        let laptop = Ctx::open(Config { device: Some("laptop".into()), ..ctx.cfg.clone() }, ctx.paths.clone()).unwrap();
        laptop.library().unwrap();
        assert_eq!(legacy_aliases(&ctx).len(), 1);
        assert!(ctx.library().unwrap().get("バカ").unwrap().item(&ep1).unwrap().state.is_watched());

        // A row under the old key alone is moved to the new key.
        ctx.db.delete_meta("バカ").unwrap();
        ctx.db.put_metas(&[meta("ハカ", 3)]).unwrap();
        ctx.library().unwrap();
        assert!(
            meta_rows(&ctx).contains(&("バカ".into(), Some(3))) && no_legacy_row(&ctx),
            "{meta_rows:?}",
            meta_rows = meta_rows(&ctx)
        );
    }

    /// The rows moved in the database are moved in the index in memory too,
    /// so later rebuilds have nothing left to look up.
    #[test]
    fn migrating_moves_the_rows_in_memory_too() {
        let (_dir, ctx) = legacy_ctx();
        let sorted = |mut v: Vec<(String, Option<u64>)>| {
            v.sort();
            v
        };
        let rows = |index: &Index| sorted(index.meta.rows.iter().map(|m| (m.series.clone(), m.anilist)).collect());
        let baka = ("バカ".to_string(), Some(1));
        ctx.db.put_metas(&[meta("ハカ", 1)]).unwrap();
        let mut index = ctx.index().unwrap();
        ctx.migrated_library(&mut index, &mut ctx.log.load_cached().unwrap()).unwrap();
        assert_eq!(rows(&index), sorted(meta_rows(&ctx)));
        assert!(rows(&index).contains(&baka) && no_legacy_row(&ctx));

        // A row already under the new key wins.
        ctx.db.put_metas(&[meta("ハカ", 2)]).unwrap();
        let mut index = ctx.index().unwrap();
        ctx.migrated_library(&mut index, &mut ctx.log.load_cached().unwrap()).unwrap();
        assert_eq!(rows(&index), sorted(meta_rows(&ctx)));
        assert!(rows(&index).contains(&baka) && no_legacy_row(&ctx));
    }

    /// Only a root that cannot be scanned is offline: one that scans but whose
    /// result is not recorded is not.
    #[test]
    fn only_unreachable_roots_are_offline() {
        use crate::config::{Root, RootKind};
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("here")).unwrap();
        let cfg = Config {
            roots: vec![
                Root::test("here", dir.path().join("here"), RootKind::Archive),
                Root::test("gone", dir.path().join("gone"), RootKind::Archive),
            ],
            ..Config::default()
        };
        let mut db = Db::open_in_memory().unwrap();
        let scans = scan_all(&cfg, &mut db, None, &|_, _| {}).unwrap();
        let offline: Vec<(&str, bool, bool)> =
            scans.iter().map(|r| (r.root.as_str(), r.offline, r.stats.is_err())).collect();
        assert_eq!(offline, [("here", false, false), ("gone", true, true)]);
    }

    /// Every root looked at is remembered, an unreachable one too, and an
    /// unreachable root's files stay in the index as they were.
    #[test]
    fn scans_remember_every_root_looked_at() {
        use crate::config::{Root, RootKind};
        let dir = tempfile::tempdir().unwrap();
        let here = dir.path().join("here");
        std::fs::create_dir_all(here.join("Show")).unwrap();
        std::fs::write(here.join("Show/Show - 01.mkv"), b"x").unwrap();
        let cfg = Config {
            roots: vec![
                Root::test("here", &here, RootKind::Archive),
                Root::test("gone", dir.path().join("gone"), RootKind::Archive),
            ],
            ..Config::default()
        };
        let mut db = Db::open_in_memory().unwrap();
        let before = crate::events::now();
        scan_all(&cfg, &mut db, None, &|_, _| {}).unwrap();
        let tried = |db: &Db, root| db.scan_tried(root).unwrap().unwrap();
        assert!(!tried(&db, "here").offline && tried(&db, "here").at >= before);
        assert!(tried(&db, "gone").offline);
        assert_eq!(offline_roots(&cfg, &db).unwrap(), ["gone"]);
        // `here` unreachable now: its file is kept, not marked gone.
        std::fs::rename(&here, dir.path().join("moved")).unwrap();
        scan_all(&cfg, &mut db, Some("here"), &|_, _| {}).unwrap();
        assert!(tried(&db, "here").offline);
        assert!(db.files().unwrap().iter().all(|f| f.present));
        assert_eq!(db.files().unwrap().len(), 1);
    }

    /// The index is fresh when every root was looked at (reached or not)
    /// within `scan_fresh_for` minutes; never when that is 0.
    #[test]
    fn index_freshness() {
        use crate::config::{Root, RootKind};
        let roots = vec![Root::test("a", "/a", RootKind::Archive), Root::test("b", "/b", RootKind::Ongoing)];
        let cfg = Config { roots, scan_fresh_for: 30, ..Config::default() };
        let db = Db::open_in_memory().unwrap();
        let now = 10_000;
        assert_eq!(index_fresh(&cfg, &db, now).unwrap(), None, "never scanned");
        let tried = |root: usize, at, offline| {
            let fingerprint = scan_fingerprint(&cfg, &cfg.roots[root]);
            db.set_scan_tried(&cfg.roots[root].name, &ScanTry { at, offline, fingerprint }).unwrap();
        };
        tried(0, now - 60, false);
        assert_eq!(index_fresh(&cfg, &db, now).unwrap(), None, "b never scanned");
        tried(1, now - 29 * 60, true);
        let fresh = FreshIndex { oldest: now - 29 * 60, offline_roots: vec!["b".into()] };
        assert_eq!(index_fresh(&cfg, &db, now).unwrap(), Some(fresh));
        assert_eq!(index_fresh(&cfg, &db, now + 60).unwrap(), None, "b is 30 minutes old");
        tried(0, now + 3600, false);
        assert_eq!(index_fresh(&cfg, &db, now).unwrap(), None, "a is from the future");
        tried(0, now - 60, false);
        assert!(index_fresh(&cfg, &db, now).unwrap().is_some());
        let always = Config { scan_fresh_for: 0, ..cfg.clone() };
        assert_eq!(index_fresh(&always, &db, now).unwrap(), None);
        // Scanned with other settings, or another folder: not fresh.
        let ignoring = Config { ignore_dirs: vec!["x".into()], ..cfg.clone() };
        assert_eq!(index_fresh(&ignoring, &db, now).unwrap(), None);
        let mut moved = cfg.clone();
        moved.roots[0].path = "/elsewhere".into();
        assert_eq!(index_fresh(&moved, &db, now).unwrap(), None);
        // Files of a root no longer configured are left for a scan to forget.
        let mut db2 = Db::open_in_memory().unwrap();
        let file = crate::index::scan::ScannedFile { path: "/o/x.mkv".into(), rel: "x.mkv".into(), size: 1, mtime: 0 };
        db2.apply_scan("old", &[file], 1, true, Path::new("/o"), None).unwrap();
        let tried2 = |root: &Root| ScanTry { at: now, offline: false, fingerprint: scan_fingerprint(&cfg, root) };
        for r in &cfg.roots {
            db2.set_scan_tried(&r.name, &tried2(r)).unwrap();
        }
        assert_eq!(index_fresh(&cfg, &db2, now).unwrap(), None);
    }

    /// `scan --root` takes a root's exact name over one that differs only in
    /// case (a hand-written config can have both), else any case.
    #[test]
    fn scanning_one_root_prefers_its_exact_name() {
        use crate::config::{Root, RootKind};
        let dir = tempfile::tempdir().unwrap();
        for d in ["a", "b"] {
            std::fs::create_dir(dir.path().join(d)).unwrap();
        }
        let cfg = Config {
            roots: vec![
                Root::test("Anime", dir.path().join("a"), RootKind::Archive),
                Root::test("anime", dir.path().join("b"), RootKind::Archive),
            ],
            ..Config::default()
        };
        let mut db = Db::open_in_memory().unwrap();
        let scanned = |db: &mut Db, only| -> Vec<String> {
            scan_all(&cfg, db, Some(only), &|_, _| {}).unwrap().into_iter().map(|r| r.root).collect()
        };
        assert_eq!(scanned(&mut db, "anime"), ["anime"]);
        assert_eq!(scanned(&mut db, "ANIME"), ["Anime", "anime"]);
    }

    /// A rescan classifies only the files it did not know: the others keep
    /// their classification (here one made under other settings, to tell).
    #[test]
    fn rescans_reuse_known_classifications() {
        use crate::config::{Root, RootKind};
        use crate::model::ItemKind;
        let cfg = Config { roots: vec![Root::test("a", "/a", RootKind::Archive)], ..Config::default() };
        let extras = Config { extras_dirs: vec!["Show".into()], ..cfg.clone() };
        let f = |rel: &str| FileRow::test("a", rel);
        let old = Index::new(&extras, vec![f("Show/Show - 01.mkv")], MetaCache::default());
        let files = vec![f("Show/Show - 01.mkv"), f("Show/Show - 02.mkv"), f("Other/Other - 01.mkv")];
        let new = Index::with_known(&cfg, files, MetaCache::default(), &old);
        let kinds: Vec<ItemKind> = new.classified().map(|(_, _, c)| c.parsed.kind).collect();
        assert_eq!(kinds, [ItemKind::Extra, ItemKind::Episode, ItemKind::Episode]);
    }

    /// Once the cache rows are moved, rebuilding the library does not write to
    /// the database: it works while another connection holds the write lock.
    #[test]
    fn rebuilding_after_the_legacy_migration_does_not_write() {
        let (_dir, ctx) = legacy_ctx();
        ctx.db.put_metas(&[meta("ハカ", 1)]).unwrap();
        ctx.library().unwrap();
        assert!(no_legacy_row(&ctx), "migrated");

        let other = rusqlite::Connection::open(&ctx.paths.db_file).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        let start = std::time::Instant::now();
        let lib = ctx.library().unwrap();
        assert!(lib.warnings.is_empty(), "{warnings:?}", warnings = lib.warnings);
        assert!(start.elapsed() < std::time::Duration::from_secs(2), "waited for the write lock");
        other.execute_batch("ROLLBACK").unwrap();
        assert_eq!(ctx.db.rekey_legacy([("ハカ", "バカ")]).unwrap(), 0, "nothing left to move");
    }

    /// A failing cache migration does not fail the library build: the library
    /// reads the old row as the new key's anyway, and the next build retries.
    #[test]
    fn a_failing_legacy_migration_still_builds_the_library() {
        let (_dir, ctx) = legacy_ctx();
        ctx.db.put_metas(&[meta("ハカ", 7)]).unwrap();
        let other = rusqlite::Connection::open(&ctx.paths.db_file).unwrap();
        other
            .execute_batch(
                "CREATE TRIGGER no_rekey BEFORE UPDATE ON series_meta BEGIN SELECT RAISE(ABORT, 'read-only'); END",
            )
            .unwrap();
        let lib = ctx.library().unwrap();
        assert_eq!(lib.warnings.len(), 1, "{warnings:?}", warnings = lib.warnings);
        assert!(lib.warnings[0].contains("read-only"), "{warnings:?}", warnings = lib.warnings);
        assert_eq!(lib.get("バカ").unwrap().anilist_id(), Some(7));
        assert!(!no_legacy_row(&ctx), "left for the next build");

        other.execute_batch("DROP TRIGGER no_rekey").unwrap();
        let lib = ctx.library().unwrap();
        assert!(lib.warnings.is_empty(), "{warnings:?}", warnings = lib.warnings);
        assert!(no_legacy_row(&ctx));
    }

    #[test]
    fn a_later_lookalike_on_disk_does_not_steal_the_history() {
        let (_dir, mut ctx) = legacy_ctx();
        let ep1 = ItemKey::episode(EpNo::new(1));
        ctx.library().unwrap();
        add_shows(&mut ctx, &["ハカ"]);
        let lib = ctx.library().unwrap();
        let s = lib.get("バカ").unwrap();
        assert_eq!(s.key, "バカ");
        assert!(s.item(&ep1).unwrap().state.is_watched());
        assert_eq!(lib.get("ハカ").unwrap().key, "バカ", "merged in (the accepted trade-off)");
        assert_eq!(legacy_aliases(&ctx).len(), 1);

        // Unmerging it gives the lookalike its own series (with the old history,
        // which nothing tells apart any more), and no alias is written again.
        ctx.unmerge(&lib, ["ハカ"]).unwrap();
        let lib = ctx.library().unwrap();
        assert_eq!(lib.get("ハカ").unwrap().key, "ハカ");
        assert_eq!(legacy_aliases(&ctx).len(), 1);
    }

    #[test]
    fn unmerging_a_name_merged_under_its_legacy_key() {
        let (_dir, ctx) = legacy_ctx();
        ctx.record([EventBody::Alias { from: "ハカ".into(), to: "yuru camp".into() }]).unwrap();
        let lib = ctx.library().unwrap();
        assert_eq!(lib.get("バカ").unwrap().key, "yuru camp");
        assert_eq!(legacy_aliases(&ctx).len(), 1, "the user's merge is kept, nothing added");
        ctx.unmerge(&lib, ["バカ"]).unwrap();
        let lib = ctx.library().unwrap();
        let s = lib.get("バカ").unwrap();
        assert_eq!((s.key.as_str(), s.watched_count()), ("バカ", 1));
        assert!(lib.get("yuru camp").unwrap().aliases.is_empty());
    }

    /// Unmerging works from the library already loaded: the log is not read
    /// again (here another device's log has become unreadable since).
    #[test]
    fn unmerging_does_not_read_the_log_again() {
        use std::os::unix::fs::PermissionsExt as _;
        let (_dir, ctx) = legacy_ctx();
        ctx.record([EventBody::Alias { from: "ハカ".into(), to: "yuru camp".into() }]).unwrap();
        let lib = ctx.library().unwrap();
        let other = ctx.paths.events_dir.join("other.jsonl");
        std::fs::write(&other, "").unwrap();
        std::fs::set_permissions(&other, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::File::open(&other).is_ok() {
            return; // Running as root: nothing is unreadable.
        }
        ctx.unmerge(&lib, ["バカ"]).unwrap();
        std::fs::remove_file(&other).unwrap();
        let s = ctx.library().unwrap();
        assert_eq!(s.get("バカ").unwrap().key, "バカ", "the legacy spelling was unmerged too");
    }

    #[test]
    fn linking_leaves_other_series_rows_alone() {
        let dir = tempfile::tempdir().unwrap();
        // `ハカ` is a real series here: its row is its own.
        let ctx = with_shows(dir.path(), &["バカ", "ハカ"]);
        let lib = ctx.library().unwrap();
        assert!(lib.legacy_keys().is_empty());
        ctx.db.put_metas(&[meta("ハカ", 1), meta("バカ", 2)]).unwrap();
        ctx.link(&lib, "バカ", Some(5)).unwrap();
        let left: Vec<String> = ctx.db.all_meta().unwrap().into_iter().map(|m| m.series).collect();
        assert!(left.contains(&"ハカ".to_string()) && !left.contains(&"バカ".to_string()), "{left:?}");

        // Where `ハカ` stands for `バカ`, its row goes with the link.
        let dir = tempfile::tempdir().unwrap();
        let ctx = with_shows(dir.path(), &["バカ"]);
        let lib = ctx.library().unwrap();
        ctx.db.put_metas(&[meta("ハカ", 1)]).unwrap();
        ctx.link(&lib, "バカ", Some(5)).unwrap();
        assert!(no_legacy_row(&ctx));
    }

    #[test]
    fn fuzzy() {
        let names = ["One Piece", "One Punch Man", "Grand Blue S3"];
        let r = fuzzy_rank(names.iter(), "grnd blu", |n| (*n).into());
        assert_eq!(*r[0].0, "Grand Blue S3");
        assert!(fuzzy_rank(names.iter(), "zzzz", |n| (*n).into()).is_empty());
    }
}
