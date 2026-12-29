//! One IPC message at a time, checked before anything believes it.
//!
//! A stream file is a run of messages: a continuation marker, a length, that
//! many bytes of flatbuffer, and the body the flatbuffer declares. `arrow-ipc`
//! reads all of that, but takes the numbers in it at their word: a buffer that
//! reaches past its body panics and a compressed buffer's claimed size is
//! allocated before a byte of it is decompressed. And the format has no
//! checksum, so a flipped bit in a value is simply another value.
//!
//! So this module does its own framing, and `arrow-ipc` only decodes what has
//! passed:
//!
//! - **Bounds**, for every file: no length is believed beyond the bytes the file
//!   has ([`Messages::next`]), and no buffer beyond its body ([`check_batch`]).
//! - **Checksums**, for files this adapter wrote: [`head`] puts one in every
//!   message, in the `custom_metadata` the IPC format gives a message for
//!   exactly such things, so other Arrow readers see an ordinary stream.
//!
//! # The checksum
//!
//! [`CHECKSUM_KEY`] holds 32 hex digits, two XXH64s:
//!
//! - the first of the message's head, meaning the eight bytes of framing and
//!   the padded flatbuffer, with these sixteen digits themselves read as zeros;
//! - the second of its body.
//!
//! The head covers the second, so together they cover every byte of the message.
//! They are apart so that a damaged body length can be told from a body cut
//! short, which there is nothing to hash. The schema message has one too, which
//! is what says that every message after it must.
//!
//! XXH64 because this is against decay and not an adversary: it is fast,
//! streams, is 64 bits wide, and the `parquet` adapter compiles the same crate.

use std::fs::File;
use std::hash::Hasher;
use std::io::{BufReader, Read};
use std::ops::Range;

use anyhow::{Context, Result};
use arrow_ipc::convert::{IpcSchemaEncoder, metadata_to_fb};
use arrow_ipc::writer::DictionaryTracker;
use arrow_ipc::{MessageHeader, MetadataVersion, root_as_message};
use arrow_schema::Schema;
use twox_hash::XxHash64;

/// The key of a message's checksum in its `custom_metadata`.
const CHECKSUM_KEY: &str = "wingfoil.xxh64";
/// Hex digits in one XXH64.
const DIGITS: usize = 16;
const ZEROS: [u8; DIGITS] = [b'0'; DIGITS];

const CONTINUATION: [u8; 4] = [0xff; 4];
/// The end-of-stream marker: a message of no length.
pub(super) const END_OF_STREAM: [u8; 8] = [0xff, 0xff, 0xff, 0xff, 0, 0, 0, 0];
/// What `arrow-ipc` aligns bodies to, and so what a head is padded to.
const ALIGNMENT: usize = 64;

/// XXH64 of `parts`, one after another.
pub(super) fn xxh64(parts: &[&[u8]]) -> u64 {
    let mut hash = XxHash64::with_seed(0);
    for part in parts {
        hash.write(part);
    }
    hash.finish()
}

/// The digest of a whole file, for a segment's marker: XXH64 of its heads and its
/// end-of-stream marker, in order. A head holds the hash of its body, so this
/// covers every byte of a file whose messages match their checksums, without
/// hashing the bodies twice.
pub(super) struct Digest(XxHash64);

impl Digest {
    pub(super) fn new() -> Self {
        Self(XxHash64::with_seed(0))
    }

    /// Everything but the bodies, as it is written or read.
    pub(super) fn add(&mut self, bytes: &[u8]) {
        self.0.write(bytes);
    }

    pub(super) fn finish(&self) -> u64 {
        self.0.finish()
    }
}

/// How a hash is written down, in a message and in a segment's marker.
pub(super) fn hex(hash: u64) -> String {
    format!("{hash:016x}")
}

// ---------------------------------------------------------------------------
// Writing
// ---------------------------------------------------------------------------

/// What a message is about.
pub(super) enum Content<'a> {
    Schema(&'a Schema),
    /// A record batch, as the flatbuffer `arrow-ipc` encoded for it.
    Batch(&'a [u8]),
}

/// The head of a message, framed, padded and carrying its checksum: everything
/// that goes in the file before `body`.
///
/// `arrow-ipc` writes no custom metadata on a message, so this builds the
/// flatbuffer again with it, out of `arrow-ipc`'s own encoder and builders.
pub(super) fn head(content: Content<'_>, body: &[u8]) -> Result<Vec<u8>> {
    let mut dictionaries = DictionaryTracker::new(false);
    // Encoding an empty schema is how to come by a flatbuffer builder of the
    // version `arrow-ipc` was built with, without depending on that crate and
    // having to keep the two in step.
    let mut fbb = IpcSchemaEncoder::new().schema_to_fb(&Schema::empty());
    fbb.reset();
    let blank = format!("{}{}", "0".repeat(DIGITS), hex(xxh64(&[body])));
    let checksum = metadata_to_fb(
        &mut fbb,
        &[(CHECKSUM_KEY.to_owned(), blank)].into_iter().collect(),
    );
    let (version, kind, header) = match content {
        Content::Schema(schema) => {
            let schema = IpcSchemaEncoder::new()
                .with_dictionary_tracker(&mut dictionaries)
                .schema_to_fb_offset(&mut fbb, schema);
            (
                MetadataVersion::V5,
                MessageHeader::Schema,
                schema.as_union_value(),
            )
        }
        Content::Batch(encoded) => {
            let message = root_as_message(encoded)
                .map_err(|e| anyhow::anyhow!("re-reading an encoded batch: {e}"))?;
            let batch = message
                .header_as_record_batch()
                .context("the encoded message is not a record batch")?;
            let compression = batch.compression().map(|from| {
                let mut to = arrow_ipc::BodyCompressionBuilder::new(&mut fbb);
                to.add_method(from.method());
                to.add_codec(from.codec());
                to.finish()
            });
            let nodes: Vec<_> = batch.nodes().iter().flatten().copied().collect();
            let nodes = fbb.create_vector(&nodes);
            let buffers: Vec<_> = batch.buffers().iter().flatten().copied().collect();
            let buffers = fbb.create_vector(&buffers);
            let variadic = batch.variadicBufferCounts().map(|counts| {
                let counts: Vec<i64> = counts.iter().collect();
                fbb.create_vector(&counts)
            });
            let mut to = arrow_ipc::RecordBatchBuilder::new(&mut fbb);
            to.add_length(batch.length());
            to.add_nodes(nodes);
            to.add_buffers(buffers);
            if let Some(compression) = compression {
                to.add_compression(compression);
            }
            if let Some(variadic) = variadic {
                to.add_variadicBufferCounts(variadic);
            }
            let batch = to.finish().as_union_value();
            (message.version(), MessageHeader::RecordBatch, batch)
        }
    };
    let mut message = arrow_ipc::MessageBuilder::new(&mut fbb);
    message.add_version(version);
    message.add_header_type(kind);
    message.add_header(header);
    message.add_bodyLength(i64::try_from(body.len())?);
    message.add_custom_metadata(checksum);
    let message = message.finish();
    fbb.finish(message, None);

    let flatbuffer = fbb.finished_data();
    let padded = (8 + flatbuffer.len()).next_multiple_of(ALIGNMENT);
    let mut head = Vec::with_capacity(padded);
    head.extend_from_slice(&CONTINUATION);
    head.extend_from_slice(&i32::try_from(padded - 8)?.to_le_bytes());
    head.extend_from_slice(flatbuffer);
    head.resize(padded, 0);

    let at = root_as_message(&head[8..])
        .ok()
        .and_then(|message| checksum_at(&head[8..], &message))
        .context("invariant: the checksum just written is there")?;
    let at = 8 + at.start..8 + at.start + DIGITS;
    let sum = hex(xxh64(&[&head]));
    head[at].copy_from_slice(sum.as_bytes());
    Ok(head)
}

/// Where in `flatbuffer` the message parsed from it keeps its checksum. `None`
/// if it has none; the length is whatever is there.
fn checksum_at(flatbuffer: &[u8], message: &arrow_ipc::Message<'_>) -> Option<Range<usize>> {
    let value = message
        .custom_metadata()?
        .iter()
        .find(|entry| entry.key() == Some(CHECKSUM_KEY))?
        .value()?;
    // A slice of `flatbuffer`, so the distance between the two is its offset.
    let start = value.as_ptr() as usize - flatbuffer.as_ptr() as usize;
    Some(start..start + value.len())
}

// ---------------------------------------------------------------------------
// Reading
// ---------------------------------------------------------------------------

/// A whole message that has passed every check in this module.
pub(super) struct Message {
    /// Where in the file it starts.
    pub(super) start: u64,
    pub(super) flatbuffer: Vec<u8>,
    pub(super) body: Vec<u8>,
}

/// Why there is no next message.
pub(super) enum Stop {
    /// The end-of-stream marker, or the end of the file where a message would
    /// have started.
    End,
    /// The file ends inside the message, or a damaged length says it does.
    /// `certain` if a checksum has ruled the second out.
    Cut { why: String, certain: bool },
    /// Something in the message cannot be right.
    Damaged(String),
}

/// The messages of one file.
pub(super) struct Messages {
    file: BufReader<File>,
    /// Bytes consumed.
    pub(super) at: u64,
    /// The file's length when it was last looked at: at open, and again when a
    /// message runs past it, a live recorder having perhaps written more.
    /// `u64::MAX` for something with no length to ask for, such as a pipe.
    pub(super) len: u64,
    regular: bool,
    verify: bool,
    /// Whether messages begin with the continuation marker. The first decides.
    marked: Option<bool>,
    /// Whether the messages have checksums. The first one decides, and one that
    /// differs from it has been damaged.
    summed: Option<bool>,
    /// Of the messages so far.
    digest: Digest,
}

impl Messages {
    /// `verify`: check the messages' checksums.
    pub(super) fn new(file: File, verify: bool) -> std::io::Result<Self> {
        let metadata = file.metadata()?;
        let regular = metadata.is_file();
        Ok(Self {
            file: BufReader::new(file),
            at: 0,
            len: if regular { metadata.len() } else { u64::MAX },
            regular,
            verify,
            marked: None,
            summed: None,
            digest: Digest::new(),
        })
    }

    /// Whether the file's messages have checksums; `false` before the first.
    pub(super) fn summed(&self) -> bool {
        self.summed == Some(true)
    }

    /// The digest of the messages so far, and of the end-of-stream marker once
    /// that is reached.
    pub(super) fn digest(&self) -> u64 {
        self.digest.finish()
    }

    /// The bytes the file has after the last one consumed; 0 if it has no length.
    pub(super) fn left_over(&self) -> u64 {
        if self.regular { self.len - self.at } else { 0 }
    }

    /// Append the next `n` bytes to `to`, or return `false` if the file does not
    /// have them. Nothing is allocated for bytes that are not there.
    fn read(&mut self, n: u64, to: &mut Vec<u8>) -> std::io::Result<bool> {
        const MOST_RESERVED: u64 = 64 << 20;
        if self.regular && n > self.len.saturating_sub(self.at) {
            self.len = self.file.get_ref().metadata()?.len().max(self.at);
        }
        if n > self.len - self.at {
            return Ok(false);
        }
        let before = to.len();
        to.reserve_exact(n.min(MOST_RESERVED) as usize);
        (&mut self.file).take(n).read_to_end(to)?;
        let read = (to.len() - before) as u64;
        self.at += read;
        if read < n {
            self.len = self.at;
            return Ok(false);
        }
        Ok(true)
    }

    /// The next message, checked as far as it can be without its schema.
    pub(super) fn next(&mut self) -> Result<Message, Stop> {
        let start = self.at;
        let io = |e: std::io::Error| Stop::Damaged(format!("reading at byte {start}: {e}"));
        let damaged = |why: String| Stop::Damaged(format!("the message at byte {start} {why}"));

        let mut frame = Vec::with_capacity(8);
        if !self.read(4, &mut frame).map_err(io)? {
            if self.len == start {
                return Err(Stop::End);
            }
            return Err(Stop::Cut {
                why: "it ends in the framing".to_owned(),
                certain: false,
            });
        }
        // Without the marker it is a stream from before Arrow 0.15, whose
        // messages begin with the length.
        let marked = frame == CONTINUATION;
        if marked && !self.read(4, &mut frame).map_err(io)? {
            return Err(Stop::Cut {
                why: "it ends in the framing".to_owned(),
                certain: false,
            });
        }
        self.digest.add(&frame);
        let claimed = frame
            .last_chunk::<4>()
            .map_or(0, |n| i32::from_le_bytes(*n));
        if claimed == 0 {
            return Err(Stop::End);
        }
        if *self.marked.get_or_insert(marked) != marked {
            return Err(damaged("does not start as the first one did".to_owned()));
        }
        let claimed = u64::try_from(claimed)
            .map_err(|_| damaged(format!("has a metadata length of {claimed}")))?;
        let mut flatbuffer = Vec::new();
        if !self.read(claimed, &mut flatbuffer).map_err(io)? {
            return Err(Stop::Cut {
                why: format!("its metadata would be {claimed} bytes"),
                certain: false,
            });
        }
        self.digest.add(&flatbuffer);
        let message = root_as_message(&flatbuffer)
            .map_err(|e| damaged(format!("has metadata that does not parse: {e}")))?;

        // The head's checksum, and the body's, to be compared further down.
        let sums = if self.verify {
            self.sums(&frame, &flatbuffer, &message).map_err(&damaged)?
        } else {
            None
        };
        // Before the body is read: a head that does not match says nothing
        // true about how long its body is, and that could be the rest of the file.
        if sums.as_ref().is_some_and(|sums| !sums.head) {
            return Err(damaged("does not match its checksum".to_owned()));
        }
        let body_len = message.bodyLength();
        let mut body = Vec::new();
        let whole = match u64::try_from(body_len) {
            Ok(n) => self.read(n, &mut body).map_err(io)?,
            Err(_) => return Err(damaged(format!("has a body length of {body_len}"))),
        };
        if !whole {
            return Err(Stop::Cut {
                why: format!("its body would be {body_len} bytes"),
                certain: sums.is_some(),
            });
        }
        if let Some(sums) = sums
            && sums.body != hex(xxh64(&[&body])).as_bytes()
        {
            return Err(damaged("does not match its checksum".to_owned()));
        }
        let batch = match message.header_type() {
            MessageHeader::RecordBatch => message.header_as_record_batch(),
            MessageHeader::DictionaryBatch => {
                message.header_as_dictionary_batch().and_then(|d| d.data())
            }
            _ => None,
        };
        if let Some(batch) = batch {
            check_batch(&batch, &body).map_err(&damaged)?;
        }
        Ok(Message {
            start,
            flatbuffer,
            body,
        })
    }

    /// Check a message's head against its checksum. `None` if this file has none.
    fn sums(
        &mut self,
        frame: &[u8],
        flatbuffer: &[u8],
        message: &arrow_ipc::Message<'_>,
    ) -> Result<Option<Sums>, String> {
        let at = checksum_at(flatbuffer, message);
        if *self.summed.get_or_insert(at.is_some()) != at.is_some() {
            return Err(match at {
                Some(_) => "has a checksum and the schema message does not".to_owned(),
                None => "has no checksum and the schema message does".to_owned(),
            });
        }
        let Some(at) = at else {
            return Ok(None);
        };
        if at.len() != 2 * DIGITS {
            return Err("has a checksum of the wrong length".to_owned());
        }
        let (before, value) = (&flatbuffer[..at.start], &flatbuffer[at.clone()]);
        let (head, body) = value.split_at(DIGITS);
        let actual = xxh64(&[frame, before, &ZEROS, body, &flatbuffer[at.end..]]);
        Ok(Some(Sums {
            head: head == hex(actual).as_bytes(),
            body: body.to_vec(),
        }))
    }
}

struct Sums {
    /// The head matches its checksum.
    head: bool,
    /// What the body's should be.
    body: Vec<u8>,
}

/// Check everything a batch says about its body that `arrow-ipc` would act on
/// without checking: where the buffers are, how large the compressed ones claim
/// to be, and how many rows there are.
fn check_batch(batch: &arrow_ipc::RecordBatch<'_>, body: &[u8]) -> Result<(), String> {
    /// Past any batch that fits in memory, and far short of where sizes computed
    /// from a row count overflow.
    const MOST_ROWS: i64 = 1 << 40;
    /// Rows in a batch without a byte of data (every column is null, or there
    /// are none), where nothing else bounds them. Each still becomes a record.
    const MOST_ROWS_WITHOUT_DATA: i64 = 1 << 24;

    let compressed = batch.compression().is_some();
    let (mut data, mut end) = (0, 0);
    for buffer in batch.buffers().iter().flatten() {
        let (offset, len) = (buffer.offset(), buffer.length());
        let bytes = usize::try_from(offset)
            .ok()
            .zip(usize::try_from(len).ok())
            .and_then(|(offset, len)| body.get(offset..offset.checked_add(len)?))
            .ok_or_else(|| {
                format!(
                    "has a buffer of {len} bytes at {offset}, outside its body of {}",
                    body.len()
                )
            })?;
        data += bytes.len();
        end = end.max(offset as usize + bytes.len());
        if compressed && !bytes.is_empty() {
            check_claimed_size(bytes)?;
        }
    }
    // Padding aside, buffers fill the body. More than padding is a length that
    // has taken in what follows, a whole batch perhaps, which would be skipped.
    if body.len() - end >= ALIGNMENT {
        return Err(format!(
            "has a body of {} bytes and uses only {end} of them",
            body.len()
        ));
    }
    let most_rows = if data == 0 {
        MOST_ROWS_WITHOUT_DATA
    } else {
        MOST_ROWS
    };
    let nodes = batch.nodes().iter().flatten().copied().collect::<Vec<_>>();
    let lengths = nodes.iter().map(|node| node.length());
    if let Some(rows) = lengths
        .chain([batch.length()])
        .find(|rows| !(0..=most_rows).contains(rows))
    {
        return Err(format!("claims {rows} rows in {data} bytes"));
    }
    if let Some(node) = nodes
        .iter()
        .find(|node| !(0..=node.length()).contains(&node.null_count()))
    {
        return Err(format!(
            "claims {} nulls in {} rows",
            node.null_count(),
            node.length()
        ));
    }
    Ok(())
}

/// Check the uncompressed size a compressed buffer starts with, which is
/// allocated before anything is decompressed.
fn check_claimed_size(buffer: &[u8]) -> Result<(), String> {
    /// The most zstd makes of the fewest bytes: a block is at most 128 KiB and
    /// at least a three-byte header. lz4 comes nowhere near.
    const BLOCK: u64 = 128 << 10;
    const BLOCK_HEADER: u64 = 3;
    /// Above this, see whether there is the memory. An allocation that fails
    /// ends the process, and this one can be asked about first.
    const WORTH_ASKING: u64 = 64 << 20;

    let Some((claimed, data)) = buffer.split_first_chunk::<8>() else {
        return Err("has a compressed buffer too short to say its size".to_owned());
    };
    // -1: stored as it is.
    let claimed = i64::from_le_bytes(*claimed);
    if claimed == -1 {
        return Ok(());
    }
    let most = (data.len() as u64 / BLOCK_HEADER + 1).saturating_mul(BLOCK);
    let size = u64::try_from(claimed).ok().filter(|size| *size <= most);
    let fits = size.is_some_and(|size| {
        size <= WORTH_ASKING
            || usize::try_from(size).is_ok_and(|n| Vec::<u8>::new().try_reserve_exact(n).is_ok())
    });
    if !fits {
        return Err(format!(
            "claims that {} compressed bytes hold {claimed}",
            data.len()
        ));
    }
    Ok(())
}
