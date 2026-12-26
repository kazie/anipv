# The event log

Everything you *decide* (watched, dropped, merged, renamed) is stored as an
append-only log of JSON lines, one file per device:

```
events/
├── desktop.jsonl
└── laptop.jsonl
```

A device only ever appends to its own file. Syncing the folder between
machines therefore can't produce conflicts: there is never a second writer.
On start-up anipv reads **all** files and replays the events in
`(ts, dev, file, line)` order to rebuild the current state: `file` is the
file's position among the `*.jsonl` files sorted by path, so when two files
carry the same `dev` (a Syncthing conflict copy, two machines with the same
name) their events with equal timestamps are not interleaved line by line.

## Format

Every line is an object with a unix timestamp `ts` (seconds), the device
name `dev`, and an event kind `e`:

```json
{"ts":1790536811,"dev":"desktop","e":"watched","series":"one piece","item":{"kind":"episode","ep":"1180"},"file":"One Piece - 1180.mkv"}
{"ts":1790537000,"dev":"desktop","e":"progress","series":"grand blue s3","item":{"kind":"episode","ep":"8"},"pos":612.0,"dur":1440.0}
{"ts":1790538000,"dev":"laptop","e":"series_status","series":"k on","status":"dropped","note":"not for me"}
{"ts":1790539000,"dev":"laptop","e":"alias","from":"even the student council has its holes","to":"seitokai ni mo ana wa aru"}
```

| `e` | Fields | Meaning |
| --- | --- | --- |
| `watched` | `series`, `item`, `file?` | Item finished. |
| `progress` | `series`, `item`, `pos`, `dur?`, `file?` | Stopped part-way. Ignored if the item is already watched (re-watching doesn't un-watch). |
| `unwatched` | `series`, `item`, `file?` | Reset an item. |
| `series_status` | `series`, `status`, `note?`, `auto?`, `keep?`, `via?` | `following`, `paused`, `dropped`, `completed`, `skipped` (never started, not interested) or `untracked`. A status a reader doesn't know (written by a newer version) reads as `untracked`. `auto: true` marks a change anipv made itself: a followed series is completed once it has finished airing and every episode is watched (and every OVA and movie of it on disk), and the entry after the last completed one of a franchise is followed when it is on disk and untracked (*roll-on*). Each happens at most once per series, so setting it back to following (or untracked) sticks. An automatic status never replaces one you set, even recorded later (by a device that hadn't synced yours yet), except that a series you follow (without `keep`) is completed. `keep: true` marks a status the user chose for a series that was already finished and fully watched; anipv doesn't complete it automatically until the status changes again. Readers that don't know `keep` ignore it. `via` says how you set a status when not by hand: `fish_import` (`anipv import-fish --apply-status`) or `catch_up` (`anipv catch-up`, `C` in the TUI); a `note` is always one you wrote (or, with `auto`, anipv's reason). An unknown `via` (from a newer version) reads as set by some other way. |
| `alias` | `from`, `to` | Treat series key `from` as part of `to` (e.g. English vs. romaji names). |
| `unalias` | `from` | Undo an alias. |
| `split` | `root`, `dir` | Make the files in folder `dir` (relative to the root named `root`, `/`-separated) a series of their own, named by their files: another anime kept inside a series folder. |
| `unsplit` | `root`, `dir` | Undo a split. |
| `title` | `series`, `title` | Display title override. |
| `meta` | `series`, `anilist?`, `episodes?` | Link to an AniList id and/or set the episode total (whichever is present). A status set on a franchise entry that is only on AniList (nothing on disk, no history) is recorded after one of these, linking its key to the anime, so it is a series from then on. |
| `unlink` | `series` | Remove the AniList link and stop matching the series automatically. |
| `numbering` | `series`, `first`, `anilist?` | The linked AniList entry's episode 1 is the series' episode `first`: the episodes before it belong to the entries before it (`N` in the episode list; Steel Ball Run's 01 is its one-episode "1st STAGE", so the linked "2nd & 3rd STAGE" starts at 02). `first: 1` says it starts the series. `anilist` is the entry it was set for: it applies only while the series is linked to that one (relinked or rematched to another, it doesn't). Only how the episodes are split among AniList entries changes; their numbers and watch state don't. |
| `rewatch` | `series` | Watch the series again from the start. Until it ends, `watched` and `progress` events count for the rewatch and the watch state from before stays as it is. A `rewatch` while one is in progress (started on two devices) joins it. |
| `rewatch_reset` | `series`, `item`, `file?` | Reset an item in the rewatch only. An `unwatched` event resets both. |
| `rewatch_end` | `series`, `started`, `finished` | The rewatch whose `rewatch` event has `ts` = `started` (or that one joined) is over; ignored for any other. `finished: true`: seen to the end, so it counts. What was watched in it then joins the series' own watch state. |

Unknown kinds are ignored, so older versions can read logs written by newer ones.
The same goes for an item whose `kind` is not one of the four below
(`episode`, `special`, `extra`, `movie`): the line still parses and stays in the
log, but the event is ignored (no item, no watch state), and this version
never writes such a line itself.

### Series keys

`series` is a normalized title: lower-case, diacritics and punctuation
removed (but not the kana voiced marks), a leading "the" dropped,
season markers collapsed (`Season 3`, `3rd Season`, `S03` → `s3`):

| Title | Key |
| --- | --- |
| `Grand Blue Season 3` | `grand blue s3` |
| `Bakusou Kyoudai Let's & Go!!` | `bakusou kyoudai lets and go` |
| `POKÉTOON` | `poketoon` |
| `バカとテスト` | `バカとテスト` |

Keys are derived deterministically, so two machines that see the same show
agree on its key without talking to each other.

#### Key changes

Series keys are stable identity: the history in the log is never rewritten.
An older key spelling folded the kana voiced marks (dakuten and handakuten),
so `バカ` and `ハカ` both became `ハカ`; keys now keep them. This version
recognises the older spelling and attaches its history to the series on disk
automatically, making that permanent with one ordinary `alias` event from the
old key to the new one, written once (not again when the log already has an
`alias` or `unalias` from the old key). If that merges a different show, undo
it with `anipv unmerge` (or `U` in the TUI).

A file can also land in another series when the way files are grouped
changes: numbered entry folders in an archive series folder became series of
their own, and `split` makes a folder one. History recorded under the key the
file had before (its series folder's) then counts for the series the file is
in now, found by the `file` name the event kept. Nothing is rewritten: the
log keeps the old key, and replaying it maps the event again. Events without a
file name stay where they are.

### Items

`item` identifies something watchable within a series, independent of the file:

```json
{"kind":"episode","ep":"7"}
{"kind":"episode","ep":"12.5"}
{"kind":"special","ep":"2","label":"ova"}
{"kind":"extra","ep":"20","label":"next ep pv"}
{"kind":"movie","label":"movie 2"}
```

Different files of the same episode (`- 03`, `- 03v2`, another copy)
share an item, so it doesn't matter which file you played.

## Merge rules

* Merges (`alias`/`unalias`) are settled first; then every event is applied,
  in `(ts, dev, file, line)` order, to its series' canonical key. Later events win
  for every field, including ones recorded under a name that was merged later,
  so e.g. un-watching after a merge sticks. The exception is an `auto` status,
  which never replaces one you set (but completes a series you follow).
* Replaying is idempotent: a log duplicated by a sync tool gives the same state.
  Property tests in `src/events.rs` check this and file-order independence.

## Compatibility

The log is your history: everything else is derived from it, so what it
records is never lost. Its *format* isn't frozen, though. The log may be read
by every version you run on any machine, so day to day it only changes in
compatible ways:

* **Additive by default.** New kinds and new optional fields may be added; existing
  kinds and fields are never renamed or given a new meaning. A new meaning gets
  a new kind (that is why `unlink` is not "a `meta` without an id").
* **Old readers skip what they don't know.** Unknown event kinds are ignored,
  unknown fields inside known kinds are ignored, and so are item events whose
  item `kind` is unknown (all tested). Skipped lines are never rewritten or
  dropped: the files are only ever appended to.
* **Identity is frozen.** Series keys and item labels are derived from file
  names by code; `tests/fixtures/filenames.tsv` pins them (`label`, `key`
  columns), so any change is a deliberate, reviewed decision. When one has to
  change, the old key is kept as `identity::legacy_series_key` and history is
  mapped onto the new one when the library is built (see above), instead of
  rewriting the log.
* **Evidence is kept.** `watched`, `progress` and `unwatched` record the file
  name involved, so if identity rules ever had to change, keys could be
  recomputed from the log itself instead of migrated.

When the additive rules get in the way, the log can be changed on purpose,
as in any event-sourced design:

* **Migration.** Old events are rewritten into a new shape (or upcast when
  read), so a kind or field can be renamed or given a new meaning.
* **Compaction.** A snapshot of the state replays to the same result as the
  events before it, which can then be archived.

Either is a deliberate step: done by an explicit command, after a backup of
the original files, in a release whose CHANGELOG marks it **Breaking**. Every
machine that shares the log through sync has to run that version or newer
first, because an older one would misread the result. Nothing like this has
been needed yet.

Everything else (`index.db`) is a cache: it is dropped and rebuilt whenever
its schema version changes, so it hardly needs migrations either (a version
that only adds tables is upgraded in place instead, keeping the files'
first-seen times).

## Backups and the shrink guard

The log is the one thing anipv can't rebuild, so `anipv update` (on its
timer, say) keeps dated copies of it: `~/.local/share/anipv/backups/<date>/`
holds every `*.jsonl` of the events folder as it was that day (UTC). A copy
is made only when some log grew since the newest one, and the newest 30 are
kept. A new backup is filled under a temporary name and renamed into place,
so one that exists is whole. `anipv doctor` names the newest.

A log only grows, so a backup takes a log only when it starts with its copy
in the newest backup. One that doesn't (cut short, or replaced by another
file however long) or that is gone keeps that copy, carried into every later
backup, and `anipv update` warns about it on every run. So the newest backup
always holds the last good copy, and pruning never drops the only copy of a
log that stopped changing. To let a log you shortened or removed on purpose
go, delete its copy from the newest backup.

After each append anipv also records the length of this device's file
(`~/.local/share/anipv/<device>.jsonl.length`, never in the events folder).
If the file is ever shorter than that (cut short by a crash, replaced by a
sync tool or by another device with the same name), anipv writes nothing
more to it, so new events don't bury what is missing and get synced to your
other devices. Commands that record something fail, naming the newest
backup, and `anipv doctor` says so. Keep a copy of the short file (it may
hold events newer than any backup), restore the backup, then delete the
`.length` file. If you shortened the log on purpose, only delete it. A
folder that can't be reached (an unmounted share) doesn't count as a log
that was cut, and moving `events_dir` elsewhere starts the guard afresh.

## Tips

* `anipv export` prints the replayed state as JSON.
* The logs are plain text: `grep`, `jq` and `git diff` all work on them.
* To move a device's history to a new name, rename its file *and* set
  `device` in the config.
