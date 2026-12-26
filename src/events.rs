//! The append-only event log: the single source of truth for watch state.
//!
//! Each device appends to its own `<device>.jsonl` inside the events
//! directory. Because no two devices ever write the same file, syncing the
//! directory with Syncthing, rsync or git can never produce conflicts.
//! State is rebuilt by reading *all* files and replaying events ordered by
//! `(ts, dev, file, line)`. See `docs/events.md` for the format.

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::model::{ItemKey, ItemKind, SeriesStatus, WatchState};

pub mod backup;

/// Current unix time in seconds.
pub fn now() -> i64 {
    unix_secs(std::time::SystemTime::now())
}

/// Seconds since the unix epoch (0 before it, saturating far in the future).
pub fn unix_secs(t: std::time::SystemTime) -> i64 {
    t.duration_since(std::time::UNIX_EPOCH).map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// One line of the event log.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    /// Unix timestamp (seconds).
    pub ts: i64,
    /// Device that recorded the event.
    pub dev: String,
    /// What happened.
    #[serde(flatten)]
    pub body: EventBody,
}

impl Event {
    /// An event from `dev` at `ts`.
    pub fn new(ts: i64, dev: impl Into<String>, body: EventBody) -> Self {
        Self { ts, dev: dev.into(), body }
    }
}

impl EventBody {
    /// The item an event is about, if it is an item event.
    pub fn item(&self) -> Option<&ItemKey> {
        match self {
            Self::Watched { item, .. }
            | Self::Progress { item, .. }
            | Self::Unwatched { item, .. }
            | Self::RewatchReset { item, .. } => Some(item),
            _ => None,
        }
    }

    /// The file name an item event recorded, if any.
    pub fn file(&self) -> Option<&str> {
        match self {
            Self::Watched { file, .. }
            | Self::Progress { file, .. }
            | Self::Unwatched { file, .. }
            | Self::RewatchReset { file, .. } => file.as_deref(),
            _ => None,
        }
    }

    /// The series key a series event names (`None` for merges and unknown kinds).
    pub fn series(&self) -> Option<&str> {
        match self {
            Self::Watched { series, .. }
            | Self::Progress { series, .. }
            | Self::Unwatched { series, .. }
            | Self::SeriesStatus { series, .. }
            | Self::Title { series, .. }
            | Self::Meta { series, .. }
            | Self::Numbering { series, .. }
            | Self::Rewatch { series }
            | Self::RewatchReset { series, .. }
            | Self::RewatchEnd { series, .. }
            | Self::Unlink { series } => Some(series),
            Self::Alias { .. } | Self::Unalias { .. } | Self::Split { .. } | Self::Unsplit { .. } | Self::Unknown => {
                None
            }
        }
    }

    /// Every series key the event names: both sides of a merge, the key an
    /// unmerge splits off, or [`EventBody::series`].
    pub fn keys(&self) -> impl Iterator<Item = &str> {
        let (a, b) = match self {
            Self::Alias { from, to } => (Some(from.as_str()), Some(to.as_str())),
            Self::Unalias { from } => (Some(from.as_str()), None),
            body => (body.series(), None),
        };
        a.into_iter().chain(b)
    }

    /// A status change made by the user.
    pub fn status(series: impl Into<String>, status: SeriesStatus, note: Option<String>) -> Self {
        Self::SeriesStatus { series: series.into(), status, note, auto: false, keep: false, via: None }
    }

    /// A status the user set `via` something other than by hand (no note).
    pub fn status_via(series: impl Into<String>, status: SeriesStatus, via: StatusVia) -> Self {
        Self::SeriesStatus { series: series.into(), status, note: None, auto: false, keep: false, via: Some(via) }
    }

    /// A status change anipv makes on its own.
    pub fn status_auto(series: impl Into<String>, status: SeriesStatus, note: Option<String>) -> Self {
        Self::SeriesStatus { series: series.into(), status, note, auto: true, keep: false, via: None }
    }

    /// `watched` for an item, without a file name.
    pub fn watched(series: impl Into<String>, item: ItemKey) -> Self {
        Self::Watched { series: series.into(), item, file: None }
    }
}

/// Event payloads. Unknown kinds (from newer versions) are ignored on replay,
/// and so are item events whose item kind this version does not know.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "e", rename_all = "snake_case")]
pub enum EventBody {
    /// An item was watched to the end (or marked watched).
    Watched {
        /// Series key.
        series: String,
        /// Item within the series.
        item: ItemKey,
        /// File name that was played, informational.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file: Option<String>,
    },
    /// Partial playback.
    Progress {
        /// Series key.
        series: String,
        /// Item within the series.
        item: ItemKey,
        /// Position in seconds.
        pos: f64,
        /// Duration in seconds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dur: Option<f64>,
        /// File name that was played, informational.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file: Option<String>,
    },
    /// Reset an item to unwatched.
    Unwatched {
        /// Series key.
        series: String,
        /// Item within the series.
        item: ItemKey,
        /// A file name of the item, kept as evidence for re-keying.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file: Option<String>,
    },
    /// Change a series' status.
    SeriesStatus {
        /// Series key.
        series: String,
        /// New status.
        status: SeriesStatus,
        /// Optional free-form note ("dropped after ep 3, too slow").
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
        /// Set by anipv itself (e.g. completed after the last episode), not the user.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        auto: bool,
        /// Chosen by the user for a series that was already finished and fully
        /// watched: anipv must not complete it automatically afterwards.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        keep: bool,
        /// How the user set it, when not by hand: imported, or caught up.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        via: Option<StatusVia>,
    },
    /// Treat series `from` as part of series `to` (merging two names).
    Alias {
        /// Key being merged away.
        from: String,
        /// Target key.
        to: String,
    },
    /// Undo an alias.
    Unalias {
        /// Key whose alias is removed.
        from: String,
    },
    /// Make the files in folder `dir` of root `root` (`Show/Show Mini
    /// Series`, relative to the root) a series of their own, named by their
    /// files: another anime kept inside a series folder.
    Split {
        /// Root name.
        root: String,
        /// Folder relative to the root.
        dir: String,
    },
    /// Undo a split.
    Unsplit {
        /// Root name.
        root: String,
        /// Folder relative to the root.
        dir: String,
    },
    /// Override a series' display title.
    Title {
        /// Series key.
        series: String,
        /// Title to display.
        title: String,
    },
    /// Link a series to `AniList` and/or set its episode total (whichever is present).
    Meta {
        /// Series key.
        series: String,
        /// `AniList` id to link.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        anilist: Option<u64>,
        /// Manual total episode count.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        episodes: Option<u32>,
    },
    /// Remove the `AniList` link and stop matching this series automatically.
    Unlink {
        /// Series key.
        series: String,
    },
    /// Where the linked `AniList` entry starts in the series' episode
    /// numbers: its episode 1 is the series' episode `first` (the episodes
    /// before go to the entries before it, see [`crate::split`]). `1` says
    /// it starts the series.
    Numbering {
        /// Series key.
        series: String,
        /// The series' number of the linked entry's first episode.
        first: u32,
        /// The entry it was set for: it applies while the series is linked
        /// to that one (relinked or rematched to another, it doesn't).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        anilist: Option<u64>,
    },
    /// Watch a series again from the start. Until its
    /// [`EventBody::RewatchEnd`], what is watched counts for the rewatch,
    /// and the watch state from before stays as it is (see [`Rewatch`]).
    Rewatch {
        /// Series key.
        series: String,
    },
    /// Back to not seen yet in the rewatch; watched before stays watched.
    RewatchReset {
        /// Series key.
        series: String,
        /// Item within the series.
        item: ItemKey,
        /// A file name of the item, kept as evidence for re-keying.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file: Option<String>,
    },
    /// The rewatch started at `started` is over.
    RewatchEnd {
        /// Series key.
        series: String,
        /// `ts` of the [`EventBody::Rewatch`] it ends: one recorded on
        /// another device doesn't end a rewatch started since.
        started: i64,
        /// Seen to the end, not stopped early.
        finished: bool,
    },
    /// An event kind this version does not know.
    #[serde(other)]
    Unknown,
}

/// Writes events for the local device and reads everyone's.
#[derive(Debug, Clone)]
pub struct EventLog {
    dir: PathBuf,
    device: String,
    guard: Option<Guard>,
}

/// What [`EventLog::guarded`] keeps: where this device's log length is
/// recorded, and where backups are (named when the guard refuses to append).
#[derive(Debug, Clone)]
struct Guard {
    length_file: PathBuf,
    backups: PathBuf,
}

/// This device's log is shorter than the length recorded after anipv last
/// appended to it (see [`EventLog::guarded`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shrunk {
    /// Its length now (0 when it is gone).
    pub now: u64,
    /// The length recorded.
    pub recorded: u64,
}

impl std::fmt::Display for Shrunk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { now, recorded } = self;
        write!(f, "is {now} bytes, shorter than the {recorded} anipv last wrote")
    }
}

impl EventLog {
    /// Open (and create) the events directory for `device`.
    pub fn open(dir: impl Into<PathBuf>, device: impl Into<String>) -> Result<Self> {
        let dir = dir.into();
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {dir}", dir = dir.display()))?;
        let device = sanitize_device(&device.into());
        Ok(Self { dir, device, guard: None })
    }

    /// Guard this device's log against appending to it once it was cut
    /// short or replaced (a crash, a sync tool restoring an older copy,
    /// another device with the same name): after each append its length is
    /// recorded in `guard_dir`, and an append to a log shorter than that is
    /// refused, naming `backups` (see [`backup`]), so the history that is
    /// gone isn't buried under new events and synced to other devices.
    ///
    /// The log only ever grows, so a length recorded by another anipv
    /// process appending at the same time is never more than the file holds.
    #[must_use]
    pub fn guarded(mut self, guard_dir: &Path, backups: &Path) -> Self {
        let length_file = guard_dir.join(format!("{device}.jsonl.length", device = self.device));
        self.guard = Some(Guard { length_file, backups: backups.to_path_buf() });
        self
    }

    /// Whether this device's log is shorter than the guard recorded (see
    /// [`EventLog::guarded`]); `None` when it isn't, nothing is recorded for
    /// this log, or its length can't be told.
    pub fn shrunk(&self) -> Option<Shrunk> {
        let guard = self.guard.as_ref()?;
        let text = std::fs::read_to_string(&guard.length_file).ok()?;
        let mut lines = text.lines();
        let (recorded, file) = (lines.next()?.parse().ok()?, lines.next()?);
        let own = self.own_file();
        // Recorded for another folder's log (`events_dir` changed): says nothing about this one.
        if Path::new(file) != own {
            return None;
        }
        // A folder that is gone (an unmounted share) or a file that can't be
        // looked at isn't a log that was cut: writing fails on its own then.
        let now = match std::fs::metadata(&own) {
            Ok(m) => m.len(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && self.dir.is_dir() => 0,
            Err(_) => return None,
        };
        (now < recorded).then_some(Shrunk { now, recorded })
    }

    /// The error [`EventLog::append_events`] refuses with when the log shrank.
    fn shrunk_error(&self, s: Shrunk, guard: &Guard) -> anyhow::Error {
        let length_file = guard.length_file.display();
        let restore = match backup::newest(&guard.backups) {
            Some(dir) => format!("restore it from {dir}", dir = dir.display()),
            None => format!("restore it if you can (no backup is in {dir} yet)", dir = guard.backups.display()),
        };
        anyhow::anyhow!(
            "{own} {s}: it was cut short or replaced (a crash, a sync tool, another device named {device:?}?), \
             so nothing was written to it. Keep a copy of it (it may hold events newer than any backup), \
             {restore}, then delete {length_file} so anipv writes to it again; if you shortened it on purpose, \
             only delete {length_file}",
            own = self.own_file().display(),
            device = self.device,
        )
    }

    /// The device name used for new events.
    pub fn device(&self) -> &str {
        &self.device
    }

    /// The events directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Path of this device's log file.
    pub fn own_file(&self) -> PathBuf {
        self.dir.join(format!("{device}.jsonl", device = self.device))
    }

    /// Append events stamped with the current time.
    pub fn append(&self, bodies: impl IntoIterator<Item = EventBody>) -> Result<Recorded> {
        let ts = now();
        let events: Vec<Event> = bodies.into_iter().map(|body| Event::new(ts, self.device.as_str(), body)).collect();
        let written = self.append_events(&events)?;
        Ok(Recorded { events, written })
    }

    /// Append fully formed events (e.g. imported with historical timestamps).
    /// Returns the length of their lines in bytes (not counting a newline
    /// written first to end a cut-off last line, see [`EventLog::merge`]).
    pub fn append_events(&self, events: &[Event]) -> Result<u64> {
        if events.is_empty() {
            return Ok(0);
        }
        // Serialize first: an event that can't be written leaves the file alone.
        let mut lines = String::new();
        for e in events {
            lines.push_str(&serde_json::to_string(e)?);
            lines.push('\n');
        }
        if let (Some(s), Some(guard)) = (self.shrunk(), &self.guard) {
            return Err(self.shrunk_error(s, guard));
        }
        let path = self.own_file();
        let mut f = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(&path)
            .with_context(|| format!("opening {path}", path = path.display()))?;
        let written = lines.len() as u64;
        // A crash or a sync tool can leave half a line at the end; start on a
        // fresh line so the new events aren't glued onto it and lost with it.
        if !ends_with_newline(&mut f)? {
            lines.insert(0, '\n');
        }
        f.write_all(lines.as_bytes())?;
        f.sync_data()?;
        // The events are written either way; a length that can't be recorded
        // only leaves the guard with an older, smaller one.
        // A hint, not history: written without waiting for the disk (lost in
        // a crash, it is just an older, smaller length).
        if let Some(guard) = &self.guard
            && let Ok(m) = f.metadata()
        {
            let text = format!("{len}\n{own}\n", len = m.len(), own = path.display());
            let _ = crate::config::replace_file_with(&guard.length_file, text.as_bytes(), false);
        }
        Ok(written)
    }

    /// Read and order all events from every device file.
    pub fn load_all(&self) -> Result<Loaded> {
        load_dir(&self.dir)
    }

    /// [`EventLog::load_all`], kept with what the log files looked like, so
    /// [`EventLog::refresh`] reads them again only when they change.
    pub fn load_cached(&self) -> Result<CachedLog> {
        // Stamped first: a change made while reading is seen by the next refresh.
        let mut stamps = stamps(&self.dir)?;
        let Tagged { events, errors, unreadable, files } = load_tagged(&self.dir)?;
        // A file that could not be read is read again on every refresh until
        // it can be: fixing its permissions changes neither its length nor its
        // modification time. (One that becomes unreadable after it was read
        // keeps what was read until it changes.)
        stamps.retain(|s| !unreadable.iter().any(|(name, _)| *name == s.0));
        let unreadable = unreadable.into_iter().map(|(_, error)| error).collect();
        let (events, tags) = events.into_iter().unzip();
        Ok(CachedLog { events, tags, files, errors, unreadable, stamps })
    }

    /// Read the log again if any log file changed since `cache` was read
    /// (another device's events arriving, another anipv process writing).
    /// Returns whether it did.
    ///
    /// A folder that is gone (an unmounted share, say) is an error, not an
    /// empty history: the events read before are kept.
    pub fn refresh(&self, cache: &mut CachedLog) -> Result<bool> {
        let now = stamps(&self.dir)?;
        if now == cache.stamps {
            return Ok(false);
        }
        if now.is_empty() && !self.dir.is_dir() {
            bail!("the event log folder {dir} is missing", dir = self.dir.display());
        }
        *cache = self.load_cached()?;
        Ok(true)
    }

    /// Add events just appended by [`EventLog::append`] to `cache`, where
    /// reading the log again would put them, without reading it again.
    pub fn merge(&self, cache: &mut CachedLog, recorded: Recorded) {
        let Recorded { events: recorded, written } = recorded;
        if recorded.is_empty() {
            return;
        }
        // This device's file grew by exactly these lines unless something else
        // wrote to it too (or a cut-off last line had to be ended first); then
        // its stamp stays stale and the next refresh reads it.
        let own = self.own_file();
        let name = own.file_name().unwrap_or_default();
        match (cache.stamps.binary_search_by(|s| s.0.as_os_str().cmp(name)), stamp(&own)) {
            (Ok(i), Some(now)) if cache.stamps[i].1 + written == now.1 => cache.stamps[i] = now,
            (Err(i), Some(now)) if now.1 == written => cache.stamps.insert(i, now),
            _ => {}
        }
        add_events(cache, name, recorded);
    }
}

/// Events just appended to this device's log (see [`EventLog::append`]).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Recorded {
    /// The events, as written.
    pub events: Vec<Event>,
    /// The length of their lines in bytes, as [`EventLog::append_events`]
    /// returns it, so [`EventLog::merge`] need not serialize them again.
    pub written: u64,
}

/// The event log as last read (see [`EventLog::load_cached`]).
#[derive(Debug, Clone, Default)]
pub struct CachedLog {
    events: Vec<Event>,
    /// Where each event is in the log (see [`Tag`]).
    tags: Vec<Tag>,
    /// `(file name, lines read)` of each log file, in path order (the order
    /// the file indices in `tags` follow).
    files: Vec<(std::ffi::OsString, usize)>,
    /// What could not be read, as [`Loaded::errors`].
    errors: Vec<String>,
    /// The errors for whole files that could not be read (also in `errors`).
    unreadable: Vec<String>,
    /// `(file name, length, modification time)` of each log file, by name
    /// (none for one that could not be read, see [`EventLog::load_cached`]).
    stamps: Vec<Stamp>,
}

impl CachedLog {
    /// The events, ordered as [`EventLog::load_all`] orders them.
    pub fn events(&self) -> &[Event] {
        &self.events
    }

    /// What could not be read when the log was read (see [`Loaded::errors`]).
    pub fn errors(&self) -> &[String] {
        &self.errors
    }

    /// The log files that could not be read at all (no permission, say), as
    /// `file: error`: the history they hold is missing from [`CachedLog::events`].
    pub fn unreadable(&self) -> &[String] {
        &self.unreadable
    }
}

type Stamp = (std::ffi::OsString, u64, Option<std::time::SystemTime>);

/// The `*.jsonl` files in `dir`, sorted by path (none if `dir` is missing).
fn log_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("reading {dir}", dir = dir.display())),
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .collect();
    files.sort();
    Ok(files)
}

/// [`Stamp`]s of the `*.jsonl` files in `dir`, by name.
fn stamps(dir: &Path) -> Result<Vec<Stamp>> {
    // In one directory, sorting by path sorts by name.
    Ok(log_files(dir)?
        .into_iter()
        // A file that can't be stat'ed stamps as empty: once readable, it differs.
        .map(|p| stamp(&p).unwrap_or_else(|| (p.file_name().unwrap_or_default().to_owned(), 0, None)))
        .collect())
}

fn stamp(path: &Path) -> Option<Stamp> {
    let m = std::fs::metadata(path).ok()?;
    Some((path.file_name()?.to_owned(), m.len(), m.modified().ok()))
}

/// Where an event is in the log: `(file index in path order, line)`.
type Tag = (usize, usize);

/// How [`load_dir`] orders events: by `(ts, dev, file, line)`, the last two
/// being the event's tag.
fn log_order(a: (&Event, &Tag), b: (&Event, &Tag)) -> std::cmp::Ordering {
    (a.0.ts, a.0.dev.as_str(), a.1).cmp(&(b.0.ts, b.0.dev.as_str(), b.1))
}

/// Put tagged events in log order (see [`log_order`]).
fn sort_log(events: &mut [(Event, Tag)]) {
    events.sort_by(|(a, ta), (b, tb)| log_order((a, ta), (b, tb)));
}

/// Add events just appended to this device's log (the file named `own`) to
/// `cache` where loading the log again would put them: ordered by
/// `(ts, dev, file, line)` like [`load_dir`], as the next lines of `own`.
fn add_events(cache: &mut CachedLog, own: &std::ffi::OsStr, recorded: Vec<Event>) {
    let fi = match cache.files.binary_search_by(|(n, _)| n.as_os_str().cmp(own)) {
        Ok(fi) => fi,
        Err(fi) => {
            // The file is new: the files after it in path order move up one.
            cache.files.insert(fi, (own.to_owned(), 0));
            for t in &mut cache.tags {
                if t.0 >= fi {
                    t.0 += 1;
                }
            }
            fi
        }
    };
    let mut tagged: Vec<(Event, Tag)> = recorded
        .into_iter()
        .map(|ev| {
            let tag = (fi, cache.files[fi].1);
            cache.files[fi].1 += 1;
            (ev, tag)
        })
        .collect();
    // Events recorded now are almost always the newest: just append them (in
    // order among themselves; an import may bring them in any order).
    sort_log(&mut tagged);
    let in_order = cache
        .events
        .last()
        .zip(cache.tags.last())
        .is_none_or(|newest| tagged.first().is_none_or(|(e, t)| log_order((e, t), newest).is_ge()));
    if in_order {
        for (ev, tag) in tagged {
            cache.events.push(ev);
            cache.tags.push(tag);
        }
        return;
    }
    // Older timestamps (an import, a skewed clock): merge and sort once, not
    // an insert per event.
    let old_events = std::mem::take(&mut cache.events);
    let old_tags = std::mem::take(&mut cache.tags);
    let mut all: Vec<(Event, Tag)> = old_events.into_iter().zip(old_tags).chain(tagged).collect();
    sort_log(&mut all);
    (cache.events, cache.tags) = all.into_iter().unzip();
}

/// Read the events of the log file `path` (number `fi`) into `out`, counting
/// its lines in `lines`.
fn read_log_file(path: &Path, fi: usize, lines: &mut usize, out: &mut Tagged) -> std::io::Result<()> {
    // Read raw bytes: serde validates UTF-8, so a line cut off mid-character
    // (e.g. by a sync tool) is reported and skipped like any malformed line.
    let mut reader = BufReader::new(std::fs::File::open(path)?);
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            return Ok(());
        }
        let i = *lines;
        *lines += 1;
        if line.trim_ascii().is_empty() {
            continue;
        }
        match serde_json::from_slice::<Event>(&line) {
            Ok(ev) => out.events.push((ev, (fi, i))),
            Err(e) => out.errors.push(format!("{file}:{line}: {e}", file = path.display(), line = i + 1)),
        }
    }
}

/// True for an empty file or one whose last byte is `\n`.
fn ends_with_newline(f: &mut std::fs::File) -> std::io::Result<bool> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    if f.metadata()?.len() == 0 {
        return Ok(true);
    }
    f.seek(SeekFrom::End(-1))?;
    let mut last = [0u8];
    f.read_exact(&mut last)?;
    Ok(last[0] == b'\n')
}

/// True for the characters a device name may use as-is in its event log's
/// file name: letters, digits, `-` and `_`.
pub fn is_device_char(c: char) -> bool {
    c.is_alphanumeric() || c == '-' || c == '_'
}

fn sanitize_device(d: &str) -> String {
    let s: String = d.chars().map(|c| if is_device_char(c) { c } else { '_' }).collect();
    if s.is_empty() { "device".into() } else { s }
}

/// Events loaded from disk, plus lines that could not be parsed.
#[derive(Debug, Default)]
pub struct Loaded {
    /// Ordered events.
    pub events: Vec<Event>,
    /// `file:line: error` for each malformed line, `file: error` for a file
    /// that couldn't be read.
    pub errors: Vec<String>,
}

/// Read every `*.jsonl` in `dir` and order events deterministically.
pub fn load_dir(dir: &Path) -> Result<Loaded> {
    let Tagged { events, errors, .. } = load_tagged(dir)?;
    Ok(Loaded { events: events.into_iter().map(|(e, _)| e).collect(), errors })
}

/// [`load_dir`], keeping where each event came from.
#[derive(Default)]
struct Tagged {
    /// The events with their [`Tag`]s, in log order (see [`sort_log`]).
    events: Vec<(Event, Tag)>,
    errors: Vec<String>,
    /// The name and error of each file that could not be read at all (the
    /// error is in `errors` too).
    unreadable: Vec<(std::ffi::OsString, String)>,
    /// `(file name, lines read)` per file, in path order.
    files: Vec<(std::ffi::OsString, usize)>,
}

fn load_tagged(dir: &Path) -> Result<Tagged> {
    let mut out = Tagged::default();
    // Line numbers restart in every file, and two files can hold the same
    // `dev` (a Syncthing conflict copy, two machines with one name), so the
    // file keeps each file's events together.
    for (fi, path) in log_files(dir)?.into_iter().enumerate() {
        // A file that can't be read (no permission, gone since it was listed)
        // is reported like a malformed line, keeping what was read of it: the
        // rest of the history still counts.
        let mut lines = 0;
        let name = path.file_name().unwrap_or_default().to_owned();
        if let Err(e) = read_log_file(&path, fi, &mut lines, &mut out) {
            let error = format!("{path}: {e}", path = path.display());
            out.errors.push(error.clone());
            out.unreadable.push((name.clone(), error));
        }
        out.files.push((name, lines));
    }
    sort_log(&mut out.events);
    Ok(out)
}

/// How a series is linked to `AniList`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Link {
    /// Not set by the user: matched automatically.
    #[default]
    Auto,
    /// Linked by hand to this `AniList` id.
    Manual(u64),
    /// The user removed the link: never auto-match.
    Off,
}

impl Link {
    /// The manually linked id, if any.
    pub fn manual(self) -> Option<u64> {
        match self {
            Self::Manual(id) => Some(id),
            _ => None,
        }
    }
}

/// Series-level state derived from events.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SeriesState {
    /// Current status.
    pub status: SeriesStatus,
    /// Note attached to the last status change.
    pub note: Option<String>,
    /// Display title override.
    pub title: Option<String>,
    /// `AniList` link.
    pub link: Link,
    /// anipv has completed this series automatically before (so it won't
    /// again after the user changes the status back).
    pub auto_completed: bool,
    /// anipv has followed this series automatically before, as the next
    /// entry of its franchise (so it won't again after the user unfollows it).
    pub auto_followed: bool,
    /// The latest status was chosen by the user once the series was already
    /// finished and fully watched (so anipv doesn't complete it).
    pub kept: bool,
    /// Who set the current status.
    pub status_by: SetBy,
    /// How the user set it, when not by hand (see [`StatusVia`]).
    pub status_via: Option<StatusVia>,
    /// Manual episode total.
    pub episodes: Option<u32>,
    /// Where the linked entry starts in its episode numbers (see
    /// [`EventBody::Numbering`]).
    pub numbering: Option<(u32, Option<u64>)>,
    /// Rewatches seen to the end.
    pub rewatched: u32,
    /// When the latest rewatch started: a copy of that event (a log
    /// duplicated by a sync tool) doesn't start another.
    last_rewatch: Option<i64>,
}

/// A rewatch in progress (see [`EventBody::Rewatch`]).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Rewatch {
    /// When it started: its identity.
    pub started: i64,
    /// Later starts while it was in progress (on a device that didn't know of
    /// it yet): the same rewatch, so an end naming one of them ends it.
    also: std::collections::BTreeSet<i64>,
    /// Watch state of the items played in it. It is added to the series' own
    /// once the rewatch ends.
    pub items: HashMap<ItemKey, WatchState>,
}

/// An item's own watch state with what it is in a rewatch added: seen in
/// either is seen (when first, if it was seen before).
pub fn seen_in_either(own: WatchState, again: WatchState) -> WatchState {
    if own.is_watched() || again == WatchState::Unwatched { own } else { again }
}

impl SeriesState {
    /// Whether `status`, set by anipv itself, applies over the current one:
    /// never over one the user chose, except completing what they follow
    /// (unless kept). Another device may have recorded it before the user's
    /// choice was synced to it.
    fn yields_to_auto(&self, status: SeriesStatus) -> bool {
        let completes = status == SeriesStatus::Completed && self.status == SeriesStatus::Following && !self.kept;
        self.status_by != SetBy::User || completes
    }
}

/// How the user set a status, when not by hand: the status event's `via`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatusVia {
    /// Imported from `mpv` commands in fish history (`anipv import-fish`).
    FishImport,
    /// A catch-up: this and the entries before it seen (`anipv catch-up`).
    CatchUp,
    /// A way from a newer version.
    #[serde(other)]
    Unknown,
}

impl StatusVia {
    /// How it reads in `anipv show` (nothing for one from a newer version).
    pub fn label(self) -> Option<&'static str> {
        match self {
            Self::FishImport => Some("from fish history"),
            Self::CatchUp => Some("caught up"),
            Self::Unknown => None,
        }
    }
}

/// Who set a series' current status.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SetBy {
    /// No one: no status was ever recorded (untracked).
    #[default]
    Nobody,
    /// anipv, on its own (`auto`: completed when done, followed as the next entry).
    Anipv,
    /// The user (an untracked status they chose is a decision too).
    User,
}

/// `key` read through `map` (old spelling → current key, see
/// [`State::replay_with`]): the key it maps to, or itself.
pub fn rekey<'a>(map: &'a HashMap<String, String>, key: &'a str) -> &'a str {
    map.get(key).map_or(key, String::as_str)
}

/// Follow alias chains from `key` to its canonical key.
///
/// Two devices can merge in opposite directions before syncing (`a→b` and
/// `b→a`). Every key on such a cycle resolves to the cycle's smallest key, so
/// they all agree on one series instead of swapping places.
pub fn resolve_alias<'a>(aliases: &'a HashMap<String, String>, key: &'a str) -> &'a str {
    // Most keys are not merged anywhere.
    let Some(mut next) = aliases.get(key).map(String::as_str) else { return key };
    let mut path: Vec<&'a str> = vec![key];
    loop {
        if let Some(i) = path.iter().position(|k| *k == next) {
            return path[i..].iter().copied().min().unwrap_or(next);
        }
        path.push(next);
        match aliases.get(next) {
            Some(n) => next = n,
            None => return next,
        }
    }
}

/// Item keys recorded under a label that no file gives any more → the item
/// their file gives now, per canonical series key (see
/// [`State::replay_settled`]).
pub type Relabelled = HashMap<String, HashMap<ItemKey, ItemKey>>;

/// Item events whose file now belongs to another series: canonical key
/// recorded → file name recorded → the series and items that file gives now
/// (see [`State::replay_settled`]).
pub type Moved = HashMap<String, HashMap<String, (String, Vec<ItemKey>)>>;

/// Result of replaying the event log.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct State {
    /// Watch state per resolved series key and item.
    pub items: HashMap<String, HashMap<ItemKey, WatchState>>,
    /// Per-series state, keyed by resolved series key.
    pub series: HashMap<String, SeriesState>,
    /// Rewatches in progress, per resolved series key.
    pub rewatches: HashMap<String, Rewatch>,
    /// Alias map: merged-away key → target key (unresolved, keys read through
    /// the legacy map, see [`rekey`]).
    pub aliases: HashMap<String, String>,
    /// Last file name recorded per series, used as a title hint when the
    /// files themselves are gone.
    pub file_hints: HashMap<String, String>,
}

impl State {
    /// Follow alias chains (cycle-safe) to the canonical series key.
    pub fn resolve<'a>(&'a self, key: &'a str) -> &'a str {
        resolve_alias(&self.aliases, key)
    }

    /// Watch state of an item (unwatched if unknown).
    #[cfg(test)]
    pub fn item(&self, series: &str, item: &ItemKey) -> WatchState {
        self.items.get(self.resolve(series)).and_then(|m| m.get(item)).copied().unwrap_or_default()
    }

    /// [`State::replay_with`] without a key map.
    #[cfg(test)]
    pub fn replay(events: &[Event]) -> Self {
        Self::replay_with(events, &HashMap::new())
    }

    /// Where item events of series `key` go: its rewatch in progress, else
    /// its own watch state.
    fn playing(&mut self, key: String) -> &mut HashMap<ItemKey, WatchState> {
        match self.rewatches.get_mut(&key) {
            Some(r) => &mut r.items,
            None => self.items.entry(key).or_default(),
        }
    }

    /// Replay ordered events into state.
    ///
    /// Merges are settled first; then every event applies, in log order, to its
    /// series' canonical key. "Newest wins" therefore holds for every field,
    /// including items and links recorded under a name that was merged later.
    ///
    /// Every series key an event names (in any event kind, merges included)
    /// is read through `map` (see [`rekey`]) first: keys recorded under an old
    /// spelling (see [`crate::identity::legacy_series_key`]) are treated as
    /// the current key they map to.
    pub fn replay_with(events: &[Event], map: &HashMap<String, String>) -> Self {
        let aliases = settled_aliases(events, map);
        let canonical = canonical_keys(map, &aliases);
        Self::replay_settled(events, aliases, &canonical, &Relabelled::new(), &Moved::new())
    }

    /// [`State::replay_with`] with the merges settled already (`aliases`
    /// from [`settled_aliases`], `canonical` from [`canonical_keys`]), and
    /// every item event read through `relabelled`: an item recorded under a
    /// label its file no longer has counts as the item the file gives now.
    /// An item event in `moved` counts for the series and item given there.
    pub fn replay_settled(
        events: &[Event],
        aliases: HashMap<String, String>,
        canonical: &HashMap<String, String>,
        relabelled: &Relabelled,
        moved: &Moved,
    ) -> Self {
        let mut state = Self::default();
        for ev in events {
            // An item of a kind from a newer version: the line stays in the
            // log, but means nothing here (no item, no watch state).
            if ev.body.item().is_some_and(|i| !i.kind.is_known()) {
                continue;
            }
            // Merges are settled above; every other event is about one series.
            let Some(series) = ev.body.series() else { continue };
            let mut key = rekey(canonical, series).to_string();
            // An item event whose file belongs to another series now counts
            // there: as the same item if the file gives it, else as the one
            // item the file gives.
            let mut moved_item = None;
            if let (Some(item), Some(file)) = (ev.body.item(), ev.body.file())
                && let Some((to, items)) = moved.get(&key).and_then(|files| files.get(file))
                && let Some(now) =
                    items.iter().find(|i| *i == item).or(if let [only] = &items[..] { Some(only) } else { None })
            {
                key.clone_from(to);
                moved_item = Some(now);
            }
            let item_now =
                |key: &str, item: &ItemKey| moved_item.unwrap_or_else(|| relabel(relabelled, key, item)).clone();
            match &ev.body {
                EventBody::Watched { item, file, .. } => {
                    if let Some(f) = file {
                        state.file_hints.insert(key.clone(), f.clone());
                    }
                    let item = item_now(&key, item);
                    state.playing(key).insert(item, WatchState::Watched { at: ev.ts });
                }
                EventBody::Progress { item, pos, dur, .. } => {
                    let item = item_now(&key, item);
                    let slot = state.playing(key).entry(item).or_default();
                    // Re-watching doesn't un-watch.
                    if !slot.is_watched() {
                        // Older logs may carry a duration of 0 for "unknown".
                        let dur = dur.filter(|d| *d > 0.0);
                        *slot = WatchState::Started { pos: *pos, dur, at: ev.ts };
                    }
                }
                EventBody::Unwatched { item, .. } => {
                    let item = item_now(&key, item);
                    if let Some(r) = state.rewatches.get_mut(&key) {
                        r.items.remove(&item);
                    }
                    state.items.entry(key).or_default().insert(item, WatchState::Unwatched);
                }
                EventBody::RewatchReset { item, .. } => {
                    let item = item_now(&key, item);
                    if let Some(r) = state.rewatches.get_mut(&key) {
                        r.items.remove(&item);
                    }
                }
                EventBody::Rewatch { .. } => {
                    let s = state.series.entry(key.clone()).or_default();
                    if let Some(r) = state.rewatches.get_mut(&key) {
                        if r.started != ev.ts {
                            r.also.insert(ev.ts);
                        }
                    } else if s.last_rewatch != Some(ev.ts) {
                        s.last_rewatch = Some(ev.ts);
                        state.rewatches.insert(key, Rewatch { started: ev.ts, ..Rewatch::default() });
                    }
                }
                EventBody::RewatchEnd { started, finished, .. } => {
                    let ends = |r: &Rewatch| r.started == *started || r.also.contains(started);
                    if !state.rewatches.get(&key).is_some_and(ends) {
                        continue;
                    }
                    let seen = state.rewatches.remove(&key).unwrap_or_default();
                    state.series.entry(key.clone()).or_default().rewatched += u32::from(*finished);
                    let items = state.items.entry(key).or_default();
                    for (item, now) in seen.items {
                        let slot = items.entry(item).or_default();
                        // Seen again: from then on.
                        *slot = if now.is_watched() { now } else { seen_in_either(*slot, now) };
                    }
                }
                EventBody::SeriesStatus { status, note, auto, keep, via, .. } => {
                    let s = state.series.entry(key).or_default();
                    s.auto_completed |= *auto && *status == SeriesStatus::Completed;
                    s.auto_followed |= *auto && *status == SeriesStatus::Following;
                    if *auto && !s.yields_to_auto(*status) {
                        continue;
                    }
                    s.status = *status;
                    s.note.clone_from(note);
                    s.kept = *keep;
                    s.status_by = if *auto { SetBy::Anipv } else { SetBy::User };
                    s.status_via = *via;
                }
                EventBody::Title { title, .. } => {
                    state.series.entry(key).or_default().title = Some(title.clone());
                }
                EventBody::Meta { anilist, episodes, .. } => {
                    let s = state.series.entry(key).or_default();
                    if let Some(id) = anilist {
                        s.link = Link::Manual(*id);
                    }
                    if episodes.is_some() {
                        s.episodes = *episodes;
                    }
                }
                EventBody::Unlink { .. } => {
                    state.series.entry(key).or_default().link = Link::Off;
                }
                EventBody::Numbering { first, anilist, .. } => {
                    state.series.entry(key).or_default().numbering = Some((*first, *anilist));
                }
                EventBody::Alias { .. }
                | EventBody::Unalias { .. }
                | EventBody::Split { .. }
                | EventBody::Unsplit { .. }
                | EventBody::Unknown => {}
            }
        }
        state.aliases = aliases;
        state
    }
}

/// `item` of series `key` as it is now (see [`Relabelled`]).
fn relabel<'a>(relabelled: &'a Relabelled, key: &str, item: &'a ItemKey) -> &'a ItemKey {
    // An episode has no label to change (and most item events are episodes).
    if item.kind == ItemKind::Episode {
        return item;
    }
    relabelled.get(key).and_then(|m| m.get(item)).unwrap_or(item)
}

/// Every key that names a series other than by its own key → that key:
/// legacy spellings (`map`, see [`rekey`]) and merged-away keys (`aliases`,
/// as settled, see [`resolve_alias`]), each followed through both. Any other
/// key is its series' own.
pub fn canonical_keys(map: &HashMap<String, String>, aliases: &HashMap<String, String>) -> HashMap<String, String> {
    map.keys()
        .chain(aliases.keys())
        .filter_map(|k| {
            let to = resolve_alias(aliases, rekey(map, k));
            (to != k).then(|| (k.clone(), to.to_string()))
        })
        .collect()
}

/// The merges in effect after `events` (merged-away key → the key it was
/// merged into), every key read through `map` (see [`rekey`]).
pub fn settled_aliases(events: &[Event], map: &HashMap<String, String>) -> HashMap<String, String> {
    let mut aliases = HashMap::new();
    for ev in events {
        match &ev.body {
            EventBody::Alias { from, to } => {
                let (from, to) = (rekey(map, from), rekey(map, to));
                if from != to {
                    aliases.insert(from.to_string(), to.to_string());
                }
            }
            EventBody::Unalias { from } => {
                aliases.remove(rekey(map, from));
            }
            _ => {}
        }
    }
    aliases
}

/// The folders split off their series after `events` (see
/// [`EventBody::Split`]): `(root, dir)`, sorted.
pub fn settled_splits(events: &[Event]) -> Vec<(String, String)> {
    let mut splits = std::collections::BTreeSet::new();
    for ev in events {
        match &ev.body {
            EventBody::Split { root, dir } => {
                splits.insert((root.clone(), dir.clone()));
            }
            EventBody::Unsplit { root, dir } => {
                splits.remove(&(root.clone(), dir.clone()));
            }
            _ => {}
        }
    }
    splits.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{EpNo, ItemKind};
    use proptest::prelude::*;

    use Event as E;

    fn ev(ts: i64, dev: &str, body: EventBody) -> Event {
        E::new(ts, dev, body)
    }

    fn watched(series: &str, n: u32) -> EventBody {
        EventBody::watched(series, ItemKey::episode(EpNo::new(n)))
    }

    #[test]
    fn json_shape() {
        let e = ev(10, "desk", watched("one piece", 1180));
        let j = serde_json::to_string(&e).unwrap();
        assert_eq!(
            j,
            r#"{"ts":10,"dev":"desk","e":"watched","series":"one piece","item":{"kind":"episode","ep":"1180"}}"#
        );
        assert_eq!(serde_json::from_str::<Event>(&j).unwrap(), e);
    }

    #[test]
    fn unknown_events_and_fields_are_tolerated() {
        let e: Event = serde_json::from_str(r#"{"ts":1,"dev":"x","e":"from_the_future","foo":1}"#).unwrap();
        assert_eq!(e.body, EventBody::Unknown);
        // Newer versions may add fields to existing kinds.
        let e: Event = serde_json::from_str(
            r#"{"ts":1,"dev":"x","e":"watched","series":"s","item":{"kind":"episode","ep":"1","future":true},"rating":5}"#,
        )
        .unwrap();
        assert_eq!(e.body, watched("s", 1));
    }

    /// A status's `via` is written only when there is one, and one from a
    /// newer version reads as `Unknown` instead of failing the line.
    /// A numbering is written as `numbering` with its `first` and the entry
    /// it was set for, read back (an older line without the entry too), and
    /// the last one for a series is its numbering.
    #[test]
    fn numbering_round_trips_and_the_last_wins() {
        let e = ev(1, "a", EventBody::Numbering { series: "sbr".into(), first: 2, anilist: Some(5) });
        let j = serde_json::to_string(&e).unwrap();
        assert!(j.contains(r#""e":"numbering","series":"sbr","first":2,"anilist":5"#), "{j}");
        assert_eq!(serde_json::from_str::<Event>(&j).unwrap(), e);
        let old: Event =
            serde_json::from_str(r#"{"ts":1,"dev":"a","e":"numbering","series":"sbr","first":3}"#).unwrap();
        assert_eq!(State::replay(&[old]).series["sbr"].numbering, Some((3, None)));
        let later = ev(2, "a", EventBody::Numbering { series: "sbr".into(), first: 1, anilist: Some(5) });
        assert_eq!(State::replay(&[e, later]).series["sbr"].numbering, Some((1, Some(5))));
    }

    #[test]
    fn status_via_round_trips() {
        let body = |via| EventBody::SeriesStatus {
            series: "s".into(),
            status: SeriesStatus::Following,
            note: None,
            auto: false,
            keep: false,
            via,
        };
        let e = Event { ts: 1, dev: "x".into(), body: body(Some(StatusVia::FishImport)) };
        let j = serde_json::to_string(&e).unwrap();
        assert_eq!(
            j,
            r#"{"ts":1,"dev":"x","e":"series_status","series":"s","status":"following","via":"fish_import"}"#
        );
        assert_eq!(serde_json::from_str::<Event>(&j).unwrap(), e);
        let plain = serde_json::to_string(&Event { body: body(None), ..e }).unwrap();
        assert!(!plain.contains("via"), "{plain}");
        let future: Event = serde_json::from_str(
            r#"{"ts":1,"dev":"x","e":"series_status","series":"s","status":"following","via":"telepathy"}"#,
        )
        .unwrap();
        assert_eq!(future.body, body(Some(StatusVia::Unknown)));
    }

    /// An item kind from a newer version doesn't fail its line: the event is
    /// read and stays in the log, but builds no state, and its neighbours apply.
    #[test]
    fn unknown_item_kinds_are_kept_but_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let log = EventLog::open(dir.path(), "desk").unwrap();
        let file = dir.path().join("desk.jsonl");
        let future = r#"{"ts":2,"dev":"desk","e":"watched","series":"x","item":{"kind":"ova2","ep":"1","tags":["a"]},"file":"x.mkv","rating":5}"#;
        let progress = r#"{"ts":3,"dev":"desk","e":"progress","series":"x","item":{"kind":"ova2","ep":"2"},"pos":5.0}"#;
        let text = format!(
            "{first}\n{future}\n{progress}\n{last}\n",
            first = r#"{"ts":1,"dev":"desk","e":"watched","series":"x","item":{"kind":"episode","ep":"1"}}"#,
            last = r#"{"ts":4,"dev":"desk","e":"watched","series":"x","item":{"kind":"episode","ep":"3"}}"#
        );
        std::fs::write(&file, &text).unwrap();

        let loaded = log.load_all().unwrap();
        assert!(loaded.errors.is_empty(), "{errors:?}", errors = loaded.errors);
        assert_eq!(loaded.events.len(), 4, "the unknown-kind events are read, not dropped");
        assert_eq!(loaded.events[1].body.item().unwrap().kind, ItemKind::Unknown);

        let state = State::replay(&loaded.events);
        let ep = |n| ItemKey::episode(EpNo::new(n));
        assert!(state.item("x", &ep(1)).is_watched());
        assert!(state.item("x", &ep(3)).is_watched(), "lines after it still apply");
        assert_eq!(state.items["x"].len(), 2, "no item, no watch state for the unknown kind");
        assert!(state.items["x"].keys().all(|i| i.kind.is_known()));
        assert!(state.file_hints.is_empty(), "not even a file hint: {file_hints:?}", file_hints = state.file_hints);

        // Appending leaves what is already in the file as it was.
        log.append_events(&[ev(5, "desk", watched("x", 4))]).unwrap();
        assert!(std::fs::read_to_string(&file).unwrap().starts_with(&text));
    }

    /// This version never writes an item of a kind it doesn't know.
    #[test]
    fn unknown_item_kinds_are_never_written() {
        let dir = tempfile::tempdir().unwrap();
        let log = EventLog::open(dir.path(), "desk").unwrap();
        let unknown = ItemKey { kind: ItemKind::Unknown, ep: Some(EpNo::new(1)), label: String::new() };
        let e = ev(1, "desk", EventBody::watched("x", unknown));
        assert!(log.append_events(&[e]).is_err());
        assert!(!log.own_file().exists(), "nothing is created for a refused event");
    }

    #[test]
    fn keys_an_event_names() {
        let keys = |b: EventBody| b.keys().map(str::to_string).collect::<Vec<_>>();
        assert_eq!(keys(EventBody::Alias { from: "a".into(), to: "b".into() }), ["a", "b"]);
        assert_eq!(keys(EventBody::Unalias { from: "a".into() }), ["a"]);
        assert_eq!(keys(EventBody::Unlink { series: "s".into() }), ["s"]);
        assert!(keys(EventBody::Unknown).is_empty());
    }

    /// Re-keying covers every event kind (items, status, merges, titles, links),
    /// and the result is what replaying the log written under the new key gives.
    #[test]
    fn replay_with_rekey_reads_old_keys_as_the_new_one() {
        let rekey = HashMap::from([("old".to_string(), "new".to_string())]);
        let ep = ItemKey::episode(EpNo::new(1));
        let bodies = |k: &str| {
            vec![
                watched(k, 1),
                EventBody::Progress {
                    series: k.into(),
                    item: ItemKey::episode(EpNo::new(2)),
                    pos: 3.0,
                    dur: None,
                    file: None,
                },
                EventBody::Unwatched {
                    series: k.into(),
                    item: ItemKey::episode(EpNo::new(3)),
                    file: Some("f.mkv".into()),
                },
                EventBody::status(k, SeriesStatus::Paused, Some("n".into())),
                EventBody::Title { series: k.into(), title: "T".into() },
                EventBody::Meta { series: k.into(), anilist: Some(4), episodes: Some(5) },
                EventBody::Alias { from: "x".into(), to: k.into() },
                EventBody::Alias { from: k.into(), to: "y".into() },
                EventBody::Unalias { from: "x".into() },
                EventBody::Unlink { series: k.into() },
                EventBody::Numbering { series: k.into(), first: 2, anilist: None },
            ]
        };
        let log = |k: &str| -> Vec<Event> {
            bodies(k).into_iter().enumerate().map(|(i, b)| ev(i64::try_from(i).unwrap(), "a", b)).collect()
        };
        let migrated = State::replay_with(&log("old"), &rekey);
        assert_eq!(migrated, State::replay(&log("new")));
        assert!(migrated.item("new", &ep).is_watched());
        assert!(migrated.items.keys().all(|k| k == "y") && migrated.series.keys().all(|k| k == "y"), "merged into y");
        assert_eq!(migrated.aliases.get("new").map(String::as_str), Some("y"));
    }

    #[test]
    fn replay_basic() {
        let ep = ItemKey::episode(EpNo::new(3));
        let events = vec![
            ev(
                1,
                "a",
                EventBody::Progress { series: "x".into(), item: ep.clone(), pos: 10.0, dur: Some(100.0), file: None },
            ),
            ev(2, "a", watched("x", 3)),
            ev(
                3,
                "a",
                EventBody::Progress { series: "x".into(), item: ep.clone(), pos: 5.0, dur: Some(100.0), file: None },
            ),
        ];
        let s = State::replay(&events);
        assert_eq!(s.item("x", &ep), WatchState::Watched { at: 2 }, "rewatch progress keeps watched");
        let mut events = events;
        events.push(ev(4, "a", EventBody::Unwatched { series: "x".into(), item: ep.clone(), file: None }));
        assert_eq!(State::replay(&events).item("x", &ep), WatchState::Unwatched);
    }

    #[test]
    fn logged_zero_duration_reads_as_unknown() {
        let ep = ItemKey::episode(EpNo::new(1));
        let events = vec![ev(
            1,
            "a",
            EventBody::Progress { series: "x".into(), item: ep.clone(), pos: 40.0, dur: Some(0.0), file: None },
        )];
        let st = State::replay(&events).item("x", &ep);
        assert_eq!(st, WatchState::Started { pos: 40.0, dur: None, at: 1 });
        assert_eq!(st.fraction(), None);
    }

    #[test]
    fn aliases_merge_history() {
        let events = vec![
            ev(1, "a", watched("seitokai ni mo ana wa aru", 1)),
            ev(2, "a", watched("even the student council has its holes", 2)),
            ev(3, "a", EventBody::status("seitokai ni mo ana wa aru", SeriesStatus::Following, None)),
            ev(
                4,
                "a",
                EventBody::Alias {
                    from: "even the student council has its holes".into(),
                    to: "seitokai ni mo ana wa aru".into(),
                },
            ),
        ];
        let s = State::replay(&events);
        let canon = "seitokai ni mo ana wa aru";
        assert!(s.item(canon, &ItemKey::episode(EpNo::new(2))).is_watched());
        assert!(s.item("even the student council has its holes", &ItemKey::episode(EpNo::new(1))).is_watched());
        assert_eq!(s.series[canon].status, SeriesStatus::Following);
    }

    #[test]
    fn unwatching_after_a_merge_sticks() {
        let ep2 = ItemKey::episode(EpNo::new(2));
        let events = vec![
            ev(2, "a", watched("old name", 2)),
            ev(3, "a", EventBody::Alias { from: "old name".into(), to: "new name".into() }),
            ev(100, "a", EventBody::Unwatched { series: "new name".into(), item: ep2.clone(), file: None }),
        ];
        assert_eq!(State::replay(&events).item("new name", &ep2), WatchState::Unwatched);
    }

    #[test]
    fn unlink_is_remembered_and_wins_across_merges() {
        let events = vec![
            ev(1, "a", EventBody::Meta { series: "old name".into(), anilist: Some(5), episodes: None }),
            ev(2, "a", EventBody::Alias { from: "old name".into(), to: "new name".into() }),
            ev(3, "a", EventBody::Unlink { series: "new name".into() }),
            ev(4, "a", EventBody::Meta { series: "new name".into(), anilist: None, episodes: Some(12) }),
        ];
        let s = &State::replay(&events).series["new name"];
        assert_eq!(s.link, Link::Off);
        assert_eq!(s.episodes, Some(12), "an episodes-only event leaves the link alone");
    }

    #[test]
    fn alias_cycles_terminate() {
        let events = vec![
            ev(1, "a", EventBody::Alias { from: "a".into(), to: "b".into() }),
            ev(2, "a", EventBody::Alias { from: "b".into(), to: "a".into() }),
        ];
        let s = State::replay(&events);
        // Both keys end up as one series, not swapped.
        assert_eq!(s.resolve("a"), "a");
        assert_eq!(s.resolve("b"), "a");
        // A longer chain leading into a cycle resolves to the same key.
        let mut aliases: HashMap<String, String> = HashMap::new();
        for (f, t) in [("x", "c"), ("c", "d"), ("d", "e"), ("e", "c")] {
            aliases.insert(f.into(), t.into());
        }
        for k in ["x", "c", "d", "e"] {
            assert_eq!(resolve_alias(&aliases, k), "c");
        }
    }

    #[test]
    fn log_roundtrip_multi_device() {
        let dir = tempfile::tempdir().unwrap();
        let desk = EventLog::open(dir.path(), "desk").unwrap();
        let laptop = EventLog::open(dir.path(), "lap top").unwrap();
        assert_eq!(laptop.device(), "lap_top");
        desk.append_events(&[ev(5, "desk", watched("x", 2))]).unwrap();
        laptop.append_events(&[ev(3, "lap_top", watched("x", 1))]).unwrap();
        std::fs::write(dir.path().join("broken.jsonl"), b"not json\n\n{\"ts\":1,\"dev\":\"x\xff\"}\n").unwrap();
        std::fs::write(dir.path().join("ignored.txt"), "whatever").unwrap();
        let loaded = desk.load_all().unwrap();
        assert_eq!(loaded.events.len(), 2);
        assert_eq!(loaded.events[0].ts, 3);
        assert_eq!(
            loaded.errors.len(),
            2,
            "bad JSON and invalid UTF-8 are both reported: {errors:?}",
            errors = loaded.errors
        );
    }

    /// Two files can carry the same `dev` (a Syncthing conflict copy, two
    /// machines with one name). Line numbers restart per file, so events with
    /// equal `(ts, dev)` stay grouped by file (in path order), not interleaved.
    #[test]
    fn same_device_in_two_files_does_not_interleave() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, series: [&str; 2]| {
            let text: String =
                series.iter().map(|s| serde_json::to_string(&ev(1, "desk", watched(s, 1))).unwrap() + "\n").collect();
            std::fs::write(dir.path().join(name), text).unwrap();
        };
        write("desk.jsonl", ["a1", "a2"]);
        write("desk.sync-conflict-20260101-000000-ABCDEF.jsonl", ["b1", "b2"]);
        let loaded = load_dir(dir.path()).unwrap();
        let order: Vec<&str> = loaded.events.iter().filter_map(|e| e.body.series()).collect();
        assert_eq!(order, ["a1", "a2", "b1", "b2"]);
    }

    /// Events merged into a cached log land where a fresh read puts them,
    /// also next to a conflict copy of this device's file with events from
    /// the same second (ordered by file, then line), and when the device's
    /// own file is new and sorts before other files.
    #[test]
    fn merged_events_are_ordered_like_a_fresh_read() {
        let dir = tempfile::tempdir().unwrap();
        let desk = EventLog::open(dir.path(), "desk").unwrap();
        let now = now();
        let line = |s: &str, ts| serde_json::to_string(&ev(ts, "desk", watched(s, 1))).unwrap() + "\n";
        // Files after desk.jsonl in path order, both carrying dev "desk"
        // (the second one never has its index refreshed below).
        // One event a second for a while: the appends below share a second with one.
        let conflict: String = (0..10).map(|d| line(&format!("c{d}"), now + d)).collect();
        std::fs::write(dir.path().join("desk.sync-conflict-20260101-000000-ABCDEF.jsonl"), conflict).unwrap();
        std::fs::write(dir.path().join("zed.jsonl"), line("z", now)).unwrap();
        let mut cache = desk.load_cached().unwrap();
        for n in 1..=3 {
            let recorded = desk.append([watched("own", n), watched("own2", n)]).unwrap();
            desk.merge(&mut cache, recorded);
            assert!(!desk.refresh(&mut cache).unwrap(), "own append {n}");
            assert_eq!(cache.events(), desk.load_all().unwrap().events, "append {n}");
        }
    }

    /// A batch of old timestamps (an import) lands where a fresh read puts
    /// it, among newer events and those of other files.
    #[test]
    fn merged_bulk_events_with_old_timestamps_are_ordered_like_a_fresh_read() {
        let dir = tempfile::tempdir().unwrap();
        let desk = EventLog::open(dir.path(), "desk").unwrap();
        let now = now();
        let line = |s: &str, ts| serde_json::to_string(&ev(ts, "desk", watched(s, 1))).unwrap() + "\n";
        std::fs::write(
            dir.path().join("zed.jsonl"),
            (0..20).map(|d| line(&format!("z{d}"), now + d)).collect::<String>(),
        )
        .unwrap();
        let mut cache = desk.load_cached().unwrap();
        // Out of order on purpose, some sharing a second with existing events.
        let batch: Vec<Event> = [now + 5, now - 1000, now + 5, now - 7, now + 30, now - 1000, now]
            .iter()
            .enumerate()
            .map(|(i, ts)| ev(*ts, "desk", watched(&format!("old{i}"), 1)))
            .collect();
        let written = desk.append_events(&batch).unwrap();
        desk.merge(&mut cache, Recorded { events: batch, written });
        assert!(!desk.refresh(&mut cache).unwrap());
        assert_eq!(cache.events(), desk.load_all().unwrap().events);
    }

    /// A batch that is all newer than the cache but not sorted itself (an
    /// import) is ordered like a fresh read.
    #[test]
    fn merged_unsorted_newer_batch_is_ordered_like_a_fresh_read() {
        let dir = tempfile::tempdir().unwrap();
        let desk = EventLog::open(dir.path(), "desk").unwrap();
        let now = now();
        let mut cache = desk.load_cached().unwrap();
        let first = desk.append_events(&[ev(now, "desk", watched("a", 1))]).unwrap();
        desk.merge(&mut cache, Recorded { events: vec![ev(now, "desk", watched("a", 1))], written: first });
        let batch: Vec<Event> = [now + 300, now + 200, now + 250]
            .iter()
            .enumerate()
            .map(|(i, ts)| ev(*ts, "desk", watched(&format!("n{i}"), 1)))
            .collect();
        let written = desk.append_events(&batch).unwrap();
        desk.merge(&mut cache, Recorded { events: batch, written });
        assert!(!desk.refresh(&mut cache).unwrap());
        assert_eq!(cache.events(), desk.load_all().unwrap().events);
    }

    /// A half-written last line (crash, full disk) costs only itself: the
    /// next append starts on a new line.
    #[test]
    fn append_after_a_truncated_line_keeps_new_events() {
        let dir = tempfile::tempdir().unwrap();
        let log = EventLog::open(dir.path(), "desk").unwrap();
        log.append_events(&[ev(1, "desk", watched("x", 1))]).unwrap();
        let file = dir.path().join("desk.jsonl");
        let mut text = std::fs::read_to_string(&file).unwrap();
        text.push_str(r#"{"ts":2,"dev":"de"#);
        std::fs::write(&file, text).unwrap();
        log.append_events(&[ev(3, "desk", watched("x", 2))]).unwrap();
        let loaded = log.load_all().unwrap();
        assert_eq!(loaded.events.iter().map(|e| e.ts).collect::<Vec<_>>(), [1, 3]);
        assert_eq!(loaded.errors.len(), 1, "{errors:?}", errors = loaded.errors);
    }

    /// A guarded log that was cut short or replaced takes no more events, and
    /// the error says where a backup is and how to go on; other devices' logs
    /// don't count, and a log without a recorded length (a new guard, a new
    /// data folder) is appended to as before.
    #[test]
    fn a_guarded_log_that_shrank_takes_no_events() {
        let dir = tempfile::tempdir().unwrap();
        let (events, data) = (dir.path().join("events"), dir.path().join("data"));
        std::fs::create_dir_all(&data).unwrap();
        let log = EventLog::open(&events, "desk").unwrap().guarded(&data, &data.join("backups"));
        log.append_events(&[ev(1, "desk", watched("x", 1))]).unwrap();
        log.append_events(&[ev(2, "desk", watched("x", 2))]).unwrap();
        let own = events.join("desk.jsonl");
        let full = std::fs::read(&own).unwrap();
        assert_eq!(log.shrunk(), None);
        EventLog::open(&events, "laptop").unwrap().append_events(&[ev(3, "laptop", watched("y", 1))]).unwrap();

        std::fs::write(&own, "").unwrap();
        let len = u64::try_from(full.len()).unwrap();
        assert_eq!(log.shrunk(), Some(Shrunk { now: 0, recorded: len }));
        let err = format!("{err:#}", err = log.append_events(&[ev(4, "desk", watched("x", 3))]).unwrap_err());
        assert!(err.contains("nothing was written") && err.contains("no backup is in"), "{err}");
        assert!(err.contains("desk.jsonl.length"), "says how to go on: {err}");
        assert_eq!(std::fs::read(&own).unwrap(), b"", "untouched");
        std::fs::remove_file(&own).unwrap();
        assert!(log.append_events(&[ev(4, "desk", watched("x", 3))]).is_err(), "a log that is gone counts too");

        std::fs::create_dir_all(data.join("backups").join("2026-11-17")).unwrap();
        let err = format!("{err:#}", err = log.append_events(&[ev(4, "desk", watched("x", 3))]).unwrap_err());
        assert!(err.contains("restore it from") && err.contains("2026-11-17"), "{err}");

        // Restored: appending goes on.
        std::fs::write(&own, &full).unwrap();
        log.append_events(&[ev(4, "desk", watched("x", 3))]).unwrap();
        assert_eq!(log.load_all().unwrap().events.len(), 4);

        // A backup older than the last append is still shorter: refused until
        // the recorded length is deleted, as the error says.
        let older = &full[..full.len() / 2];
        std::fs::write(&own, older).unwrap();
        let err = format!("{err:#}", err = log.append_events(&[ev(5, "desk", watched("x", 4))]).unwrap_err());
        assert!(err.contains("then delete"), "{err}");

        // Another events folder (`events_dir` changed) isn't held to this one's length.
        let elsewhere =
            EventLog::open(dir.path().join("synced"), "desk").unwrap().guarded(&data, &data.join("backups"));
        assert_eq!(elsewhere.shrunk(), None);
        elsewhere.append_events(&[ev(5, "desk", watched("x", 4))]).unwrap();
        // A folder that is gone (an unmounted share) isn't a log that was cut.
        std::fs::remove_dir_all(dir.path().join("synced")).unwrap();
        assert_eq!(elsewhere.shrunk(), None);
        std::fs::write(&own, older).unwrap();

        // Deleting the recorded length (shortened on purpose) lets it go on too.
        std::fs::write(&own, "").unwrap();
        std::fs::remove_file(data.join("desk.jsonl.length")).unwrap();
        log.append_events(&[ev(5, "desk", watched("x", 4))]).unwrap();
        // An unguarded log never checks.
        std::fs::write(&own, "").unwrap();
        EventLog::open(&events, "desk").unwrap().append_events(&[ev(6, "desk", watched("x", 5))]).unwrap();
    }

    /// A cached log takes this device's appends without reading again, and
    /// reads again when any log file changes otherwise.
    #[test]
    fn cached_logs_are_read_again_only_after_outside_changes() {
        let dir = tempfile::tempdir().unwrap();
        let desk = EventLog::open(dir.path(), "desk").unwrap();
        let mut cache = desk.load_cached().unwrap();
        assert!(!desk.refresh(&mut cache).unwrap(), "nothing changed");
        for n in 1..=2 {
            let recorded = desk.append([watched("x", n)]).unwrap();
            desk.merge(&mut cache, recorded);
            assert!(!desk.refresh(&mut cache).unwrap(), "own append {n}");
        }
        assert_eq!(cache.events(), desk.load_all().unwrap().events);

        // Another device's file, then another writer of this device's file.
        EventLog::open(dir.path(), "laptop").unwrap().append([watched("y", 1)]).unwrap();
        assert!(desk.refresh(&mut cache).unwrap());
        assert_eq!(cache.events().len(), 3);
        desk.append([watched("x", 3)]).unwrap();
        let recorded = desk.append([watched("x", 4)]).unwrap();
        desk.merge(&mut cache, recorded);
        assert!(desk.refresh(&mut cache).unwrap(), "the other writer's line is read");
        assert_eq!(cache.events(), desk.load_all().unwrap().events);
    }

    /// A log file that can't be read is reported like a malformed line;
    /// the rest of the history still loads.
    #[test]
    fn an_unreadable_log_file_does_not_hide_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let desk = EventLog::open(dir.path(), "desk").unwrap();
        desk.append([watched("x", 1)]).unwrap();
        std::fs::create_dir(dir.path().join("broken.jsonl")).unwrap();
        let loaded = desk.load_all().unwrap();
        assert_eq!(loaded.events.len(), 1);
        assert!(loaded.errors.iter().any(|e| e.contains("broken.jsonl")), "{errors:?}", errors = loaded.errors);
        let cache = desk.load_cached().unwrap();
        assert_eq!((cache.events().len(), cache.files.len()), (1, 2), "every file keeps its place");
        assert_eq!(cache.unreadable().len(), 1, "{unreadable:?}", unreadable = cache.unreadable());
    }

    /// A log file made readable again is read on the next refresh, although
    /// fixing its permissions changes neither its length nor its contents.
    #[test]
    fn a_log_file_made_readable_again_is_read() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let desk = EventLog::open(dir.path(), "desk").unwrap();
        let laptop = EventLog::open(dir.path(), "laptop").unwrap();
        desk.append([watched("x", 1)]).unwrap();
        laptop.append([watched("x", 2)]).unwrap();
        let file = dir.path().join("laptop.jsonl");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::File::open(&file).is_ok() {
            return; // Running as root: nothing is unreadable.
        }
        let mut cache = desk.load_cached().unwrap();
        assert_eq!((cache.events().len(), cache.unreadable().len()), (1, 1));
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(desk.refresh(&mut cache).unwrap());
        assert_eq!((cache.events().len(), cache.unreadable().len()), (2, 0));
    }

    /// What anipv sets on its own never replaces a status the user chose,
    /// even recorded later (by a device that hadn't synced it yet).
    #[test]
    fn automatic_statuses_yield_to_the_users() {
        use SeriesStatus::{Completed, Dropped, Following, Paused, Skipped, Untracked};
        let user = |status| EventBody::status("s", status, None);
        let kept = || EventBody::SeriesStatus {
            series: "s".into(),
            status: Following,
            note: None,
            auto: false,
            keep: true,
            via: None,
        };
        let auto = |status| EventBody::status_auto("s", status, Some("auto".into()));
        let replay = |bodies: Vec<EventBody>| {
            let events: Vec<Event> = (1..).zip(bodies).map(|(ts, b)| ev(ts, "a", b)).collect();
            State::replay(&events).series.remove("s").unwrap()
        };
        for chosen in [Skipped, Dropped, Paused, Completed, Untracked] {
            for status in [Following, Completed] {
                let s = replay(vec![user(chosen), auto(status)]);
                assert_eq!((s.status, s.status_by, s.note), (chosen, SetBy::User, None), "{chosen} then {status}");
            }
        }
        assert_eq!(replay(vec![kept(), auto(Completed)]).status, Following, "kept for a rewatch");
        // Where anipv decides, it still does.
        assert_eq!(replay(vec![auto(Following)]).status, Following);
        assert_eq!(replay(vec![user(Following), auto(Completed)]).status, Completed);
        let s = replay(vec![auto(Following), auto(Completed)]);
        assert_eq!((s.status, s.status_by), (Completed, SetBy::Anipv));
        // An entry it followed, merged into one it completed: followed.
        assert_eq!(replay(vec![auto(Completed), auto(Following)]).status, Following);
        // One that didn't apply still counts as done once.
        assert!(replay(vec![user(Skipped), auto(Following)]).auto_followed);
    }

    /// The log folder vanishing (an unmounted share) is an error on refresh,
    /// not an empty history.
    #[test]
    fn a_vanished_log_folder_is_an_error() {
        let parent = tempfile::tempdir().unwrap();
        let dir = parent.path().join("events");
        let desk = EventLog::open(&dir, "desk").unwrap();
        desk.append([watched("x", 1)]).unwrap();
        let mut cache = desk.load_cached().unwrap();
        std::fs::rename(&dir, parent.path().join("elsewhere")).unwrap();
        let err = desk.refresh(&mut cache).unwrap_err();
        assert!(err.to_string().contains("missing"), "{err}");
        assert_eq!(cache.events().len(), 1, "what was read is kept");
    }

    #[test]
    fn missing_dir_is_empty() {
        let loaded = load_dir(Path::new("/nonexistent/anipv/events")).unwrap();
        assert!(loaded.events.is_empty());
    }

    /// What is watched during a rewatch leaves the history before it alone
    /// until it ends; only one seen to the end counts, once per rewatch.
    #[test]
    fn rewatches_leave_the_history_alone() {
        let ep = |n| ItemKey::episode(EpNo::new(n));
        let start = |ts| ev(ts, "desk", EventBody::Rewatch { series: "s".into() });
        let end =
            |ts, started, finished| ev(ts, "desk", EventBody::RewatchEnd { series: "s".into(), started, finished });
        let reset = |ts, n| ev(ts, "desk", EventBody::RewatchReset { series: "s".into(), item: ep(n), file: None });
        let mut log = vec![
            ev(1, "desk", watched("s", 1)),
            ev(2, "desk", watched("s", 2)),
            start(10),
            // Started on another device before it knew: the same rewatch.
            start(11),
            ev(12, "desk", watched("s", 1)),
            ev(13, "desk", watched("s", 2)),
            reset(14, 2),
        ];
        let state = State::replay(&log);
        assert_eq!(state.item("s", &ep(1)), WatchState::Watched { at: 1 });
        assert_eq!(state.rewatches["s"].started, 10);
        assert_eq!(state.rewatches["s"].items, HashMap::from([(ep(1), WatchState::Watched { at: 12 })]));
        // The end of another rewatch doesn't end this one.
        log.push(end(15, 9, true));
        assert_eq!(State::replay(&log).rewatches.len(), 1);
        // Stopped: not counted, what was seen again is kept as seen then.
        log.push(end(16, 10, false));
        let state = State::replay(&log);
        assert!(state.rewatches.is_empty());
        assert_eq!(state.series["s"].rewatched, 0);
        assert_eq!(state.item("s", &ep(1)), WatchState::Watched { at: 12 });
        assert_eq!(state.item("s", &ep(2)), WatchState::Watched { at: 2 });
        // Stopped where it was started later: the same rewatch, so over.
        let joined = [start(10), start(11), end(12, 11, false)];
        assert!(State::replay(&joined).rewatches.is_empty());
        // Finished on two devices, and the whole log twice: counted once.
        log.extend([start(20), end(21, 20, true), end(22, 20, true)]);
        let twice: Vec<Event> = log.iter().flat_map(|e| [e.clone(), e.clone()]).collect();
        assert_eq!(State::replay(&log).series["s"].rewatched, 1);
        assert_eq!(State::replay(&twice), State::replay(&log));
        // Unwatching (by a version that knows no rewatches) resets both.
        log.extend([start(30), ev(31, "desk", watched("s", 1))]);
        log.push(ev(32, "desk", EventBody::Unwatched { series: "s".into(), item: ep(1), file: None }));
        let state = State::replay(&log);
        assert_eq!(state.item("s", &ep(1)), WatchState::Unwatched);
        assert!(state.rewatches["s"].items.is_empty());
    }

    fn arb_body() -> impl Strategy<Value = EventBody> {
        let series = prop::sample::select(vec!["a", "b", "c"]);
        let ep = 1u32..4;
        prop_oneof![
            (series.clone(), ep.clone()).prop_map(|(s, n)| watched(s, n)),
            (series.clone(), ep.clone(), 0.0f64..100.0).prop_map(|(s, n, p)| EventBody::Progress {
                series: s.into(),
                item: ItemKey::episode(EpNo::new(n)),
                pos: p,
                dur: Some(100.0),
                file: None
            }),
            (series.clone(), ep).prop_map(|(s, n)| EventBody::Unwatched {
                series: s.into(),
                item: ItemKey::episode(EpNo::new(n)),
                file: None
            }),
            (series.clone(), prop::sample::select(SeriesStatus::ALL.to_vec()))
                .prop_map(|(s, st)| EventBody::status(s, st, None)),
            (series.clone(), prop::sample::select(vec![SeriesStatus::Following, SeriesStatus::Completed]))
                .prop_map(|(s, st)| EventBody::status_auto(s, st, None)),
            series.clone().prop_map(|s| EventBody::Rewatch { series: s.into() }),
            (series.clone(), 0i64..12, any::<bool>()).prop_map(|(s, started, finished)| EventBody::RewatchEnd {
                series: s.into(),
                started,
                finished
            }),
            (series.clone(), 1u32..4).prop_map(|(s, n)| EventBody::RewatchReset {
                series: s.into(),
                item: ItemKey::episode(EpNo::new(n)),
                file: None
            }),
            (series.clone(), series).prop_map(|(a, b)| EventBody::Alias { from: a.into(), to: b.into() }),
        ]
    }

    proptest! {
        /// Splitting events across device files and reading them back in any
        /// file order yields the same state.
        #[test]
        fn replay_is_independent_of_file_layout(bodies in prop::collection::vec((arb_body(), 0usize..3), 0..40)) {
            let devs = ["desk", "laptop", "htpc"];
            let events: Vec<Event> = bodies.iter().enumerate()
                .map(|(i, (b, d))| ev(i64::try_from(i).unwrap() / 3, devs[*d], b.clone()))
                .collect();
            let dir = tempfile::tempdir().unwrap();
            for d in devs {
                let log = EventLog::open(dir.path(), d).unwrap();
                let mine: Vec<Event> = events.iter().filter(|e| e.dev == d).cloned().collect();
                log.append_events(&mine).unwrap();
            }
            let a = State::replay(&load_dir(dir.path()).unwrap().events);
            // Same events, written in reverse device order to a different dir.
            let dir2 = tempfile::tempdir().unwrap();
            for d in devs.iter().rev() {
                let log = EventLog::open(dir2.path(), *d).unwrap();
                let mine: Vec<Event> = events.iter().filter(|e| e.dev == *d).cloned().collect();
                log.append_events(&mine).unwrap();
            }
            let b = State::replay(&load_dir(dir2.path()).unwrap().events);
            prop_assert_eq!(a, b);
        }

        /// Replaying a log twice over (duplicated sync) changes nothing.
        #[test]
        fn replay_is_idempotent_under_duplication(bodies in prop::collection::vec(arb_body(), 0..30)) {
            let events: Vec<Event> = bodies.into_iter().enumerate().map(|(i, b)| ev(i64::try_from(i).unwrap(), "desk", b)).collect();
            let once = State::replay(&events);
            let mut doubled: Vec<Event> = events.iter().flat_map(|e| [e.clone(), e.clone()]).collect();
            doubled.sort_by_key(|e| e.ts);
            prop_assert_eq!(once, State::replay(&doubled));
        }
    }
}
