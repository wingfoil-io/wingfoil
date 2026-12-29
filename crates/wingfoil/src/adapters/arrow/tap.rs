//! [`ArrowTap`]: rows handed to a sink by side effect, for a capture that has
//! to hold the cycle that ended its run.

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;

use anyhow::{Result, ensure};
use serde::Serialize;
use serde::de::DeserializeOwned;
use wingfoil::NanoTime;

use super::columnar::{self, SinkTarget, TimePartition};
use super::{ArrowWriteOptions, IpcFile, sink_config};
use crate::fluent::Stream;

/// Rows for an Arrow sink, pushed from inside the cycles of the nodes that see
/// them rather than carried to the sink by a stream.
///
/// A sink on a stream writes what reaches it, and when a node fails, nothing
/// after it in the cycle runs. So the rows of the failing cycle, the input that
/// did not parse among them, are the ones such a sink never sees. A tap's sink
/// takes what was pushed twice over: every time `after` ticks, and once more as
/// the run stops, which happens after a failed cycle too. The last cycle's rows
/// then go where the others went, in the same file, in order, at their own time.
///
/// Make one, clone it into each node that has something to record, and wire its
/// sink last:
///
/// ```
/// use std::time::Duration;
/// use serde::{Deserialize, Serialize};
/// use wingfoil::adapters::arrow::{ArrowTap, ArrowWriteOptions, TimePartition};
/// use wingfoil::prelude::*;
///
/// #[derive(Clone, Default, Serialize, Deserialize)]
/// struct Raw {
///     text: String,
/// }
///
/// # let root = std::env::temp_dir().join(format!("wf_tap_doc_{}", std::process::id()));
/// let g = GraphBuilder::new();
/// let frames = g.ticker(Duration::from_secs(1)).count().map(|n| match n {
///     3 => "garbled".to_owned(),
///     n => n.to_string(),
/// });
///
/// let tap = ArrowTap::new();
/// let seen = tap.clone();
/// let numbers = frames.with_time().try_map(move |(time, text)| {
///     // Before anything that can fail.
///     seen.push(*time, Raw { text: text.clone() })?;
///     Ok(text.parse::<u64>()?)
/// });
/// // .. the rest of the graph, on `numbers` ..
/// let options = ArrowWriteOptions { segments: true, ..Default::default() };
/// tap.write_partitioned(&frames, &root, TimePartition::Hour, options)?;
///
/// // The run fails, and the capture ends with the frame it failed on.
/// let run = g.build().run(RunMode::HistoricalFrom(NanoTime::ZERO), RunFor::Cycles(10));
/// assert!(run.is_err());
/// # std::fs::remove_dir_all(&root)?;
/// # anyhow::Ok(())
/// ```
///
/// Single-threaded, like the graph it is used in: a clone is a handle to the same
/// rows, and there is no lock.
pub struct ArrowTap<T> {
    pushed: Rc<RefCell<Pushed<T>>>,
}

struct Pushed<T> {
    rows: Vec<(NanoTime, T)>,
    /// The time of the last push of this run.
    last: NanoTime,
    /// A sink has been wired to it.
    wired: bool,
}

impl<T> Clone for ArrowTap<T> {
    fn clone(&self) -> Self {
        Self {
            pushed: self.pushed.clone(),
        }
    }
}

impl<T> Default for ArrowTap<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> std::fmt::Debug for ArrowTap<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let pushed = self.pushed.borrow();
        f.debug_struct("ArrowTap")
            .field("pending", &pushed.rows.len())
            .field("wired", &pushed.wired)
            .finish()
    }
}

impl<T> ArrowTap<T> {
    /// A tap with nothing in it. It holds what is pushed until its sink takes
    /// it, so one that is never wired to a sink only grows.
    pub fn new() -> Self {
        Self {
            pushed: Rc::new(RefCell::new(Pushed {
                rows: Vec::new(),
                last: NanoTime::ZERO,
                wired: false,
            })),
        }
    }

    /// Record `row` at `time`: the engine time of the cycle this is called in,
    /// from [`with_time`](crate::fluent::StreamOps::with_time) or
    /// [`Ctx::time`](crate::op::Ctx::time). Rows are written in the order they
    /// are pushed.
    ///
    /// # Errors
    ///
    /// If `time` is before that of the row pushed last, which engine time never
    /// is.
    pub fn push(&self, time: NanoTime, row: T) -> Result<()> {
        let mut pushed = self.pushed.borrow_mut();
        ensure!(
            time >= pushed.last,
            "ArrowTap: a row pushed at {time} after one at {}; push each at the engine time of \
             its cycle",
            pushed.last
        );
        pushed.last = time;
        pushed.rows.push((time, row));
        Ok(())
    }

    /// What has been pushed since this was last called.
    pub(super) fn take(&self) -> Vec<(NanoTime, T)> {
        std::mem::take(&mut self.pushed.borrow_mut().rows)
    }

    /// The run is over. The next, if there is one, may start at an earlier time.
    pub(super) fn end_run(&self) {
        self.pushed.borrow_mut().last = NanoTime::ZERO;
    }

    fn wire(&self) -> Result<()> {
        let wired = std::mem::replace(&mut self.pushed.borrow_mut().wired, true);
        ensure!(!wired, "ArrowTap: this tap already has a sink");
        Ok(())
    }
}

impl<T> ArrowTap<T>
where
    T: Serialize + DeserializeOwned + Clone + Default + 'static,
{
    /// Write what is pushed to `path`, as
    /// [`arrow_write_with_options`](super::ArrowSinkOps::arrow_write_with_options)
    /// writes a stream.
    ///
    /// The rows pushed so far are taken whenever `after` ticks, whatever its
    /// value, and once more as the run stops. Wire this **last**, and give it a
    /// stream that ticks in the cycles that push. Neither is needed for the
    /// rows to be right, since each is written at the time it was pushed with.
    /// They are needed for the rows to be written soon: one pushed after the
    /// sink has run in its cycle, or in a cycle in which `after` does not tick,
    /// waits in memory for the next tick, where no
    /// [`flush_interval`](ArrowWriteOptions::flush_interval) bounds what a kill
    /// would lose.
    ///
    /// # Errors
    ///
    /// At wiring, as `arrow_write_with_options`, or if this tap already has a
    /// sink. In the run, as `arrow_write_with_options`, or if a row was pushed
    /// with a time that is not one of the run's so far. A row that cannot be
    /// written does not keep the rows after it out.
    pub fn write<A: 'static>(
        &self,
        after: &Stream<A>,
        path: impl AsRef<Path>,
        options: ArrowWriteOptions,
    ) -> Result<Stream<()>> {
        self.wire()?;
        let target = SinkTarget::File(path.as_ref().to_path_buf());
        self.write_to(after, target, options)
    }

    /// Write what is pushed under `root`, as
    /// [`arrow_write_partitioned_with_options`](super::ArrowSinkOps::arrow_write_partitioned_with_options)
    /// writes a stream; otherwise as [`write`](Self::write).
    ///
    /// # Errors
    ///
    /// As [`write`](Self::write).
    pub fn write_partitioned<A: 'static>(
        &self,
        after: &Stream<A>,
        root: impl AsRef<Path>,
        partition: TimePartition,
        options: ArrowWriteOptions,
    ) -> Result<Stream<()>> {
        self.wire()?;
        let target = SinkTarget::Partitioned {
            root: root.as_ref().to_path_buf(),
            partition,
            file_name: options.file_name.clone(),
        };
        self.write_to(after, target, options)
    }

    fn write_to<A: 'static>(
        &self,
        after: &Stream<A>,
        target: SinkTarget,
        options: ArrowWriteOptions,
    ) -> Result<Stream<()>> {
        let wired = self.wire_sink(after, target, options);
        // A sink that could not be wired is not one: let a corrected call try.
        if wired.is_err() {
            self.pushed.borrow_mut().wired = false;
        }
        wired
    }

    fn wire_sink<A: 'static>(
        &self,
        after: &Stream<A>,
        target: SinkTarget,
        options: ArrowWriteOptions,
    ) -> Result<Stream<()>> {
        let ipc = options.compression.ipc_options()?;
        columnar::wire_tap_sink::<T, A, IpcFile>(
            self,
            after,
            "arrow_write",
            target,
            sink_config(options),
            ipc,
        )
    }
}
