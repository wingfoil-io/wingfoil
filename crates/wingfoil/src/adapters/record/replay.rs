//! The replaying half: a recording, opened and put on a graph.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::anyhow;
use wingfoil::channel::ChannelSender;
use wingfoil::prelude::*;
use wingfoil::{Burst, NanoTime, RunFor, RunMode};

use super::error::ReplayError;
use super::frame::Record;
use super::manifest::Manifest;
use super::segments::{self, After, Planned, Recording};
use crate::interp::StopHandle;

/// Roughly how many bytes of frames the reader thread may hold ahead of the
/// graph. Channels are bounded by count, so this is what
/// [`DEFAULT_BUFFER_FRAMES`] is derived from.
pub const DEFAULT_BUFFER_BYTES: usize = 64 * 1024 * 1024;

/// The frame size [`DEFAULT_BUFFER_FRAMES`] is budgeted against: a large common
/// one, since a bound has to hold for the frames that stress it.
pub const ASSUMED_FRAME_BYTES: usize = 8 * 1024;

/// How many frames the reader thread may run ahead of the graph, unless
/// [`Replay::buffer_frames`] says otherwise.
pub const DEFAULT_BUFFER_FRAMES: usize = DEFAULT_BUFFER_BYTES / ASSUMED_FRAME_BYTES;

/// The stretch of engine time a replay covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span {
    /// The first record's time.
    pub start: NanoTime,
    /// The last record's time.
    pub end: NanoTime,
}

impl Span {
    /// How long a run from [`start`](Self::start) has to be to include the cycle
    /// at [`end`](Self::end). A historical run executes a cycle exactly on its
    /// bound, so this is the difference and no more.
    pub fn duration(&self) -> Duration {
        Duration::from(self.end - self.start)
    }
}

/// A recording, and the questions to answer before opening it: the whole of it
/// or a [window](Self::between), and how long to [run on](Self::tail) after.
///
/// Nothing touches the disk until [`open`](Self::open).
///
/// ```no_run
/// use wingfoil::adapters::record::Replay;
/// use wingfoil::prelude::*;
///
/// # fn main() -> anyhow::Result<()> {
/// let opened = Replay::new("recordings/today").open()?;
///
/// let g = GraphBuilder::new();
/// // A transport has something better: the connection it gives a live graph.
/// let records = opened.records(&g);
/// // ... wire `records`, then:
/// g.build().run(opened.run_mode(), opened.run_for())?;
/// # let _ = records;
/// # Ok(())
/// # }
/// ```
#[derive(Clone, Debug)]
pub struct Replay {
    recording: Recording,
    buffer: usize,
    window: Option<(NanoTime, NanoTime)>,
    tail: Duration,
}

impl Replay {
    /// Replay the recording in `dir`.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            recording: Recording::new(dir),
            buffer: DEFAULT_BUFFER_FRAMES,
            window: None,
            tail: Duration::ZERO,
        }
    }

    /// Replay only the records in `[from, to]`, both included.
    ///
    /// Only the segments whose hour the window touches are decompressed, so an
    /// hour out of a week costs an hour.
    ///
    /// **A `from` inside a session is moved back to where that session
    /// connected**, with a warning. What the peer sends first (a subscription
    /// reply, a snapshot) is usually what makes the rest mean anything, and a
    /// replay that skipped it would run to the end looking like a quiet day. If
    /// no connect is recorded at or before `from`, the window starts at `from`,
    /// also with a warning.
    #[must_use]
    pub fn between(mut self, from: NanoTime, to: NanoTime) -> Self {
        self.window = Some((from, to));
        self
    }

    /// Keep the run going for `tail` past the last record, for a graph with
    /// something left to do after the data stops: a window to close, a
    /// timeout to fire. The default is zero.
    #[must_use]
    pub fn tail(mut self, tail: Duration) -> Self {
        self.tail = tail;
        self
    }

    /// Override how far ahead of the graph the reader thread may read, in
    /// frames. The point of the bound is memory, so multiply by the size of the
    /// frames in this recording before raising it. See
    /// [`DEFAULT_BUFFER_BYTES`].
    #[must_use]
    pub fn buffer_frames(mut self, frames: usize) -> Self {
        self.buffer = frames;
        self
    }

    /// Where the recording is.
    pub fn dir(&self) -> &Path {
        self.recording.dir()
    }

    /// Look at the directory once: list the segments, apply the
    /// [hole rule](mod@super::segments#the-hole-rule), read the manifest, and
    /// find the first and last record.
    ///
    /// # Errors
    ///
    /// If the recording cannot be listed, is empty, has a hole in it, holds
    /// nothing readable in range, or has a manifest that cannot be read or is in
    /// a format this build does not read.
    pub fn open(self) -> Result<Opened, ReplayError> {
        let dir = self.recording.dir().to_path_buf();
        let manifest = Manifest::read(&dir)?;
        let window = self.window_from_a_connect()?;
        let plan = segments::plan(&self.recording, window)?;
        let span = scan_span(&dir, &plan, window)?;
        log::info!(
            "replay: {} segment(s) of {} over {} .. {}",
            plan.len(),
            dir.display(),
            span.start,
            span.end
        );
        Ok(Opened {
            dir,
            plan,
            span,
            tail: self.tail,
            buffer: self.buffer,
            manifest,
        })
    }

    /// The window with its `from` moved back to the last connect at or before
    /// it. See [`between`](Self::between).
    ///
    /// That connect may be in a segment the window does not touch, so this walks
    /// the whole listing backwards, stopping at the first one it finds.
    fn window_from_a_connect(&self) -> Result<Option<(NanoTime, NanoTime)>, ReplayError> {
        let Some((from, to)) = self.window else {
            return Ok(None);
        };
        let connect = segments::plan(&self.recording, None)?
            .iter()
            .rev()
            .filter(|planned| segments::first_record(&planned.path).is_some_and(|at| at <= from))
            .find_map(|planned| segments::last_session_start(&planned.path, from));
        Ok(Some(match connect {
            Some(connect) if connect < from => {
                log::warn!(
                    "replay: {from} is inside a session that connected at {connect}; \
                     replaying from there"
                );
                (connect, to)
            }
            Some(_) => (from, to),
            None => {
                log::warn!(
                    "replay: no connect is recorded at or before {from}; replaying from \
                     there as asked, without the start of its session"
                );
                (from, to)
            }
        }))
    }
}

/// A recording that has been looked at: which segments, over what span, under
/// which run mode. Everything a run needs comes off this.
#[derive(Clone, Debug)]
pub struct Opened {
    dir: PathBuf,
    plan: Vec<Planned>,
    span: Span,
    tail: Duration,
    buffer: usize,
    manifest: Option<Manifest>,
}

impl Opened {
    /// Where the recording is.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The first and last instants this replay covers: of the recording, or of
    /// the records inside the [window](Replay::between).
    pub fn span(&self) -> Span {
        self.span
    }

    /// What the recording says about itself, or `None` if it has no manifest.
    pub fn manifest(&self) -> Option<&Manifest> {
        self.manifest.as_ref()
    }

    /// How many segments this replay reads.
    pub fn segments(&self) -> usize {
        self.plan.len()
    }

    /// The run mode to replay under: historical, from the first record.
    pub fn run_mode(&self) -> RunMode {
        RunMode::HistoricalFrom(self.span.start)
    }

    /// How long to run: the span plus the [tail](Replay::tail).
    ///
    /// The bound matters. A replay that reaches its end stops scheduling, but a
    /// `ticker` in the same graph does not, and would run a
    /// [`RunFor::Forever`] on through empty time.
    pub fn run_for(&self) -> RunFor {
        RunFor::Duration(self.span.duration() + self.tail)
    }

    /// Whether this can be replayed under `run_mode`. Checked again when the
    /// graph starts, so calling it is for finding out sooner.
    ///
    /// An earlier start than [`run_mode`](Self::run_mode)'s is fine, which is
    /// what lets two recordings be replayed in one graph: start at the earlier.
    ///
    /// # Errors
    ///
    /// If the mode is realtime, or starts after the first record.
    pub fn accepts(&self, run_mode: RunMode) -> Result<(), ReplayError> {
        match run_mode {
            RunMode::RealTime => Err(ReplayError::RealTime),
            RunMode::HistoricalFrom(start) if start > self.span.start => {
                Err(ReplayError::StartsLate {
                    dir: self.dir.clone(),
                    first: self.span.start,
                    start,
                })
            }
            RunMode::HistoricalFrom(_) => Ok(()),
        }
    }

    /// Whether `transport` may replay this: whether its manifest names it, or it
    /// has no manifest to say otherwise. Checked again when a
    /// [`replay_as`](Self::replay_as) starts.
    ///
    /// # Errors
    ///
    /// [`ReplayError::WrongTransport`] if it names another.
    pub fn accepts_transport(&self, transport: &str) -> Result<(), ReplayError> {
        match &self.manifest {
            Some(manifest) if manifest.transport != transport => Err(ReplayError::WrongTransport {
                dir: self.dir.clone(),
                recorded: manifest.transport.clone(),
                expected: transport.to_string(),
            }),
            _ => Ok(()),
        }
    }

    /// Every record as it was written, both directions and the session events
    /// between them, at its recorded time, with same-instant records in one
    /// [`Burst`]. Whichever transport wrote it: for tools that read a recording
    /// rather than run a graph on it.
    ///
    /// The segments are read on a thread of their own as the graph consumes
    /// them, so a recording larger than memory is fine. Reading starts when the
    /// graph does; damage part-way through fails the run there.
    pub fn records(&self, g: &GraphBuilder) -> Stream<Burst<Record>> {
        self.source(g, None, |record| Ok(Some(record)))
    }

    /// [`records`](Self::records), for a transport to build its replay on: each
    /// record as `convert` turns it into the transport's own item, or dropped
    /// where that is `None`. A transport drops outbound frames, since the graph
    /// being replayed sends its own.
    ///
    /// Bursts are of the items that are left, so an instant that held only dropped
    /// records does not tick.
    ///
    /// The run fails if the recording was written by a transport other than
    /// `transport` ([`accepts_transport`](Self::accepts_transport)), or with
    /// [`ReplayError::Unconvertible`] at a record `convert` refuses. It should
    /// refuse a [`tag`](super::Frame::tag) it does not know rather than guess.
    /// `convert` runs on the reader thread.
    pub fn replay_as<T, F>(
        &self,
        g: &GraphBuilder,
        transport: &'static str,
        convert: F,
    ) -> Stream<Burst<T>>
    where
        T: Clone + Default + Send + 'static,
        F: Fn(Record) -> anyhow::Result<Option<T>> + Clone + Send + 'static,
    {
        self.source(g, Some(transport), convert)
    }

    /// The reader thread, as a source.
    fn source<T, F>(
        &self,
        g: &GraphBuilder,
        transport: Option<&'static str>,
        convert: F,
    ) -> Stream<Burst<T>>
    where
        T: Clone + Default + Send + 'static,
        F: Fn(Record) -> anyhow::Result<Option<T>> + Clone + Send + 'static,
    {
        let opened = self.clone();
        g.source(move |b| {
            let buffer = opened.buffer;
            b.source_at_start_with_params(Some(buffer), move |sender, run_mode, _, _| {
                opened.accepts(run_mode)?;
                if let Some(transport) = transport {
                    opened.accepts_transport(transport)?;
                }
                let plan = opened.plan.clone();
                let span = opened.span;
                let convert = convert.clone();
                std::thread::Builder::new()
                    .name("record-replay".into())
                    .spawn(move || {
                        deliver(&sender, |sender| pump(&plan, span, sender, convert));
                    })
                    .map_err(|e| ReplayError::io("spawning the replay reader", e))?;
                // Nothing to stop: once the graph is gone the next send fails,
                // and that ends the thread.
                Ok(StopHandle::new(()))
            })
        })
    }
}

/// The first and last instants the planned segments cover, clamped to `window`.
fn scan_span(
    dir: &Path,
    plan: &[Planned],
    window: Option<(NanoTime, NanoTime)>,
) -> Result<Span, ReplayError> {
    let dir = || dir.to_path_buf();
    if plan.is_empty() {
        return Err(match window {
            Some((from, to)) => ReplayError::NoSegmentsInWindow {
                dir: dir(),
                from,
                to,
            },
            None => ReplayError::NoSegments { dir: dir() },
        });
    }
    let (from, to) = window.unwrap_or((NanoTime::ZERO, NanoTime::MAX));
    let recorded_start = plan
        .iter()
        .find_map(|planned| segments::first_record(&planned.path))
        .ok_or_else(|| ReplayError::NoReadableRecord { dir: dir() })?;
    // Backwards past any segment with nothing in it, which is what a kill just
    // after the hour turned leaves last.
    let recorded_end = plan
        .iter()
        .rev()
        .find_map(|planned| segments::last_record(&planned.path, to))
        .unwrap_or(recorded_start);
    let span = Span {
        start: recorded_start.max(from),
        end: recorded_end.min(to),
    };
    if span.end < span.start {
        return Err(ReplayError::EmptyWindow {
            dir: dir(),
            from,
            to,
            recorded_start,
            recorded_end,
        });
    }
    Ok(span)
}

/// Run the reader's job, routing whatever comes out of it into the graph.
///
/// The panic arm is the point. A thread that unwinds just stops, and the graph
/// must not take that for the end of the recording.
fn deliver<T>(
    sender: &ChannelSender<T>,
    job: impl FnOnce(&ChannelSender<T>) -> Result<u64, ReplayError>,
) {
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job(sender)));
    let err = match outcome {
        Ok(Ok(sent)) => {
            log::info!("replay: {sent} record(s) replayed");
            sender.close();
            return;
        }
        Ok(Err(err)) => err.into(),
        Err(panic) => {
            let what = panic
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("no message");
            anyhow!("replay: the reader panicked ({what}), so the recording is not fully replayed")
        }
    };
    sender.send_error(err);
}

/// Read every planned segment in order, sending each record inside `span` at its
/// recorded time. What a segment that stops early means is
/// [`Planned::stopped`]'s to say.
fn pump<T>(
    plan: &[Planned],
    span: Span,
    sender: &ChannelSender<T>,
    convert: impl Fn(Record) -> anyhow::Result<Option<T>>,
) -> Result<u64, ReplayError> {
    let mut sent = 0;
    for planned in plan {
        let mut last = None;
        let mut read_segment = || {
            let mut reader = Recording::open(&planned.path)?;
            while let Some(record) = reader.read()? {
                let time = record.time();
                // A segment is a superset of a window that cuts across it.
                if time < span.start {
                    continue;
                }
                if time > span.end {
                    return Ok(false);
                }
                last = Some(time);
                let converted = convert(record).map_err(|source| ReplayError::Unconvertible {
                    path: planned.path.clone(),
                    time,
                    source,
                })?;
                let Some(value) = converted else {
                    continue;
                };
                if !sender.send_at(value, time) {
                    log::debug!("replay: the graph is gone after {sent} record(s)");
                    return Ok(false);
                }
                sent += 1;
            }
            Ok(true)
        };
        match read_segment() {
            Ok(true) => {}
            Ok(false) => return Ok(sent),
            // The segment is fine. It is the transport that cannot use it.
            Err(err @ ReplayError::Unconvertible { .. }) => return Err(err),
            Err(err) => match planned.stopped(err, sent, last)? {
                After::EndOfRecording => return Ok(sent),
                After::NextSegment => {}
            },
        }
    }
    Ok(sent)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_with(job: fn(&ChannelSender<Record>) -> Result<u64, ReplayError>) -> anyhow::Result<()> {
        let g = GraphBuilder::new();
        let (records, sender) = g.channel::<Record>();
        let _ = records.for_each(|_: &Burst<Record>| Ok(()));
        let reader = std::thread::spawn(move || deliver(&sender, job));
        let ran = g.build().run(
            RunMode::HistoricalFrom(NanoTime::new(1)),
            RunFor::Duration(Duration::from_secs(1)),
        );
        reader.join().expect("the panic was caught");
        ran
    }

    #[test]
    fn a_panicking_reader_fails_the_run_rather_than_ending_it() {
        let err = run_with(|_| panic!("a crafted segment")).expect_err("fails");
        let text = format!("{err:#}");
        assert!(
            text.contains("panicked") && text.contains("a crafted segment"),
            "{text}"
        );
        run_with(|_| Ok(0)).expect("the control: a reader that finished is no error");
    }
}
