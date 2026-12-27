//! What a recording says about itself.

use std::path::{Path, PathBuf};

use chrono::NaiveDateTime;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use wingfoil::NanoTime;

use super::codec::{SUPPORTED_VERSIONS, VERSION, unsupported};
use super::error::ReplayError;
use super::segments::hour_stamp;
use crate::adapters::common::redact_url;

/// The manifest's filename, beside the segments it describes. Not a segment
/// name, so a listing skips it.
pub const MANIFEST_NAME: &str = "manifest.json";

/// What a recording says about itself, as `manifest.json` beside the segments.
///
/// The fields here are the ones that mean something for any transport.
/// Everything a *protocol* needs to make sense of the frames on replay goes in
/// [`ext`](Self::ext), which is stored and compared but never interpreted.
///
/// A [`Recorder`](super::Recorder) writes it
/// ([`describing`](super::Recorder::describing)), refreshes
/// [`frames`](Self::frames) and the hours when an hour turns and on close, and
/// [`Opened::manifest`](super::Opened::manifest) hands it back. It is not an
/// index and is not needed to replay: the segments carry the data, and after a
/// crash they, not these counts, are the truth.
///
/// Every session recorded into one directory shares its manifest, so
/// `describing` refuses a session whose transport, `ext` or format version
/// differs from the one already there.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct Manifest {
    /// The on-disk format of the segments and of this file. Checked before
    /// anything else in the file is looked at, and before a replay reads a
    /// frame.
    pub format_version: u16,
    /// The wingfoil version that recorded the latest session.
    pub wingfoil_version: String,
    /// The transport that wrote it, as the transport calls itself, and so who
    /// knows what a [`Frame::tag`](super::Frame::tag) means. Replaying it as
    /// another is refused ([`ReplayError::WrongTransport`]).
    pub transport: String,
    /// What the latest session was connected to, with credentials masked by
    /// [`redact_url`].
    pub endpoint: String,
    /// When the latest session opened, RFC 3339, UTC. The one wall-clock value
    /// in a recording: metadata for a person, read by nothing.
    pub recorded_at: String,
    /// The first hour with a segment, as segments spell it (`20260101T12`).
    /// `None` until one has been recorded.
    pub first_hour: Option<String>,
    /// The last one.
    pub last_hour: Option<String>,
    /// How many frames were recorded, in both directions. As of the last hour
    /// turn or clean close, so a lower bound after a crash.
    pub frames: u64,
    /// Whatever the caller needs back on replay: a subscription depth, a schema
    /// name, a list of topics.
    ///
    /// Two rules. Put nothing secret in it. And put nothing in it that changes
    /// from one session to the next (a start time, a process id): sessions with
    /// a different `ext` cannot share a directory.
    #[serde(default)]
    pub ext: Value,
}

impl Manifest {
    /// Describe a session over `transport` with `endpoint`, starting now.
    /// Credentials in an endpoint that is a URL are masked by [`redact_url`],
    /// which is best effort.
    pub fn new(transport: impl Into<String>, endpoint: impl AsRef<str>) -> Self {
        Self {
            format_version: VERSION,
            wingfoil_version: env!("CARGO_PKG_VERSION").to_string(),
            transport: transport.into(),
            endpoint: redact_url(endpoint.as_ref()),
            recorded_at: NaiveDateTime::from(NanoTime::now()).and_utc().to_rfc3339(),
            first_hour: None,
            last_hour: None,
            frames: 0,
            ext: Value::Null,
        }
    }

    /// Set [`ext`](Self::ext).
    #[must_use]
    pub fn with_ext(mut self, ext: impl Into<Value>) -> Self {
        self.ext = ext.into();
        self
    }

    /// Where the manifest for a recording at `dir` lives.
    pub fn path(dir: &Path) -> PathBuf {
        dir.join(MANIFEST_NAME)
    }

    /// Read the manifest of the recording at `dir`, or `None` if it has none,
    /// which is not an error.
    ///
    /// # Errors
    ///
    /// If the file is there and cannot be read or parsed, or names a format
    /// version this build does not read.
    pub fn read(dir: &Path) -> Result<Option<Self>, ReplayError> {
        let path = Self::path(dir);
        let json = match std::fs::read_to_string(&path) {
            Ok(json) => json,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(ReplayError::io(format!("reading {}", path.display()), e));
            }
        };
        let invalid = |source| ReplayError::Manifest {
            path: path.clone(),
            source,
        };
        // The version first and on its own: a newer format may have changed the
        // other fields, and "unsupported version" is the message that helps.
        let value: Value = serde_json::from_str(&json).map_err(invalid)?;
        if let Some(found) = value.get("format_version").and_then(Value::as_u64)
            && !u16::try_from(found).is_ok_and(|v| SUPPORTED_VERSIONS.contains(&v))
        {
            return Err(unsupported(found));
        }
        serde_json::from_value(value).map(Some).map_err(invalid)
    }

    /// Put this session's manifest in `dir`, carrying over what the sessions
    /// already there have counted, and return the result.
    ///
    /// # Errors
    ///
    /// [`ReplayError::ManifestDisagrees`] if a manifest already there describes
    /// something else, leaving it untouched; otherwise if it cannot be read or
    /// written.
    pub(super) fn join(mut self, dir: &Path) -> Result<Self, ReplayError> {
        if let Some(existing) = Self::read(dir)? {
            self.agrees_with(&existing, dir)?;
            self.first_hour = existing.first_hour;
            self.last_hour = existing.last_hour;
            self.frames = existing.frames;
        }
        self.store(dir)?;
        Ok(self)
    }

    /// This manifest after a session that recorded `frames` more, over the hours
    /// `first..=last`.
    pub(super) fn counting(&self, frames: u64, hours: Option<(u64, u64)>) -> Self {
        let mut counted = self.clone();
        counted.frames += frames;
        if let Some((first, last)) = hours {
            counted.first_hour.get_or_insert_with(|| hour_stamp(first));
            counted.last_hour = Some(hour_stamp(last));
        }
        counted
    }

    /// Write it, through a temporary file and a rename, so a kill part-way
    /// leaves the previous manifest rather than half of this one.
    pub(super) fn store(&self, dir: &Path) -> Result<(), ReplayError> {
        let path = Self::path(dir);
        let failed = |e| ReplayError::io(format!("writing the manifest at {}", path.display()), e);
        let json = serde_json::to_string_pretty(self).map_err(|e| failed(e.into()))?;
        let temp = path.with_extension("json.tmp");
        std::fs::write(&temp, json + "\n").map_err(failed)?;
        std::fs::rename(&temp, &path).map_err(failed)
    }

    /// Refuse to describe `existing`'s segments as this session's.
    fn agrees_with(&self, existing: &Self, dir: &Path) -> Result<(), ReplayError> {
        let disagrees = |field, recorded: String, session: String| ReplayError::ManifestDisagrees {
            path: Self::path(dir),
            field,
            recorded,
            session,
        };
        if existing.format_version != self.format_version {
            return Err(disagrees(
                "format version",
                existing.format_version.to_string(),
                self.format_version.to_string(),
            ));
        }
        if existing.transport != self.transport {
            return Err(disagrees(
                "transport",
                existing.transport.clone(),
                self.transport.clone(),
            ));
        }
        // Compared as it reads back, since a float can shift in its last digit on
        // the way through text, and `existing` has been there.
        let ext: Value =
            serde_json::from_str(&self.ext.to_string()).unwrap_or_else(|_| self.ext.clone());
        if existing.ext != ext {
            return Err(disagrees(
                "`ext`",
                existing.ext.to_string(),
                self.ext.to_string(),
            ));
        }
        if existing.endpoint != self.endpoint {
            // Not fatal: the same feed may well be served from two addresses.
            // But only the latest is kept, so say it while both are known.
            log::warn!(
                "recorder: {} was recorded from {}, and this session records {} into it",
                dir.display(),
                existing.endpoint,
                self.endpoint
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::super::segments::Recording;
    use super::super::testing::TempDir;
    use super::*;

    fn manifest() -> Manifest {
        Manifest::new("test", "wss://feed.example/stream").with_ext(json!({"depth": 10}))
    }

    #[test]
    fn a_manifest_round_trips_with_whatever_the_caller_put_in_it() {
        let dir = TempDir::created("manifest-round-trip");
        let ext = json!({
            "topics": ["prices", "chat"],
            "depth": 10,
            "ratio": 0.1,
            "nested": {"on": true, "nothing": null, "text": "é"},
        });
        let written = manifest()
            .with_ext(ext.clone())
            .join(dir.path())
            .expect("write");
        let read = Manifest::read(dir.path()).expect("read").expect("present");
        assert_eq!(read, written);
        assert_eq!(read.ext, ext);
        assert_eq!(read.transport, "test");
        assert_eq!(read.format_version, VERSION);
        assert_eq!(read.wingfoil_version, env!("CARGO_PKG_VERSION"));
        assert!(read.recorded_at.ends_with("+00:00"), "{}", read.recorded_at);

        let names: Vec<_> = std::fs::read_dir(dir.path())
            .expect("listing")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        assert_eq!(names, [MANIFEST_NAME], "no temporary left behind");
        assert!(
            Recording::new(dir.path())
                .segment_files()
                .expect("listing")
                .is_empty(),
            "and it is not mistaken for a segment"
        );
    }

    #[test]
    fn an_endpoint_never_carries_a_credential() {
        let manifest = Manifest::new(
            "test",
            "wss://me:hunter2@feed.example/stream?api_key=abc&v=2",
        );
        assert!(!manifest.endpoint.contains("hunter2") && !manifest.endpoint.contains("abc"));
        assert!(manifest.endpoint.contains("feed.example/stream"));
    }

    #[test]
    fn a_recording_without_one_is_not_an_error() {
        let dir = TempDir::created("manifest-absent");
        assert_eq!(Manifest::read(dir.path()).expect("read"), None);
    }

    #[test]
    fn a_manifest_that_is_present_and_unreadable_is_an_error() {
        let dir = TempDir::created("manifest-corrupt");
        for text in ["{not json", "{}", r#"{"format_version":1}"#] {
            std::fs::write(Manifest::path(dir.path()), text).expect("write");
            let err = Manifest::read(dir.path()).expect_err("refused");
            assert!(matches!(err, ReplayError::Manifest { .. }), "{err:#?}");
        }
    }

    /// Whatever else a later format changed, the message is about the version.
    #[test]
    fn a_format_this_build_cannot_read_is_refused_by_its_version() {
        let dir = TempDir::created("manifest-future");
        for version in [u64::from(VERSION) + 1, 70_000] {
            std::fs::write(
                Manifest::path(dir.path()),
                format!(r#"{{"format_version":{version},"endpoint":{{"new":"shape"}}}}"#),
            )
            .expect("write");
            let err = Manifest::read(dir.path()).expect_err("refused");
            assert!(
                matches!(err, ReplayError::UnsupportedVersion { found, .. } if found == version),
                "{err:#?}"
            );
        }
    }

    #[test]
    fn a_second_session_over_another_transport_is_refused() {
        let dir = TempDir::created("manifest-transport-clash");
        manifest().join(dir.path()).expect("first session");
        let err = Manifest::new("other", "feed.example")
            .with_ext(json!({"depth": 10}))
            .join(dir.path())
            .expect_err("refused");
        assert!(err.wants_a_new_directory(), "{err:#?}");
        let text = err.to_string();
        assert!(text.contains("transport is test"), "{text}");
    }

    #[test]
    fn a_second_session_with_a_different_ext_is_refused() {
        let dir = TempDir::created("manifest-ext-clash");
        let first = manifest().join(dir.path()).expect("first session");
        let err = manifest()
            .with_ext(json!({"depth": 20}))
            .join(dir.path())
            .expect_err("refused");
        assert!(err.wants_a_new_directory(), "{err:#?}");
        let text = err.to_string();
        assert!(text.contains("10") && text.contains("20"), "{text}");
        assert_eq!(
            Manifest::read(dir.path()).expect("read"),
            Some(first),
            "and the one on disk still describes the segments beside it"
        );
    }

    #[test]
    fn a_second_session_adds_to_what_the_first_counted() {
        let dir = TempDir::created("manifest-second-session");
        let first = manifest().join(dir.path()).expect("first session");
        assert_eq!((first.first_hour.as_ref(), first.frames), (None, 0));
        first
            .counting(3, Some((490_908, 490_909)))
            .store(dir.path())
            .expect("store");

        let second = manifest().join(dir.path()).expect("second session");
        let second = second.counting(2, Some((490_910, 490_910)));
        assert_eq!(second.frames, 5);
        assert_eq!(second.first_hour.as_deref(), Some("20260101T12"));
        assert_eq!(second.last_hour.as_deref(), Some("20260101T14"));
    }
}
