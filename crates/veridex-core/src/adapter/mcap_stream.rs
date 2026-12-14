//! Reading an MCAP from a file a piece at a time.
//!
//! Both MCAP readers — the `mcap` adapter and the rosbag2 adapter's `.mcap` shards — used to read
//! the whole file into memory and hand the slice to `mcap::MessageStream`. That made a 1.1 GB
//! recording a 1.17 GB process, and it is the ceiling `--max-source-bytes` existed to bound. This
//! module is the same reader over a [`Read`]: the crate's `sans_io` linear reader, fed from the file
//! as it asks for bytes, with the schema/channel bookkeeping `MessageStream` does done here instead.
//! What stays resident is one record — one chunk, decompressed — rather than the recording.
//!
//! The rules are `MessageStream`'s, deliberately, so a file reads the same through either path:
//! chunk CRCs validated, a schema or channel redefined with different contents refused, a channel
//! naming an unknown schema refused, a message on an unknown channel refused, and the end magic
//! required. It does **not** set a record-length limit, exactly as `MessageStream` does not: the
//! records inside a chunk are bounded by [`super::mcap::validate_chunks`], which every caller runs
//! first, against the chunk's own declared size rather than the file's.
//!
//! Alongside messages it yields the Header, Metadata and Attachment records the adapter reports as
//! provenance, so one pass over the file replaces the two the in-memory path made.

use std::borrow::Cow;
use std::collections::{hash_map::Entry, HashMap};
use std::io::Read;
use std::sync::Arc;

use mcap::records::{self, Record};
use mcap::sans_io::{LinearReadEvent, LinearReader, LinearReaderOptions};
use mcap::{Channel, McapError, Message, Schema};

/// One thing the file said that a reader of it cares about.
pub(super) enum McapItem {
    /// A message, with its channel (and that channel's schema) resolved.
    Message(Message<'static>),
    /// The file's Header record: the profile and the library that wrote it.
    Header(records::Header),
    /// A producer-written Metadata record.
    Metadata(records::Metadata),
    /// An Attachment's name and media type. Its bytes are never kept.
    Attachment { name: String, media_type: String },
}

/// Why the read stopped.
#[derive(Debug)]
pub(super) enum McapReadError {
    /// The file could not be read.
    Io(std::io::Error),
    /// The file is not a well-formed MCAP; the message is the `mcap` crate's own.
    Mcap(McapError),
}

impl std::fmt::Display for McapReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            McapReadError::Io(e) => write!(f, "{e}"),
            McapReadError::Mcap(e) => write!(f, "{e}"),
        }
    }
}

/// [`mcap::MessageStream`], over a [`Read`] rather than a slice.
pub(super) struct McapFileReader<R> {
    source: R,
    reader: LinearReader,
    schemas: HashMap<u16, Arc<Schema<'static>>>,
    channels: HashMap<u16, Arc<Channel<'static>>>,
    done: bool,
}

impl<R: Read> McapFileReader<R> {
    pub(super) fn new(source: R) -> Self {
        McapFileReader {
            source,
            // `MessageStream`'s options: chunks flattened into their records, CRCs checked.
            reader: LinearReader::new_with_options(
                LinearReaderOptions::default().with_validate_chunk_crcs(true),
            ),
            schemas: HashMap::new(),
            channels: HashMap::new(),
            done: false,
        }
    }

    /// The next item, `None` at the end of the file. After the first error, always `None`.
    pub(super) fn next_item(&mut self) -> Result<Option<McapItem>, McapReadError> {
        if self.done {
            return Ok(None);
        }
        let next = self.advance();
        if !matches!(next, Ok(Some(_))) {
            self.done = true;
        }
        next
    }

    fn advance(&mut self) -> Result<Option<McapItem>, McapReadError> {
        loop {
            let Some(event) = self.reader.next_event() else {
                return Ok(None);
            };
            let record = match event.map_err(McapReadError::Mcap)? {
                LinearReadEvent::ReadRequest(need) => {
                    let buf = self.reader.insert(need);
                    let read = loop {
                        match self.source.read(buf) {
                            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                            other => break other,
                        }
                    }
                    .map_err(McapReadError::Io)?;
                    self.reader.notify_read(read);
                    continue;
                }
                LinearReadEvent::Record { opcode, data } => mcap::parse_record(opcode, data)
                    .map_err(McapReadError::Mcap)?
                    .into_owned(),
            };
            match record {
                Record::Schema { header, data } => {
                    self.add_schema(header, Cow::Owned(data.into_owned()))
                        .map_err(McapReadError::Mcap)?;
                }
                Record::Channel(chan) => {
                    self.add_channel(chan).map_err(McapReadError::Mcap)?;
                }
                Record::Message { header, data } => {
                    let Some(channel) = self.channels.get(&header.channel_id).cloned() else {
                        return Err(McapReadError::Mcap(McapError::UnknownChannel(
                            header.sequence,
                            header.channel_id,
                        )));
                    };
                    return Ok(Some(McapItem::Message(Message {
                        channel,
                        sequence: header.sequence,
                        log_time: header.log_time,
                        publish_time: header.publish_time,
                        data: Cow::Owned(data.into_owned()),
                    })));
                }
                Record::Header(header) => return Ok(Some(McapItem::Header(header))),
                Record::Metadata(metadata) => return Ok(Some(McapItem::Metadata(metadata))),
                Record::Attachment { header, .. } => {
                    return Ok(Some(McapItem::Attachment {
                        name: header.name,
                        media_type: header.media_type,
                    }))
                }
                _ => {}
            }
        }
    }

    /// `MessageStream`'s rule: schema id 0 is reserved, and a redefinition must match exactly.
    fn add_schema(
        &mut self,
        header: records::SchemaHeader,
        data: Cow<'static, [u8]>,
    ) -> Result<(), McapError> {
        if header.id == 0 {
            return Err(McapError::InvalidSchemaId);
        }
        match self.schemas.entry(header.id) {
            Entry::Occupied(entry) => {
                let schema = entry.get();
                if schema.name == header.name
                    && schema.encoding == header.encoding
                    && schema.data == data
                {
                    Ok(())
                } else {
                    Err(McapError::ConflictingSchemas(header.name))
                }
            }
            Entry::Vacant(entry) => {
                entry.insert(Arc::new(Schema {
                    id: header.id,
                    name: header.name,
                    encoding: header.encoding,
                    data,
                }));
                Ok(())
            }
        }
    }

    /// `MessageStream`'s rule: a channel names a schema already read (or 0 for none), and a
    /// redefinition must match exactly.
    fn add_channel(&mut self, chan: records::Channel) -> Result<(), McapError> {
        let schema = if chan.schema_id == 0 {
            None
        } else {
            match self.schemas.get(&chan.schema_id) {
                Some(s) => Some(s.clone()),
                None => return Err(McapError::UnknownSchema(chan.topic, chan.schema_id)),
            }
        };
        match self.channels.entry(chan.id) {
            Entry::Occupied(entry) => {
                let channel = entry.get();
                if channel.topic == chan.topic
                    && channel.schema.as_ref().map(|s| s.id).unwrap_or(0) == chan.schema_id
                    && channel.message_encoding == chan.message_encoding
                    && channel.metadata == chan.metadata
                {
                    Ok(())
                } else {
                    Err(McapError::ConflictingChannels(chan.topic))
                }
            }
            Entry::Vacant(entry) => {
                entry.insert(Arc::new(Channel {
                    id: chan.id,
                    topic: chan.topic,
                    schema,
                    message_encoding: chan.message_encoding,
                    metadata: chan.metadata,
                }));
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A reader that hands over one byte per call — the worst case for a reader that asks for more.
    struct Trickle<'a>(&'a [u8]);
    impl Read for Trickle<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let Some((first, rest)) = self.0.split_first() else {
                return Ok(0);
            };
            let Some(slot) = buf.first_mut() else {
                return Ok(0);
            };
            *slot = *first;
            self.0 = rest;
            Ok(1)
        }
    }

    type Seen = (String, Option<String>, u32, u64, u64, Vec<u8>);

    fn through_message_stream(bytes: &[u8]) -> Vec<Seen> {
        mcap::MessageStream::new(bytes)
            .expect("stream")
            .map(|m| {
                let m = m.expect("message");
                (
                    m.channel.topic.clone(),
                    m.channel.schema.as_ref().map(|s| s.name.clone()),
                    m.sequence,
                    m.log_time,
                    m.publish_time,
                    m.data.into_owned(),
                )
            })
            .collect()
    }

    fn through_file_reader(source: impl Read) -> (Vec<Seen>, usize) {
        let mut reader = McapFileReader::new(source);
        let (mut seen, mut other) = (Vec::new(), 0);
        while let Some(item) = reader.next_item().expect("item") {
            match item {
                McapItem::Message(m) => seen.push((
                    m.channel.topic.clone(),
                    m.channel.schema.as_ref().map(|s| s.name.clone()),
                    m.sequence,
                    m.log_time,
                    m.publish_time,
                    m.data.into_owned(),
                )),
                _ => other += 1,
            }
        }
        (seen, other)
    }

    #[test]
    fn every_demo_recording_reads_message_for_message_as_the_in_memory_stream_does() {
        let dir = tempfile::tempdir().expect("tempdir");
        for variant in veridex_demo::mcap::VARIANTS {
            let path = dir.path().join(format!("{variant}.mcap"));
            veridex_demo::mcap::write(&path, variant).expect("write");
            let bytes = std::fs::read(&path).expect("read");
            let expected = through_message_stream(&bytes);
            assert!(
                !expected.is_empty(),
                "{variant}: the fixture holds messages"
            );

            let (whole, records) = through_file_reader(std::io::Cursor::new(&bytes));
            assert_eq!(whole, expected, "{variant}: read in large pieces");
            // Every demo recording carries a Header record, and its producer metadata.
            assert!(
                records >= 2,
                "{variant}: header and metadata reached the caller"
            );

            let (trickled, _) = through_file_reader(Trickle(&bytes));
            assert_eq!(trickled, expected, "{variant}: read a byte at a time");
        }
    }

    #[test]
    fn a_message_on_a_channel_never_declared_is_refused_as_the_in_memory_stream_refuses_it() {
        // A Message record naming channel 7 with no Channel record before it.
        // Unchunked, so the Message record sits in the file as written rather than compressed.
        let mut w = mcap::WriteOptions::new()
            .use_chunks(false)
            .create(std::io::Cursor::new(Vec::new()))
            .expect("writer");
        let schema = w
            .add_schema("std_msgs/msg/Empty", "ros2msg", b"")
            .expect("schema");
        let channel = w
            .add_channel(schema, "/t", "cdr", &Default::default())
            .expect("channel");
        w.write_to_known_channel(
            &mcap::records::MessageHeader {
                channel_id: channel,
                sequence: 0,
                log_time: 1,
                publish_time: 1,
            },
            b"x",
        )
        .expect("message");
        w.finish().expect("finish");
        let mut bytes = w.into_inner().into_inner();
        // The Message record: opcode 0x05, then a u64 length of 2 + 4 + 8 + 8 + 1 = 23 bytes, then
        // the u16 channel id. Renumbered to a channel no record declared.
        let mut frame = vec![0x05u8];
        frame.extend_from_slice(&23u64.to_le_bytes());
        let at = bytes
            .windows(frame.len())
            .position(|p| p == frame.as_slice())
            .expect("the message record");
        bytes[at + 9..at + 11].copy_from_slice(&7u16.to_le_bytes());
        let in_memory = mcap::MessageStream::new(&bytes)
            .expect("stream")
            .find_map(|m| m.err())
            .map(|e| e.to_string());
        let mut reader = McapFileReader::new(std::io::Cursor::new(&bytes));
        let streamed = loop {
            match reader.next_item() {
                Ok(Some(_)) => continue,
                Ok(None) => break None,
                Err(e) => break Some(e.to_string()),
            }
        };
        let in_memory_error = in_memory.clone().expect("the in-memory stream refuses it");
        assert!(
            in_memory_error.to_lowercase().contains("channel"),
            "{in_memory_error}"
        );
        assert_eq!(streamed, in_memory);
    }

    /// Corrupt a demo recording at random — flipped bytes, truncations — and the streamed reader
    /// must agree with the in-memory one on every input: the same messages up to the same point, and
    /// an error exactly where it errs. Deterministic (a fixed xorshift seed), so a failure reproduces.
    #[test]
    fn a_corrupted_recording_reads_the_same_streamed_as_in_memory() {
        fn in_memory(bytes: &[u8]) -> (Vec<Seen>, bool) {
            let Ok(stream) = mcap::MessageStream::new(bytes) else {
                return (Vec::new(), true);
            };
            let mut seen = Vec::new();
            for m in stream {
                match m {
                    Ok(m) => seen.push((
                        m.channel.topic.clone(),
                        m.channel.schema.as_ref().map(|s| s.name.clone()),
                        m.sequence,
                        m.log_time,
                        m.publish_time,
                        m.data.into_owned(),
                    )),
                    Err(_) => return (seen, true),
                }
            }
            (seen, false)
        }
        fn streamed(bytes: &[u8]) -> (Vec<Seen>, bool) {
            let mut reader = McapFileReader::new(std::io::Cursor::new(bytes));
            let mut seen = Vec::new();
            loop {
                match reader.next_item() {
                    Ok(Some(McapItem::Message(m))) => seen.push((
                        m.channel.topic.clone(),
                        m.channel.schema.as_ref().map(|s| s.name.clone()),
                        m.sequence,
                        m.log_time,
                        m.publish_time,
                        m.data.into_owned(),
                    )),
                    Ok(Some(_)) => {}
                    Ok(None) => return (seen, false),
                    Err(_) => return (seen, true),
                }
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let (mut errored, mut refused) = (0, 0);
        for variant in veridex_demo::mcap::VARIANTS.iter().take(4) {
            let path = dir.path().join(format!("{variant}.mcap"));
            veridex_demo::mcap::write(&path, variant).expect("write");
            let clean = std::fs::read(&path).expect("read");
            for case in 0..150 {
                let mut bytes = clean.clone();
                if case % 3 == 0 {
                    bytes.truncate((next() % bytes.len() as u64) as usize);
                } else {
                    for _ in 0..=(next() % 4) {
                        let at = (next() % bytes.len() as u64) as usize;
                        bytes[at] ^= 1 << (next() % 8);
                    }
                }
                // What every ingest runs first: a chunk declaring an absurd expansion is refused
                // here, before either reader is pointed at it (the `mcap` crate reserves a chunk's
                // declared size up front, so it would abort the process on one).
                let mut budget = crate::adapter::DecompressionBudget::new(
                    &crate::adapter::IngestOptions::default(),
                    bytes.len() as u64,
                );
                if super::super::mcap::validate_chunks(
                    std::io::Cursor::new(&bytes),
                    bytes.len() as u64,
                    "mcap",
                    &mut budget,
                )
                .is_err()
                {
                    refused += 1;
                    continue;
                }
                let expected = in_memory(&bytes);
                errored += usize::from(expected.1);
                assert_eq!(streamed(&bytes), expected, "{variant} case {case}");
            }
        }
        assert!(
            errored > 50,
            "the corruptions reached the parser: {errored} errored, {refused} refused by the walk first"
        );
    }
}
