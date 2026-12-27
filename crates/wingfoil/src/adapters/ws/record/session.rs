//! One switch between recording a connection and replaying one.

use std::path::PathBuf;

use anyhow::Result;
use wingfoil::prelude::*;
use wingfoil::{RunFor, RunMode};

use super::{Opened, Recorder, Replay, ReplayError, TRANSPORT, WsRecordOps, WsReplayOps, manifest};
use crate::adapters::ws::{
    WsConfig, WsDirection, WsMessage, WsRedaction, WsTappedConnection, ws_connect_tapped,
};

/// Either end of a recording, behind one [`connect`](Self::connect), so that a
/// program chooses between live and replay in one place and wires its graph
/// once.
///
/// ```no_run
/// use wingfoil::adapters::ws::record::Session;
/// use wingfoil::adapters::ws::{WsConfig, WsRedaction};
/// use wingfoil::prelude::*;
///
/// # fn main() -> anyhow::Result<()> {
/// let session = if std::env::args().any(|arg| arg == "--replay") {
///     Session::replay("recordings/today")?
/// } else {
///     Session::record("recordings/today")?
/// };
///
/// let g = GraphBuilder::new();
/// let config = WsConfig::new("ws://127.0.0.1:9001").subscribe(r#"{"op":"subscribe"}"#);
/// let connection = session.connect(&g, config, |_, _| WsRedaction::Keep)?;
/// let _ = connection.messages.collapse().print();
/// g.build().run(session.run_mode(), session.run_for(RunFor::Forever))?;
/// session.close()?;
/// # Ok(())
/// # }
/// ```
///
/// It adds nothing the parts do not have. For a window, a manifest `ext` or a
/// flush interval, set up the [`Recorder`] or [`Replay`] and convert it with
/// `Session::from`.
// One of these exists per connection, so its size does not matter, and a `Box`
// would be in every caller's way.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug)]
pub enum Session {
    /// Connect to the socket, and record what crosses it.
    Record(Recorder),
    /// Leave the socket alone and replay a recording of it.
    Replay(Opened),
}

impl Session {
    /// Record into `dir`. See [`Recorder::new`].
    ///
    /// # Errors
    ///
    /// As [`Recorder::new`].
    pub fn record(dir: impl Into<PathBuf>) -> Result<Self, ReplayError> {
        Recorder::new(dir).map(Self::Record)
    }

    /// Replay all of the recording in `dir`. See [`Replay::open`].
    ///
    /// # Errors
    ///
    /// As [`Replay::open`], and if something other than a WebSocket was recorded.
    pub fn replay(dir: impl Into<PathBuf>) -> Result<Self, ReplayError> {
        let opened = Replay::new(dir).open()?;
        opened.accepts_transport(TRANSPORT)?;
        Ok(Self::Replay(opened))
    }

    /// The connection, live or recorded.
    ///
    /// `redact` decides what may be written down, as in
    /// [`WsTap::redact`](crate::adapters::ws::WsTap::redact). It is an argument
    /// and not a setting so that it cannot be forgotten; pass
    /// `|_, _| WsRedaction::Keep` for a protocol that puts no secrets in its
    /// frames. A recorder without a manifest is given a plain one naming
    /// `config`'s URL.
    ///
    /// A replay uses neither argument.
    ///
    /// # Errors
    ///
    /// Recording: as [`ws_connect_tapped`] and [`Recorder::describing`].
    /// Replaying: if something other than a WebSocket was recorded.
    pub fn connect(
        &self,
        g: &GraphBuilder,
        config: impl Into<WsConfig>,
        redact: impl FnMut(WsDirection, &WsMessage) -> WsRedaction + 'static,
    ) -> Result<WsTappedConnection> {
        match self {
            Self::Record(recorder) => {
                let config = config.into();
                match recorder.manifest() {
                    None => {
                        recorder.clone().describing(manifest(&config.url))?;
                    }
                    Some(manifest) => anyhow::ensure!(
                        manifest.transport == TRANSPORT,
                        "the recorder is described as recording `{}`, and this records a \
                         WebSocket: describe it with `ws::record::manifest`",
                        manifest.transport
                    ),
                }
                ws_connect_tapped(g, RunMode::RealTime, config, recorder.tap().redact(redact))
            }
            Self::Replay(opened) => {
                opened.accepts_transport(TRANSPORT)?;
                Ok(opened.replay(g))
            }
        }
    }

    /// The run mode that goes with it.
    pub fn run_mode(&self) -> RunMode {
        match self {
            Self::Record(_) => RunMode::RealTime,
            Self::Replay(opened) => opened.run_mode(),
        }
    }

    /// How long to run: `live` when recording, the length of the recording when
    /// replaying.
    pub fn run_for(&self, live: RunFor) -> RunFor {
        match self {
            Self::Record(_) => live,
            Self::Replay(opened) => opened.run_for(),
        }
    }

    /// Finish the recording ([`Recorder::close`]). Nothing to do for a replay.
    ///
    /// # Errors
    ///
    /// As [`Recorder::close`].
    pub fn close(&self) -> Result<()> {
        match self {
            Self::Record(recorder) => recorder.close(),
            Self::Replay(_) => Ok(()),
        }
    }
}

impl From<Recorder> for Session {
    fn from(recorder: Recorder) -> Self {
        Self::Record(recorder)
    }
}

impl From<Opened> for Session {
    fn from(opened: Opened) -> Self {
        Self::Replay(opened)
    }
}
