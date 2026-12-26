//! A root of recordings, and which one a session goes into.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chrono::NaiveDateTime;
use wingfoil::NanoTime;

use super::error::ReplayError;
use super::lock::DirLock;
use super::manifest::Manifest;
use super::recorder::Recorder;
use super::segments::Recording;

/// How long after the time given to [`Captures::open`] a session's first record
/// is expected by.
pub const STARTUP_SLACK: Duration = Duration::from_secs(60);

/// The grammar of a recording's directory name: the UTC minute it started.
const STAMP: &str = "%Y%m%dT%H%MZ";

/// A recording directory under a root, as its name orders it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Named {
    started: NaiveDateTime,
    /// `-1`, `-2`... for a second start inside one minute; 0 for none.
    seq: u32,
}

impl Named {
    fn parse(name: &str) -> Option<Self> {
        let (stamp, seq) = match name.split_once('-') {
            Some((stamp, seq)) => (stamp, seq.parse().ok()?),
            None => (name, 0),
        };
        let started = NaiveDateTime::parse_from_str(stamp, STAMP).ok()?;
        let named = Self { started, seq };
        // The parsers are laxer than the grammar (`+1`, an unpadded field), so
        // only a name this would write counts.
        (named.name() == name).then_some(named)
    }

    fn name(&self) -> String {
        let stamp = self.started.format(STAMP);
        if self.seq == 0 {
            stamp.to_string()
        } else {
            format!("{stamp}-{}", self.seq)
        }
    }
}

/// The minute `at` falls in.
fn minute_of(at: NanoTime) -> NaiveDateTime {
    const NANOS_PER_MINUTE: u64 = 60 * 1_000_000_000;
    let at = u64::from(at);
    NaiveDateTime::from(NanoTime::new(at - at % NANOS_PER_MINUTE))
}

/// A root of recording directories, for an unattended recorder that gets
/// restarted.
///
/// A [`Recorder`] refuses a directory its session does not belong in: one it
/// would leave a hole in ([`ReplayError::NotContiguous`]), or one described
/// differently ([`ReplayError::ManifestDisagrees`]). On its own, that means a
/// supervisor restarts it into the same refusal forever. A `Captures` acts on it
/// instead: a session continues the newest recording under the root if the
/// recorder would take it, and starts the next one, named for the UTC minute
/// (`20260101T1215Z`), if not.
///
/// Each directory is a whole recording, replayed on its own. Any *other* failure
/// still fails, because a new directory would not fix it.
///
/// It decides before anything connects, so it checks the time it is given and
/// [`STARTUP_SLACK`] after. A session that still ends up refused, by an outage in
/// the middle of a run say, ends its run as usual, and the restart after it
/// starts a new directory.
#[derive(Debug)]
pub struct Captures {
    root: PathBuf,
    /// Two of these racing to make the next directory would each record half a
    /// session.
    _lock: DirLock,
}

/// The directory a session records into, and why it is a new one.
#[derive(Debug)]
pub struct Chosen {
    /// The recorder, holding the chosen directory, its manifest written.
    pub recorder: Recorder,
    /// Why the newest recording could not be continued. `None` if it was, or if
    /// there was none.
    pub refused: Option<ReplayError>,
}

impl Captures {
    /// Hold `root`, creating it if need be.
    ///
    /// # Errors
    ///
    /// If it cannot be created or locked, or is itself a recording.
    pub fn lock(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        std::fs::create_dir_all(&root)
            .with_context(|| format!("creating the recording root {}", root.display()))?;
        let lock = DirLock::take(&root)?;
        if Manifest::path(&root).exists() || !Recording::new(&root).segment_files()?.is_empty() {
            bail!(
                "{} is a recording itself, not a root of them: move its manifest and segments \
                 into a directory of their own under it, named for when it started (e.g. \
                 `20260101T1215Z`), or record into it with a plain `Recorder`",
                root.display()
            );
        }
        Ok(Self { root, _lock: lock })
    }

    /// The root.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Every recording under the root, oldest first. A directory not named by
    /// the grammar is passed over.
    ///
    /// # Errors
    ///
    /// If the root cannot be listed.
    pub fn list(&self) -> Result<Vec<PathBuf>> {
        let named = self.named()?;
        Ok(named.iter().map(|n| self.root.join(n.name())).collect())
    }

    fn named(&self) -> Result<Vec<Named>> {
        let listing = || format!("listing the recording root {}", self.root.display());
        let mut named = Vec::new();
        for entry in std::fs::read_dir(&self.root).with_context(listing)? {
            let entry = entry.with_context(listing)?;
            if entry.file_type().with_context(listing)?.is_dir()
                && let Some(parsed) = entry.file_name().to_str().and_then(Named::parse)
            {
                named.push(parsed);
            }
        }
        named.sort();
        Ok(named)
    }

    /// Open the directory a session starting at `at` records into, described by
    /// `manifest`: the newest recording if it can be continued, otherwise a new
    /// one named for `at`.
    ///
    /// `at` is the wall clock ([`NanoTime::now`]), since there is no engine time
    /// yet. It names a directory and is checked against segment hours; no record
    /// carries it.
    ///
    /// # Errors
    ///
    /// Anything but the two refusals above, and a clock that reads earlier than
    /// the newest recording's start, since a new one would not sort after it.
    pub fn open(&self, manifest: &Manifest, at: NanoTime) -> Result<Chosen> {
        let named = self.named()?;
        let mut refused = None;
        if let Some(newest) = named.last() {
            match Self::continuing(&self.root.join(newest.name()), manifest, at) {
                Ok(recorder) => {
                    return Ok(Chosen {
                        recorder,
                        refused: None,
                    });
                }
                Err(why) if why.wants_a_new_directory() => refused = Some(why),
                Err(why) => return Err(why.into()),
            }
        }
        let started = minute_of(at);
        let next = match named.last() {
            Some(newest) if newest.started > started => bail!(
                "the clock reads {} and the newest recording under {} started at {}: a new one \
                 would not sort after it. Check the clock.",
                started.format(STAMP),
                self.root.display(),
                newest.name()
            ),
            Some(newest) if newest.started == started => Named {
                started,
                seq: newest.seq + 1,
            },
            _ => Named { started, seq: 0 },
        };
        let dir = self.root.join(next.name());
        // Not `create_dir_all`: under the root's lock nothing else makes one, so
        // a directory already there is worth hearing about.
        std::fs::create_dir(&dir)
            .with_context(|| format!("creating the recording {}", dir.display()))?;
        match &refused {
            Some(why) => log::warn!("ws recorder: starting {}: {why}", dir.display()),
            None => log::info!("ws recorder: starting {}", dir.display()),
        }
        let recorder = Recorder::new(&dir)?.describing(manifest.clone())?;
        Ok(Chosen { recorder, refused })
    }

    /// A recorder on the newest recording. Continuity first, then the manifest: a
    /// session refused for a hole must not re-stamp the manifest it is leaving.
    fn continuing(dir: &Path, manifest: &Manifest, at: NanoTime) -> Result<Recorder, ReplayError> {
        let recorder = Recorder::new(dir)?;
        recorder.admits(at)?;
        recorder.admits(at + STARTUP_SLACK)?;
        recorder.describing(manifest.clone())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::super::testing::TempDir;
    use super::*;
    use crate::adapters::ws::WsDirection;

    const MINUTE: u64 = 60 * 1_000_000_000;
    const HOUR: u64 = 60 * MINUTE;

    /// `offset` after 2026-01-01T12:00:00Z.
    fn at(offset: u64) -> NanoTime {
        NanoTime::new(1_767_268_800 * 1_000_000_000 + offset)
    }

    fn manifest(depth: u32) -> Manifest {
        Manifest::new("ws://feed.example").with_ext(json!({ "depth": depth }))
    }

    /// Record one frame at `offset`, and say why it went into a new directory.
    fn session(captures: &Captures, depth: u32, offset: u64) -> Option<ReplayError> {
        let Chosen { recorder, refused } =
            captures.open(&manifest(depth), at(offset)).expect("open");
        recorder
            .frame(at(offset), WsDirection::Inbound, &r#"{"seq":1}"#.into())
            .expect("record");
        recorder.close().expect("close");
        refused
    }

    fn names(captures: &Captures) -> Vec<String> {
        let list = captures.list().expect("list");
        list.iter()
            .map(|p| p.file_name().expect("named").to_string_lossy().into_owned())
            .collect()
    }

    fn captures(name: &str) -> (TempDir, Captures) {
        let root = TempDir::new(name);
        let captures = Captures::lock(root.path()).expect("lock");
        (root, captures)
    }

    #[test]
    fn a_restart_within_the_hour_or_into_the_next_continues() {
        let (root, captures) = captures("captures-continue");
        for offset in [15 * MINUTE, 20 * MINUTE, HOUR] {
            let refused = session(&captures, 1, offset);
            assert!(refused.is_none(), "{refused:?}");
        }
        assert_eq!(names(&captures), ["20260101T1215Z"]);
        let recording = Recording::new(root.path().join("20260101T1215Z"));
        assert_eq!(recording.segment_files().expect("listing").len(), 3);
    }

    #[test]
    fn after_a_missed_hour_a_new_recording_is_started() {
        let (_root, captures) = captures("captures-hole");
        session(&captures, 1, 0);
        let refused = session(&captures, 1, 2 * HOUR + MINUTE);
        assert!(
            matches!(refused, Some(ReplayError::NotContiguous { .. })),
            "{refused:?}"
        );
        assert_eq!(names(&captures), ["20260101T1200Z", "20260101T1401Z"]);
        assert!(session(&captures, 1, 2 * HOUR + 5 * MINUTE).is_none());
        assert_eq!(
            names(&captures).len(),
            2,
            "and the next restart continues it"
        );
    }

    /// Ten seconds before the hour, connecting takes the first record over it.
    #[test]
    fn a_start_on_the_edge_of_a_hole_is_moved_before_it_connects() {
        let (_root, captures) = captures("captures-slack");
        session(&captures, 1, 0);
        let edge = captures
            .open(&manifest(1), at(2 * HOUR - MINUTE / 6))
            .expect("open");
        assert!(matches!(
            edge.refused,
            Some(ReplayError::NotContiguous { .. })
        ));
    }

    /// Twice inside one minute, so the new one takes a sequence.
    #[test]
    fn a_session_described_differently_starts_a_new_recording() {
        let (root, captures) = captures("captures-manifest");
        session(&captures, 1, 0);
        let refused = session(&captures, 2, 1);
        assert!(
            matches!(refused, Some(ReplayError::ManifestDisagrees { .. })),
            "{refused:?}"
        );
        assert_eq!(names(&captures), ["20260101T1200Z", "20260101T1200Z-1"]);
        assert!(session(&captures, 2, 2).is_none(), "continues the newest");
        let old = Manifest::read(&root.path().join("20260101T1200Z")).expect("read");
        assert_eq!(old.expect("kept").ext, json!({"depth": 1}));
    }

    #[test]
    fn any_other_failure_does_not_start_a_new_recording() {
        let (root, captures) = captures("captures-io");
        session(&captures, 1, 0);
        std::fs::write(
            Manifest::path(&root.path().join("20260101T1200Z")),
            "{not json",
        )
        .expect("corrupt");
        captures
            .open(&manifest(1), at(5 * MINUTE))
            .expect_err("fails");
        assert_eq!(names(&captures), ["20260101T1200Z"]);
    }

    #[test]
    fn a_root_is_held_and_is_not_a_recording() {
        let (root, held) = captures("captures-lock");
        Captures::lock(root.path()).expect_err("held");
        Recorder::new(root.path()).expect_err("and by a plain recorder");
        drop(held);

        let flat = TempDir::new("captures-flat");
        let recorder = Recorder::new(flat.path()).expect("recorder");
        drop(recorder.describing(manifest(1)).expect("described"));
        let err = Captures::lock(flat.path()).expect_err("refused");
        assert!(err.to_string().contains("recording itself"), "{err:#}");
    }

    #[test]
    fn names_outside_the_grammar_are_not_recordings() {
        for name in ["20260101T1200Z", "20260101T1200Z-1", "20260101T1200Z-12"] {
            assert_eq!(Named::parse(name).expect(name).name(), name);
        }
        for name in [
            "main",
            "20260101T12",
            "20260101T1200Z-",
            "20260101T1200Z-x",
            "20260101T1200Z-0",
            "20260101T1200Z-+1",
            "lost+found",
        ] {
            assert!(Named::parse(name).is_none(), "{name}");
        }
    }
}
