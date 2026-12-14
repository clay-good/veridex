//! CAN + DBC adapter: decode raw CAN-bus frames into named signal streams using a DBC database.
//!
//! A CAN log on its own is opaque bytes; the DBC is the signal database that gives those bytes
//! meaning. This adapter ingests a **directory** holding exactly one `.dbc` and one or more CAN
//! logs — candump ASCII (`.log` / `.asc`) or Vector BLF (`.blf`, the binary format CANoe and every
//! Vector interface write) — decodes each frame's signals per the DBC, and emits
//! one CDM [`Stream`] per signal (`Modality::CanSignal`). Which reader a log gets is decided by its
//! first bytes rather than its name, so a BLF saved as `.log` is still read as a BLF.
//!
//! The fidelity signal the ingestion spec asks for is
//! surfaced: **DBC-coverage gaps** — CAN ids seen in the log with no DBC definition, and log lines
//! that are not candump frames — reported in [`IngestReport::unread_sources`], because both are
//! traffic that was on the bus and went into no stream. That is a hole in the run's *coverage*, not
//! a field the CDM has no shape for, so it raises `COVERAGE.SOURCE_UNREAD` in the verdict rather
//! than a note only `inspect` prints: a log whose ids are mostly absent from the DBC otherwise reads
//! as a clean, certifiable pass over the fraction that was decoded.
//!
//! Provenance comes from the database itself: each `BO_` line names the ECU that puts that message
//! on the bus, and the transmitters of the messages the log *actually carried* become
//! `provenance.sensor` — `known`, extracted rather than asserted. A node the database declares but
//! whose traffic never appears is not claimed, and the `Vector__XXX` placeholder names nothing.
//!
//! Scope: both DBC byte orders are decoded — little-endian (Intel, `@1`) and big-endian (Motorola,
//! `@0`) — with factor/offset applied and signed signals sign-extended. Decoded values are
//! fingerprinted into `frame.value_ref.content_hash`, so the CDM hash is sensitive to actual signal
//! content.

use std::collections::BTreeMap;
use std::path::Path;

mod blf;
mod trc;

use sha2::{Digest, Sha256};

use crate::cdm::{
    ClockKind, Dataset, DeclaredRange, Episode, Frame, Modality, Provenance, ProvenanceClass,
    ProvenanceElement, ProvenanceScope, Stream, ValueRef,
};

/// How many transmitting nodes are named individually in `provenance.sensor`.
///
/// A `.dbc` is untrusted input and may define any number of messages, each with its own transmitter,
/// so the element list is bounded rather than being decided by the file. Past this the remainder is
/// counted, and the trim is disclosed: a cap that fires in silence is a report that looks complete
/// over less than it covers.
const MAX_NAMED_TRANSMITTERS: usize = 32;

/// How many undefined CAN ids are named individually in the coverage disclosure.
///
/// Every unread source is named in the `COVERAGE.SOURCE_UNREAD` message, and a bus can carry
/// hundreds of ids a partial DBC does not define. Past this many, the remainder is counted instead
/// of listed — the frames are still disclosed, in a sentence a person can read.
const MAX_NAMED_UNKNOWN_IDS: usize = 8;

/// The most short-framed signals named individually in the coverage disclosure, for the reason
/// [`MAX_NAMED_UNKNOWN_IDS`] caps its own list: a database applied to the wrong bus can strand
/// dozens of signals at once, and a finding that names every one of them is not read.
const MAX_NAMED_SHORT_SIGNALS: usize = 8;

use super::{
    Adapter, Coverage, Detection, IngestError, IngestOptions, IngestReport, Ingested, Source,
    UnmappedField,
};

const CLOCK_ID: &str = "can";

/// Adapter for a CAN+DBC dataset directory.
pub struct CanDbcAdapter;

/// One decoded signal definition from the DBC.
#[derive(Debug, Clone)]
struct DbcSignal {
    name: String,
    start_bit: u32,
    length: u32,
    little_endian: bool,
    signed: bool,
    factor: f64,
    offset: f64,
    /// The signal's role in a multiplexed message, from the `M` / `m<N>` indicator after its name.
    mux: Mux,
    /// The `[min|max]` physical range the DBC declares for this signal, when it declares a real one.
    range: Option<(f64, f64)>,
}

/// Whether a signal is present in a given frame of a multiplexed message.
///
/// A multiplexed message reuses the same payload bytes for different signals from frame to frame,
/// and one signal — the multiplexor, marked `M` — says which set the current frame carries. The
/// indicator was not parsed at all: it stayed glued onto the signal's name (`"ValueB m1"`) and every
/// multiplexed signal was decoded from *every* frame of its id. So a frame whose selector said `m0`
/// still produced a `ValueB` sample, reading `m0`'s bytes through `m1`'s layout — a plausible number
/// that was never on the bus, given a CDM stream of its own, fingerprinted into the content hash,
/// and graded by every temporal and statistical check. Multiplexing is common in production DBCs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Mux {
    /// An ordinary signal, present in every frame.
    #[default]
    Plain,
    /// The multiplexor itself (`M`): present in every frame, and it selects the rest.
    Selector,
    /// Present only when the multiplexor decodes to this value (`m<N>`).
    On(u64),
}

/// One CAN message definition (id → its signals).
#[derive(Debug, Clone, Default)]
struct DbcMessage {
    name: String,
    /// The cycle time the database specifies for this message, in milliseconds, from a
    /// `BA_ "GenMsgCycleTime" BO_ <id> <ms>;` attribute.
    ///
    /// A DBC is a *claim* about the bus, and this is the one timing claim it makes: how often an ECU
    /// is specified to send a message. It is the declared rate every other format states in its
    /// manifest — so with it read, `TEMPORAL.RATE` and `TEMPORAL.GAP` can say that a message
    /// specified at 100 ms is arriving every 500 ms, which is a real bus fault (a node that stopped
    /// transmitting on schedule, a gateway dropping frames) and was previously invisible: the log
    /// was graded only against itself.
    cycle_time_ms: Option<f64>,
    /// The `BO_` line's transmitter: the ECU that puts this message on the bus. `None` when the
    /// database omits it or writes the `Vector__XXX` placeholder, which names no node.
    transmitter: Option<String>,
    signals: Vec<DbcSignal>,
}

/// The DBC placeholder for "no node specified". Recording it as provenance would be a value that is
/// present in form and empty in substance — the exact shape `ProvenanceElement::has_real_value`
/// exists to keep out of a coverage score.
const DBC_NO_NODE: &str = "Vector__XXX";

/// Parse the subset of DBC we need: `BO_` message headers and their `SG_` signal lines.
fn parse_dbc(text: &str) -> BTreeMap<u32, DbcMessage> {
    let mut messages: BTreeMap<u32, DbcMessage> = BTreeMap::new();
    let mut current: Option<u32> = None;
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("BO_ ") {
            // BO_ <id> <Name>: <dlc> <transmitter>
            let mut it = rest.split_whitespace();
            let id = it.next().and_then(|s| s.parse::<u32>().ok());
            let name = it.next().unwrap_or("").trim_end_matches(':').to_string();
            // `<dlc>` then `<transmitter>`.
            let transmitter = it
                .nth(1)
                .map(str::to_string)
                .filter(|t| t != DBC_NO_NODE && !t.is_empty());
            if let Some(id) = id {
                // Mask off the extended-frame flag bit if present (bit 31).
                let id = id & 0x1FFF_FFFF;
                messages.entry(id).or_insert_with(|| DbcMessage {
                    name,
                    transmitter,
                    cycle_time_ms: None,
                    signals: Vec::new(),
                });
                current = Some(id);
            } else {
                current = None;
            }
        } else if let Some(rest) = line.strip_prefix("SG_ ") {
            if let (Some(id), Some(sig)) = (current, parse_sg(rest)) {
                if let Some(m) = messages.get_mut(&id) {
                    m.signals.push(sig);
                }
            }
        } else if let Some(rest) = line.strip_prefix("BA_ ") {
            // `BA_ "GenMsgCycleTime" BO_ <id> <value>;` — the attribute block sits after every
            // message, so this is matched independently of `current` rather than inside a block.
            // Only the cycle time is read: the rest of a DBC's attribute space is free-form and
            // nothing in the CDM has a shape for it.
            if let Some((id, ms)) = parse_cycle_time(rest) {
                if let Some(m) = messages.get_mut(&id) {
                    m.cycle_time_ms = Some(ms);
                }
            }
        } else if line.is_empty() {
            // A blank line ends a message block in some DBCs; keep `current` for tolerant parsing.
        }
    }
    messages
}

/// Parse a `BA_ "GenMsgCycleTime" BO_ <id> <value>;` body, returning the message id and the cycle
/// time in milliseconds.
///
/// Returns `None` for any other attribute, and for a value that is not a usable cycle time: zero,
/// negative or non-finite. A rate derived from such a value would be a fabrication, and the one the
/// database *meant* cannot be recovered from it — `temporal.rate-validity` reports a bad declared
/// rate where a manifest states one, and a DBC attribute this parser cannot read is not a statement
/// about the bus at all.
fn parse_cycle_time(rest: &str) -> Option<(u32, f64)> {
    let rest = rest.trim();
    let after_name = rest.strip_prefix("\"GenMsgCycleTime\"")?.trim();
    let mut it = after_name.split_whitespace();
    if it.next()? != "BO_" {
        return None;
    }
    let id: u32 = it.next()?.parse().ok()?;
    let value: f64 = it.next()?.trim_end_matches(';').parse().ok()?;
    if !value.is_finite() || value <= 0.0 {
        return None;
    }
    Some((id & 0x1FFF_FFFF, value))
}

/// Parse a `SG_` body: `<Name> : <start>|<len>@<order><sign> (<factor>,<offset>) [min|max] "unit" recv`.
fn parse_sg(rest: &str) -> Option<DbcSignal> {
    let (name, after) = rest.split_once(':')?;
    // `<Name>` may be followed by a multiplexer indicator: `M` for the multiplexor, `m<N>` for a
    // signal carried only when the multiplexor reads `N`.
    let mut name_parts = name.split_whitespace();
    let name = name_parts.next()?.to_string();
    let mux = match name_parts.next() {
        None => Mux::Plain,
        Some("M") => Mux::Selector,
        // An indicator this parser does not understand is not treated as "present always" -- that
        // is the assumption that fabricated values. Refuse the signal so it is absent from the CDM
        // rather than wrong in it.
        Some(tag) => Mux::On(tag.strip_prefix('m').and_then(|n| n.parse::<u64>().ok())?),
    };
    let after = after.trim();
    // `<start>|<len>@<order><sign>` then a space then `(factor,offset)`.
    let mut parts = after.split_whitespace();
    let layout = parts.next()?; // start|len@order sign
    let scaling = parts.next()?; // (factor,offset)

    let (start, rest2) = layout.split_once('|')?;
    let (len, order_sign) = rest2.split_once('@')?;
    let start_bit: u32 = start.trim().parse().ok()?;
    let length: u32 = len.trim().parse().ok()?;
    let mut oc = order_sign.chars();
    let order = oc.next()?; // '1' little-endian (Intel), '0' big-endian (Motorola)
    let sign = oc.next()?; // '+' unsigned, '-' signed
    let little_endian = order == '1';
    let signed = sign == '-';

    let scaling = scaling.trim_start_matches('(').trim_end_matches(')');
    let (factor, offset) = scaling.split_once(',')?;
    let factor: f64 = factor.trim().parse().ok()?;
    let offset: f64 = offset.trim().parse().ok()?;

    // `[min|max]`: the physical range the bus designer specified for this signal. Read, not
    // enforced — a value outside it is a finding for a check to make, over values the check can see,
    // not a reason for this parser to drop the sample. A malformed or absent bracket leaves the
    // range unknown rather than guessed: `[0|0]` is what a DBC writes for "no range stated", and
    // treating that as a real bound would report every non-zero sample as out of range.
    let range = parts
        .next()
        .and_then(|r| {
            let inner = r.strip_prefix('[')?.strip_suffix(']')?;
            let (lo, hi) = inner.split_once('|')?;
            Some((
                lo.trim().parse::<f64>().ok()?,
                hi.trim().parse::<f64>().ok()?,
            ))
        })
        .filter(|(lo, hi)| lo.is_finite() && hi.is_finite() && hi > lo);

    Some(DbcSignal {
        name,
        start_bit,
        length,
        little_endian,
        signed,
        factor,
        offset,
        mux,
        range,
    })
}

/// One raw CAN frame from the log.
struct CanFrame {
    ts_ns: i64,
    /// The interface the frame was captured on (`can0`, `vcan1`). A vehicle has several CAN buses
    /// and `candump -l can0 can1` writes them to one file, so this is what says which bus a frame
    /// was on — and a CAN id means a different message on a different bus.
    iface: String,
    id: u32,
    data: Vec<u8>,
}

/// Parse a candump ASCII line: `(<seconds>) <iface> <hexid>#<hexdata>`, or its CAN-FD form
/// `<hexid>##<flags><hexdata>`. Returns `None` for a line that isn't a frame (blank, comment) so a
/// malformed log is skipped, never a panic.
///
/// The FD form differs by one character: `can-utils` writes a second `#` and then a single hex digit
/// of FD flags (bitrate switch, error-state indicator) before the payload. Those flags say how the
/// frame was *transmitted*, not what it carries, so they change nothing about the signals a DBC
/// decodes out of it — the payload is simply allowed to be longer than eight bytes.
fn parse_candump_line(line: &str) -> Option<CanFrame> {
    let line = line.trim();
    let (ts_part, rest) = line.strip_prefix('(')?.split_once(')')?;
    // Composed from the integer seconds and the fractional digits separately. Parsing the whole
    // thing as `f64` and multiplying by 1e9 needs 61 bits of mantissa at epoch scale and has 53, so
    // two lines exactly 1 us apart came out 1024 ns apart -- and `clock_kind: Measured` hands that
    // synthetic jitter to the temporal checks as though the bus had really produced it. Immaterial
    // at a 10 ms raster, material at 1 kHz.
    let ts_ns = candump_ts_ns(ts_part.trim())?;
    // `<iface> <hexid>#<hexdata>`
    let mut it = rest.split_whitespace();
    let iface = it.next()?;
    let frame = it.next()?;
    let (id_hex, after_hash) = frame.split_once('#')?;
    let id = u32::from_str_radix(id_hex.trim(), 16).ok()? & 0x1FFF_FFFF;
    // A second `#` marks CAN-FD, and the hex digit behind it is the FD flag field. Dropping the
    // digit rather than the whole line is the difference between reading an FD recording and
    // counting every one of its frames as a line that did not parse.
    let data_hex = match after_hash.strip_prefix('#') {
        Some(fd) => fd
            .get(1..)
            .filter(|_| fd.as_bytes().first().is_some_and(|b| b.is_ascii_hexdigit()))?,
        None => after_hash,
    };
    let data = parse_hex_bytes(data_hex.trim())?;
    Some(CanFrame {
        ts_ns,
        iface: iface.to_string(),
        id,
        data,
    })
}

/// A candump `<seconds>.<fraction>` timestamp in nanoseconds, composed from integer parts.
///
/// The fraction is read as nanoseconds: padded to 9 digits when shorter, truncated when longer (a
/// candump writes 6, and no CAN log carries sub-nanosecond truth).
fn candump_ts_ns(text: &str) -> Option<i64> {
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.trim_start_matches('+')),
    };
    let (secs_text, frac_text) = digits.split_once('.').unwrap_or((digits, ""));
    if secs_text.is_empty() || !secs_text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if !frac_text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let secs: i64 = secs_text.parse().ok()?;
    let mut frac_ns: i64 = 0;
    for i in 0..9 {
        let digit = frac_text
            .as_bytes()
            .get(i)
            .map_or(0, |b| i64::from(b - b'0'));
        frac_ns = frac_ns * 10 + digit;
    }
    let ns = secs.checked_mul(1_000_000_000)?.checked_add(frac_ns)?;
    Some(if negative { -ns } else { ns })
}

/// Parse an even-length hex string into bytes.
///
/// Bounded at the largest payload a CAN frame carries — eight bytes on a classic bus, sixty-four on
/// CAN-FD — so a line of arbitrary length is refused rather than read as a frame. The bound is on
/// the *format*, not on this reader's convenience: a longer field is not a CAN payload at all.
fn parse_hex_bytes(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 || s.len() > 128 {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    let bytes = s.as_bytes();
    for pair in bytes.chunks(2) {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        out.push((hi * 16 + lo) as u8);
    }
    Some(out)
}

/// Decode a signal's physical value from a frame's data bytes, or `None` when the signal's shape is
/// unusable (zero-length, wider than 64 bits) or the frame is too short to hold its bits.
fn decode_signal(sig: &DbcSignal, data: &[u8]) -> Option<f64> {
    // Reject a zero-length or over-wide signal up front. This guards every shift below: a shift by
    // >= 64 panics in debug and silently mis-computes in release.
    if sig.length == 0 || sig.length > 64 {
        return None;
    }
    let bits = if sig.little_endian {
        raw_bits_le(sig.start_bit, sig.length, data)?
    } else {
        raw_bits_be(sig.start_bit, sig.length, data)?
    };
    let value: f64 = if !sig.signed {
        // Unsigned: direct u64 -> f64 (correct across the full 64-bit range).
        bits as f64
    } else if sig.length < 64 && (bits >> (sig.length - 1)) & 1 == 1 {
        // Signed with the top bit set: sign-extend into a negative value. Computed in `i128`: at
        // `length == 63`, `1i64 << 63` is `i64::MIN`, so the subtraction overflowed and aborted the
        // process in a debug or CI build. A DBC is untrusted input and may declare any width.
        ((bits as i128) - (1i128 << sig.length)) as f64
    } else {
        // Non-negative, or a full 64-bit signal already in two's-complement form.
        bits as i64 as f64
    };
    Some(value * sig.factor + sig.offset)
}

/// Raw bits of a little-endian (Intel) signal: `start_bit` is the signal's least-significant bit in
/// the sawtooth numbering (bit `n` = byte `n / 8`, bit `n % 8` counted from that byte's LSB), and the
/// signal runs upward from there. Any start bit the frame actually reaches, not only the first
/// sixty-four.
fn raw_bits_le(start_bit: u32, length: u32, data: &[u8]) -> Option<u64> {
    let end_bit = start_bit.checked_add(length)?;
    if end_bit as usize > data.len() * 8 {
        return None;
    }
    // Assembled from the byte the signal *starts* in, not from the front of the frame. Reading the
    // first eight bytes and shifting by the whole start bit is the same answer for a classic CAN
    // frame and no answer at all beyond one: every signal a CAN-FD database places past bit 63 —
    // which is the entire reason the bus carries 64 bytes — decoded to nothing, and a signal that
    // decodes from no frame has no stream, so nothing in the verdict said it was missing.
    let first_byte = (start_bit / 8) as usize;
    let shift = start_bit % 8;
    // Nine bytes hold any 64-bit signal at any bit offset (7 + 64 = 71 bits), which is why the
    // accumulator is 128-bit: a 64-bit one would drop the top of a signal that straddles a byte.
    let mut raw: u128 = 0;
    for (i, &b) in data.get(first_byte..)?.iter().take(9).enumerate() {
        raw |= (b as u128) << (i * 8);
    }
    let mask: u128 = if length == 64 {
        u64::MAX as u128
    } else {
        (1u128 << length) - 1
    };
    Some(((raw >> shift) & mask) as u64)
}

/// Raw bits of a big-endian (Motorola) signal. `start_bit` names the signal's *most*-significant bit
/// in the same sawtooth numbering, and the signal walks toward less-significant bits: down within the
/// byte, then continuing at bit 7 of the *next* byte. Returns `None` if any bit falls outside `data`.
fn raw_bits_be(start_bit: u32, length: u32, data: &[u8]) -> Option<u64> {
    let mut bits: u64 = 0;
    let mut bit = start_bit;
    for _ in 0..length {
        let byte = (bit / 8) as usize;
        let bit_in_byte = bit % 8;
        let b = *data.get(byte)?;
        bits = (bits << 1) | ((b >> bit_in_byte) as u64 & 1);
        // Step to the next-less-significant bit. At a byte's LSB, wrap to the MSB of the next byte:
        // that is +15 in sawtooth numbering (byte*8 + 0 -> (byte + 1) * 8 + 7).
        bit = if bit_in_byte == 0 {
            bit.checked_add(15)?
        } else {
            bit - 1
        };
    }
    Some(bits)
}

impl Adapter for CanDbcAdapter {
    fn format_id(&self) -> &'static str {
        "candbc"
    }

    fn supported_versions(&self) -> &'static [&'static str] {
        &["dbc"]
    }

    fn detect(&self, source: &Source) -> Detection {
        let Source::Local(path) = source else {
            return Detection::No;
        };
        // A directory that holds at least one `.dbc` file.
        if path.is_dir() && dir_has_extension(path, "dbc") {
            Detection::Yes {
                version: Some("dbc".into()),
            }
        } else {
            Detection::No
        }
    }

    /// A CAN log is one recording, ingested as one episode, so there is no episode axis to sample.
    fn supports_sampling(&self) -> bool {
        false
    }

    /// A CAN dataset is a **pair**, and either half alone is a file this adapter can name but not
    /// check. Pointing at one is an ordinary first-use mistake — a log is what a recorder hands you,
    /// and the database lives somewhere else entirely — so it is answered with what the file is and
    /// what it needs beside it, rather than with "no adapter recognized the source".
    fn incomplete_hint(&self, source: &Source) -> Option<String> {
        let Source::Local(path) = source else {
            return None;
        };
        if !path.is_file() {
            return None;
        }
        let extension = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("it");
        if blf::is_blf(path) {
            return Some(format!(
                "`{name}` is a Vector BLF CAN log. A CAN log is opaque bytes without the \
                 `.dbc` that gives its frames meaning, so put the two in one directory and \
                 point Veridex at the directory."
            ));
        }
        match extension.as_deref() {
            Some("dbc") => Some(format!(
                "`{name}` is a DBC signal database. It describes a bus and records none of it, so \
                 put it in a directory beside the log(s) it describes and point Veridex at \
                 the directory."
            )),
            Some("log") | Some("asc") => Some(format!(
                "`{name}` may be a candump CAN log. A CAN log is opaque bytes without the `.dbc` \
                 that gives its frames meaning, so put the two in one directory and point \
                 Veridex at the directory."
            )),
            _ => None,
        }
    }

    fn ingest(&self, source: &Source, options: &IngestOptions) -> Result<Ingested, IngestError> {
        // A CAN log becomes one episode, so there is nothing to sample along.
        let Source::Local(dir) = source else {
            return Err(IngestError::Parse {
                format_id: "candbc",
                message: "remote CAN+DBC ingestion is not supported".into(),
            });
        };

        let Inputs {
            dbc: dbc_path,
            logs: log_paths,
            blf: blf_paths,
            undecoded: undecoded_logs,
        } = find_inputs(dir)?;
        let dbc_text =
            std::fs::read_to_string(&dbc_path).map_err(|e| IngestError::Io(e.to_string()))?;
        let messages = parse_dbc(&dbc_text);

        // Read and merge all CAN frames, sorted by timestamp. A line that will not parse is counted
        // rather than merely skipped: a log every line of which fails -- an RTR frame, a text file
        // that is not a candump at all -- used to ingest as a successful,
        // zero-finding, `Coverage::Full` dataset with an empty `unmapped`. Reading that silence as a
        // pass is the invariant this project states most often, and here the adapter, not a check,
        // is the one doing it.
        let mut frames: Vec<CanFrame> = Vec::new();
        let mut unreadable_lines = 0u64;
        let mut content_lines = 0u64;
        let mut trc_unread: Vec<UnmappedField> = Vec::new();
        for log in &log_paths {
            let text = read_text(log)?;
            // Two text formats, told apart by their content rather than their name: a PCAN-Trace
            // opens with a `;` header block and a candump line never starts with one. Handing a
            // `.trc` to the candump reader reports "none of these lines parsed" about a log that is
            // perfectly well formed — it is simply a different format.
            if trc::looks_like(&text) {
                let read = trc::read(&text, log);
                content_lines += read.content_lines;
                unreadable_lines += read.unparsed;
                frames.extend(read.frames);
                let name = log
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("trc log")
                    .to_string();
                for (reason, count) in read.skipped {
                    trc_unread.push(UnmappedField {
                        source_path: name.clone(),
                        note: format!("{count} {reason}; they contributed no frames"),
                    });
                }
                continue;
            }
            for line in text.lines() {
                // A blank line or a `#` comment is not content and is not a failure.
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                content_lines += 1;
                match parse_candump_line(line) {
                    Some(frame) => frames.push(frame),
                    None => unreadable_lines += 1,
                }
            }
        }
        // The BLF logs, read into the same frame list: a directory holding both kinds is one
        // recording, and every signal decode, statistic and range check downstream is the same.
        let mut blf_unread: Vec<UnmappedField> = Vec::new();
        let mut blf_frames = 0usize;
        for log in &blf_paths {
            let read = blf::read(log, options).map_err(|message| IngestError::Parse {
                format_id: "candbc",
                message: format!(
                    "{}: {message}",
                    log.file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("blf log")
                ),
            })?;
            blf_frames += read.frames.len();
            frames.extend(read.frames);
            blf_unread.extend(read.unread);
        }
        // A BLF that yielded no CAN traffic at all is disclosed rather than passed over. Read in
        // silence it is indistinguishable from a bus that was quiet, and a run over nothing is the
        // one result this project refuses to let look like a clean one.
        if blf_frames == 0 && !blf_paths.is_empty() {
            blf_unread.push(UnmappedField {
                source_path: format!("{} BLF log(s)", blf_paths.len()),
                note: "held no CAN message this reader could decode, so none of their traffic is \
                       in any stream"
                    .into(),
            });
        }
        if frames.is_empty() && !blf_paths.is_empty() && content_lines == 0 {
            return Err(IngestError::Parse {
                format_id: "candbc",
                message: format!(
                    "none of the {} BLF log(s) beside the .dbc hold a CAN message this reader can \
                     decode; there is no bus traffic here to check",
                    blf_paths.len()
                ),
            });
        }
        if content_lines > 0 && unreadable_lines == content_lines {
            return Err(IngestError::Parse {
                format_id: "candbc",
                message: format!(
                    "none of the {content_lines} content line(s) across {} log file(s) parsed as a \
                     candump frame (`(<seconds>) <iface> <hexid>#<hexdata>`, or its CAN-FD form \
                     `<hexid>##<flags><hexdata>`); this is not a CAN log Veridex can read -- RTR \
                     frames, which carry no payload, are not among the frames it decodes",
                    log_paths.len()
                ),
            });
        }
        frames.sort_by_key(|f| f.ts_ns);

        // One CAN frame becomes one CDM frame *per signal its message defines*, so the total is a
        // product of two file-controlled numbers. Charge the budget before decoding anything.
        let mut budget = super::FrameBudget::new(options);
        let declared: u64 = frames
            .iter()
            .map(|f| {
                messages
                    .get(&f.id)
                    .map_or(0, |m| m.signals.len().min(u32::MAX as usize) as u64)
            })
            .sum();
        budget.take("candbc", declared)?;

        // Per signal stream (keyed by "<Message>.<Signal>"), the decoded frames.
        let mut signal_frames: BTreeMap<String, Vec<Frame>> = BTreeMap::new();
        // One `uri` per CAN id, shared by every frame of the signals it carries.
        let mut can_uris: BTreeMap<u32, std::sync::Arc<str>> = BTreeMap::new();
        // …and the running statistics over the same decoded values. A CAN signal is the one payload
        // in this crate that is *decoded* rather than fingerprinted — a wheel speed is a number, not
        // an opaque blob — so the statistical family can grade it, and until it did, a log with a
        // wheel speed pinned at its rail for 70% of the recording scored `data 100` with no
        // statistical findings while the certificate listed all five statistical checks as run.
        // Accumulated in one pass, holding no values, exactly as the LeRobot and HDF5 adapters do —
        // the same accumulator, so the same signal in two formats cannot reach two verdicts.
        let mut signal_stats: BTreeMap<String, super::stats::FeatureAccum> = BTreeMap::new();
        // The range each signal's DBC line declares, carried into the CDM so a check can ask whether
        // the values agree with it. They do not when a log is decoded against the wrong database —
        // which produces plausible numbers, wrong in every stream at once, and otherwise
        // indistinguishable from a good read.
        let mut signal_ranges: BTreeMap<String, (f64, f64)> = BTreeMap::new();
        // Stream name → the rate its message is specified at, from the database cycle time.
        let mut signal_rates: BTreeMap<String, f64> = BTreeMap::new();
        let mut unknown_ids: BTreeMap<u32, u64> = BTreeMap::new();
        // Per non-multiplexed signal: how many frames of its message went past, and how many of
        // them it actually decoded from. A signal defined past the end of the frames the bus really
        // carries decodes from none of them and produces no stream at all — so the DBC promises a
        // measurement the report then never mentions, in either direction. That is the ordinary
        // shape of a database taken from the wrong vehicle variant, and it used to pass with a
        // perfect data score. Multiplexed signals are excluded: decoding from only some frames is
        // what a multiplexed signal *is*.
        let mut signal_coverage: BTreeMap<String, (u64, u64)> = BTreeMap::new();
        // The ECUs that actually put traffic on this bus — the transmitter of every message the log
        // carried, not every node the database declares. A `BU_` list is a claim about the network;
        // this is what produced the data in front of us.
        let mut transmitters: std::collections::BTreeSet<String> =
            std::collections::BTreeSet::new();
        let mut min_ts: Option<i64> = None;
        let mut max_ts: Option<i64> = None;
        // Every interface the log carries. A vehicle has several CAN buses and `candump -l can0
        // can1` writes them to one file, and the same CAN id is a different message on each. Keyed
        // on, rather than merged: two buses' frames on id 0x100 decoded into one stream blend two
        // unrelated physical quantities into one set of statistics, and neither the values nor the
        // summary of them is a measurement of anything.
        let mut interfaces: std::collections::BTreeSet<&str> = Default::default();
        for frame in &frames {
            interfaces.insert(frame.iface.as_str());
        }
        // Only when there is something to disambiguate: a single-bus log — which is nearly every
        // log — keeps the stream names it has always had, so its CDM hash is unchanged.
        let multi_bus = interfaces.len() > 1;

        for frame in &frames {
            min_ts = Some(min_ts.map_or(frame.ts_ns, |m| m.min(frame.ts_ns)));
            max_ts = Some(max_ts.map_or(frame.ts_ns, |m| m.max(frame.ts_ns)));
            let Some(message) = messages.get(&frame.id) else {
                *unknown_ids.entry(frame.id).or_insert(0) += 1;
                continue;
            };
            if let Some(node) = &message.transmitter {
                transmitters.insert(node.clone());
            }
            // Which multiplexed set this frame carries, if the message is multiplexed at all.
            let selector = message
                .signals
                .iter()
                .find(|s| s.mux == Mux::Selector)
                .and_then(|s| decode_signal(s, &frame.data))
                .filter(|v| v.is_finite() && *v >= 0.0)
                .map(|v| v as u64);
            for sig in &message.signals {
                // A multiplexed signal is only in this frame when the multiplexor says so. Without
                // the selector -- an undecodable or absent multiplexor -- nothing is known about
                // which set is present, so no multiplexed signal is decoded: an absent sample is a
                // gap the temporal checks can see, where a fabricated one is not.
                if let Mux::On(n) = sig.mux {
                    if selector != Some(n) {
                        continue;
                    }
                }
                let stream_name = if multi_bus {
                    format!("{}:{}.{}", frame.iface, message.name, sig.name)
                } else {
                    format!("{}.{}", message.name, sig.name)
                };
                let decoded = decode_signal(sig, &frame.data);
                if !matches!(sig.mux, Mux::On(_)) {
                    let seen = signal_coverage.entry(stream_name.clone()).or_insert((0, 0));
                    seen.0 += 1;
                    if decoded.is_some() {
                        seen.1 += 1;
                    }
                }
                let Some(value) = decoded else {
                    continue; // frame too short for this signal — skip this sample
                };
                // Fingerprint the decoded value so the CDM hash reflects signal content.
                let content_hash =
                    Sha256::digest(crate::canonical::canon_f64_bits(value).to_le_bytes()).into();
                signal_stats
                    .entry(stream_name.clone())
                    .or_default()
                    .push_cell(&[Some(value)]);
                if let Some(range) = sig.range {
                    signal_ranges.insert(stream_name.clone(), range);
                }
                // The database's own timing claim about the message this signal rides on, as a
                // rate. Every other format states one in its manifest; a DBC states it here, and
                // reading it is what lets the rate and gap rules compare a bus against its
                // specification rather than only against itself.
                if let Some(ms) = message.cycle_time_ms {
                    signal_rates.insert(stream_name.clone(), 1_000.0 / ms);
                }
                signal_frames.entry(stream_name).or_default().push(Frame {
                    ts: frame.ts_ns,
                    value_ref: ValueRef {
                        uri: can_uris
                            .entry(frame.id)
                            .or_insert_with(|| format!("can:0x{:x}", frame.id).into())
                            .clone(),
                        byte_offset: None,
                        byte_len: None,
                        content_hash: Some(content_hash),
                    },
                });
            }
        }

        let streams: Vec<Stream> = signal_frames
            .into_iter()
            .map(|(name, frames)| {
                let accum = signal_stats.remove(&name).unwrap_or_default();
                let declared_range = signal_ranges.get(&name).map(|(min, max)| DeclaredRange {
                    min: *min,
                    max: *max,
                });
                let declared_rate_hz = signal_rates.get(&name).copied();
                Stream {
                    name,
                    modality: Modality::CanSignal,
                    declared_rate_hz,
                    declared_range,
                    clock_id: CLOCK_ID.to_string(),
                    // Real recorded timestamps: every temporal check applies.
                    clock_kind: ClockKind::Measured,
                    dtype: Some("float64".into()),
                    shape: None,
                    dim_names: None,
                    frames,
                    // A DBC declares a signal's range but stores no summary statistics, so there is
                    // nothing to compare against — only what was recomputed from the decoded values.
                    stats: None,
                    dim_stats: None,
                    observed_stats: accum.stats(),
                    observed_saturation: accum.saturation(),
                    // The values were read, so `Some(0)` means every one was finite — which is what
                    // tells a clean signal from one nobody measured. A conversion with a huge factor can
                    // overflow to infinity, so this is not vacuous.
                    observed_non_finite: Some(accum.non_finite()),
                    // One signal is one scalar; there are no dimensions to break out.
                    observed_dim_stats: None,
                    latched: None,
                    point_fields: None,
                    observed_diagnostics: None,
                    observed_point_counts: None,
                    observed_image_dims: None,
                    observed_body_decodes: None,
                    observed_byte_order: None,
                    observed_header_stamps: None,
                    observed_sequence: None,
                    observed_fix_availability: None,
                    observed_gnss_travel: None,
                    observed_imu_rotation: None,
                    // A CAN log has no coordinate frame; signals are scalars, not spatial observations.
                    media: None,
                    frame_id: None,
                }
            })
            .collect();

        let dataset = Dataset {
            id: crate::adapter::dataset_id_from_path(dir, "candbc"),
            metadata: {
                let mut m = vec![("source_format".into(), "candbc".into())];
                if !transmitters.is_empty() {
                    m.push((
                        "dbc_transmitters".into(),
                        transmitters.iter().cloned().collect::<Vec<_>>().join(", "),
                    ));
                }
                m
            },
            // Until this existed a CAN+DBC dataset carried *no* provenance record at all — not even
            // the `source_format` element every other adapter emits — so it scored 0/6 while its own
            // database named the ECUs that produced the traffic.
            provenance: vec![Provenance {
                scope: ProvenanceScope::Dataset,
                elements: {
                    let mut elements = vec![ProvenanceElement {
                        key: "source_format".into(),
                        value: Some("candbc".into()),
                        class: ProvenanceClass::Known,
                    }];
                    // One element per node, not one joined string: a bus with three ECUs on it has
                    // three sensors, and a lineage document naming a single agent called "A, B, C"
                    // names an agent nobody has.
                    for node in transmitters.iter().take(MAX_NAMED_TRANSMITTERS) {
                        elements.push(ProvenanceElement {
                            key: "sensor".into(),
                            value: Some(node.clone()),
                            class: ProvenanceClass::Known,
                        });
                    }
                    elements
                },
            }],
            episodes: vec![Episode {
                index: 0,
                start_ts: min_ts,
                end_ts: max_ts,
                streams,
                task: None,
                labels: vec![],
                ego_poses: None,
                ego_frame: None,
                declared_frame_count: None,
            }],
            calibration: None,
        };

        // One database, more than one bus — a **fidelity** note, not a coverage hole. Every frame
        // was read; what the CDM cannot represent is *which* bus the database describes, because
        // neither the log nor the DBC says. A DBC describes a network and a CAN id means a
        // different message on a different one, so signals decoded from a bus this database does
        // not describe are plausible numbers rather than measurements. The buses are kept in
        // separate streams (`<interface>:<Message>.<Signal>`) so they are not blended; that is the
        // fix, and this is the caveat that remains after it.
        //
        // Deliberately not an unread source: that vector means "there is data here and I did not
        // look at it", and `COVERAGE.SOURCE_UNREAD` says every result "speaks for the part that
        // was" read. Nothing here went unread, and filing it there made the report claim a hole
        // that does not exist beside a remedy about re-exporting missing files.
        let mut unmapped: Vec<UnmappedField> = Vec::new();
        if multi_bus {
            let named: Vec<&str> = interfaces.iter().copied().collect();
            unmapped.push(UnmappedField {
                source_path: named.join(", "),
                note: format!(
                    "the log carries frames from {} interfaces and one DBC was applied to all of \
                     them; which bus the database describes is not something the log or the \
                     database says, so signals decoded from a bus it does not describe are \
                     plausible numbers rather than measurements. Streams are named \
                     `<interface>:<Message>.<Signal>` so the buses are not blended",
                    named.len()
                ),
            });
        }
        if transmitters.len() > MAX_NAMED_TRANSMITTERS {
            unmapped.push(UnmappedField {
                source_path: "DBC BO_ transmitters".into(),
                note: format!(
                    "{MAX_NAMED_TRANSMITTERS} of {} transmitting nodes are named in provenance; \
                     the rest are counted in `dbc_transmitters` rather than recorded as elements",
                    transmitters.len()
                ),
            });
        }
        // Fidelity: DBC-coverage gaps (CAN ids in the log with no DBC message definition). Those
        // frames carried payload down the bus and went into no stream, so they are unread data —
        // the busiest ids named first, because which traffic is missing is the useful half.
        let mut by_traffic: Vec<(u32, u64)> = unknown_ids.iter().map(|(id, n)| (*id, *n)).collect();
        by_traffic.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        let mut unread_sources: Vec<UnmappedField> = by_traffic
            .iter()
            .take(MAX_NAMED_UNKNOWN_IDS)
            .map(|(id, count)| UnmappedField {
                source_path: format!("can id 0x{id:x}"),
                note: format!("{count} frame(s) with no DBC message definition (coverage gap)"),
            })
            .collect();
        // A bus can carry more distinct undefined ids than anyone can read in one finding, and the
        // finding names every source it is given. The rest are counted rather than listed, so the
        // disclosure stays complete without becoming unreadable.
        if by_traffic.len() > MAX_NAMED_UNKNOWN_IDS {
            let rest = &by_traffic[MAX_NAMED_UNKNOWN_IDS..];
            let frames: u64 = rest.iter().map(|(_, n)| *n).sum();
            unread_sources.push(UnmappedField {
                source_path: format!("{} further can id(s)", rest.len()),
                note: format!(
                    "{frames} more frame(s) on ids with no DBC message definition; `veridex \
                     inspect` is not a bus dump, so only the {MAX_NAMED_UNKNOWN_IDS} busiest are \
                     named"
                ),
            });
        }
        // Signals the DBC defines that the bus's frames were too short to carry. The database
        // declares a measurement, the frames went past, and it decoded from fewer of them than it
        // saw — from none at all, in the ordinary case of a database written for a different
        // variant of the same vehicle, which produces no stream and so no way to notice. Named
        // here for the same reason an undefined id is: it is a declared source that was not read,
        // and every result below speaks for the part that was.
        let mut short_signals: Vec<(String, u64, u64)> = signal_coverage
            .iter()
            .filter(|(_, (seen, decoded))| decoded < seen)
            .map(|(name, (seen, decoded))| (name.clone(), *seen, *decoded))
            .collect();
        // Worst first: a signal that decoded from nothing is a different fact from one that missed
        // a few frames, and the reader wants the first ones named.
        short_signals.sort_by(|a, b| (a.2 * b.1).cmp(&(b.2 * a.1)).then(a.0.cmp(&b.0)));
        for (name, seen, decoded) in short_signals.iter().take(MAX_NAMED_SHORT_SIGNALS) {
            unread_sources.push(UnmappedField {
                source_path: format!("dbc signal {name}"),
                note: if *decoded == 0 {
                    format!(
                        "defined by the DBC and carried by none of the {seen} frame(s) of \
                         its message — every one was too short to hold it, so the signal \
                         produced no stream at all (a database written for a different variant \
                         of the bus)"
                    )
                } else {
                    format!(
                        "decoded from {decoded} of the {seen} frame(s) of its message; the \
                         rest were too short to hold it, so its samples and statistics cover \
                         only those"
                    )
                },
            });
        }
        if short_signals.len() > MAX_NAMED_SHORT_SIGNALS {
            unread_sources.push(UnmappedField {
                source_path: format!(
                    "{} further dbc signal(s)",
                    short_signals.len() - MAX_NAMED_SHORT_SIGNALS
                ),
                note: "also defined by the DBC and not carried by every frame of their message;                        `veridex inspect` names each one"
                    .into(),
            });
        }
        unread_sources.extend(blf_unread);
        unread_sources.extend(trc_unread);
        // A recording beside the ones that were read, in a format this adapter does not decode. Its
        // frames were on the bus and are in no stream, which is the same hole as an undefined id —
        // and the one a caller is least able to notice, because nothing in the verdict would
        // otherwise mention the file at all.
        for (name, kind) in &undecoded_logs {
            unread_sources.push(UnmappedField {
                source_path: name.clone(),
                note: format!(
                    "{kind}, which this adapter does not decode — none of its traffic is in any \
                     stream, and every result speaks only for the candump log(s) beside it"
                ),
            });
        }
        // Some lines parsed and some did not. That is not enough to refuse the log, but it is a
        // coverage gap of exactly the kind this report exists to name: those frames were on the bus
        // and are not in the verdict.
        if unreadable_lines > 0 {
            unread_sources.push(UnmappedField {
                source_path: "candump log lines".into(),
                note: format!(
                    "{unreadable_lines} of {content_lines} content line(s) did not parse as a \
                     candump frame and contributed nothing (an RTR frame carries no payload and is \
                     not among the frames this reader decodes)"
                ),
            });
        }

        Ok(Ingested {
            dataset,
            report: IngestReport {
                unread_sources,
                format_id: "candbc",
                source_version: Some("dbc".into()),
                coverage: Coverage::Full,
                mapped_fields: vec![
                    "DBC SG_ signal -> stream (Message.Signal), Intel @1 and Motorola @0 byte order"
                        .into(),
                    "candump frame timestamp -> frame.ts".into(),
                    "decoded signal value -> frame.value_ref.content_hash (SHA-256)".into(),
                ]
                .into_iter()
                .chain(
                    // Claimed only when the database named a transmitter for traffic the log
                    // actually carried: a mapped field is a statement that this run read something.
                    (!transmitters.is_empty())
                        .then(|| "DBC BO_ transmitter -> provenance.sensor".to_string()),
                )
                .collect(),
                unmapped_fields: unmapped,
                omitted_fields: vec![
                    "CAN frames are one continuous timeline; no episode segmentation".into(),
                ],
            },
        })
    }
}

/// Whether `dir` directly contains a file with the given extension.
fn dir_has_extension(dir: &Path, ext: &str) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|e| {
        e.path()
            .extension()
            .and_then(|x| x.to_str())
            .is_some_and(|x| x.eq_ignore_ascii_case(ext))
    })
}

/// CAN recordings this adapter does not decode, and the name to call each one in the disclosure.
///
/// Automotive CAN is logged in binary far more often than in candump ASCII, and a session recorded
/// with two tools leaves one of these beside the `.log`. Reading only what it understands and saying
/// nothing would describe a fraction of the bus while naming the whole directory — so each is
/// disclosed as unread coverage. The list is *recordings*, not every unread file: a README beside
/// the data is not data, and filing it here would make every honest directory report a hole.
const UNDECODED_LOGS: &[(&str, &str)] = &[
    (
        "mf4",
        "an ASAM MDF file (Veridex reads these, through its MDF4 adapter, not this one)",
    ),
    (
        "mdf",
        "an ASAM MDF file (Veridex reads these, through its MDF4 adapter, not this one)",
    ),
];

/// What kind of CAN recording `name` is, when it is one this adapter cannot decode.
///
/// Matched on the lower-cased file name's suffix rather than on `Path::extension`, so the
/// two-part `.log.gz` is recognized as the compressed candump log it is instead of as "gz".
fn undecoded_log_kind(name: &str) -> Option<&'static str> {
    let lower = name.to_ascii_lowercase();
    UNDECODED_LOGS
        .iter()
        .find(|(ext, _)| {
            lower
                .strip_suffix(ext)
                .is_some_and(|stem| stem.ends_with('.') && stem.len() > 1)
        })
        .map(|(_, kind)| *kind)
}

/// Read a text log, decompressing it when an archive step gzipped it.
///
/// A `.log.gz` is what a fleet's log rotation leaves behind, and it is the same candump text once
/// unpacked. Decided on the gzip magic rather than the name, like every other dispatch here.
fn read_text(path: &Path) -> Result<String, IngestError> {
    let bytes = std::fs::read(path).map_err(|e| IngestError::Io(e.to_string()))?;
    if bytes.starts_with(&[0x1f, 0x8b]) {
        let mut out = String::new();
        std::io::Read::read_to_string(&mut flate2::read::GzDecoder::new(&bytes[..]), &mut out)
            .map_err(|e| IngestError::Io(e.to_string()))?;
        return Ok(out);
    }
    String::from_utf8(bytes).map_err(|e| IngestError::Io(e.to_string()))
}

/// Locate the single `.dbc` and the CAN log files (`.log` / `.asc`) in `dir`, along with the CAN
/// recordings found beside them that this adapter cannot decode.
fn find_inputs(dir: &Path) -> Result<Inputs, IngestError> {
    let mut dbc: Option<std::path::PathBuf> = None;
    let mut logs: Vec<std::path::PathBuf> = Vec::new();
    let mut undecoded: Vec<(String, &'static str)> = Vec::new();
    let entries = std::fs::read_dir(dir).map_err(|e| IngestError::Io(e.to_string()))?;
    for entry in entries.flatten() {
        let path = entry.path();
        // Never follow a symlink out of the dataset directory: the file it names is not part of the
        // data the caller pointed us at, and reading it would put its contents into the CDM.
        if std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) {
            continue;
        }
        match path.extension().and_then(|x| x.to_str()) {
            Some(e) if e.eq_ignore_ascii_case("dbc") => {
                if dbc.is_some() {
                    return Err(IngestError::Parse {
                        format_id: "candbc",
                        message: "more than one .dbc file in the directory; expected exactly one"
                            .into(),
                    });
                }
                dbc = Some(path);
            }
            Some(e)
                if e.eq_ignore_ascii_case("log")
                    || e.eq_ignore_ascii_case("asc")
                    || e.eq_ignore_ascii_case("blf")
                    || e.eq_ignore_ascii_case("trc")
                    // A `.log.gz` is a candump log an archive step compressed; the extension the
                    // path ends in is `gz`, and what it holds is decided after decompression.
                    || e.eq_ignore_ascii_case("gz") =>
            {
                logs.push(path)
            }
            _ => {
                if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                    if let Some(kind) = undecoded_log_kind(name) {
                        undecoded.push((name.to_string(), kind));
                    }
                }
            }
        }
    }
    let dbc = dbc.ok_or_else(|| IngestError::Parse {
        format_id: "candbc",
        message: "no .dbc file found in the directory".into(),
    })?;
    if logs.is_empty() {
        return Err(IngestError::Parse {
            format_id: "candbc",
            message:
                "no CAN log (.log/.asc/.blf/.trc, optionally gzipped) found alongside the .dbc"
                    .into(),
        });
    }
    logs.sort();
    // Which reader each log gets is decided by its first bytes, not its name: a BLF saved with a
    // `.log` extension is still a BLF, and a text candump named `.blf` is still text. Deciding on
    // the extension would hand one to the wrong reader, which for the text reader means "none of
    // these lines parsed" about a file that is not text at all.
    let (blf, logs): (Vec<_>, Vec<_>) = logs.into_iter().partition(|p| blf::is_blf(p));
    undecoded.sort();
    Ok(Inputs {
        dbc,
        logs,
        blf,
        undecoded,
    })
}

/// What a dataset directory holds for this adapter.
struct Inputs {
    /// The one signal database.
    dbc: std::path::PathBuf,
    /// The candump logs to read, in a deterministic order.
    logs: Vec<std::path::PathBuf>,
    /// The Vector BLF logs to read, in the same order.
    blf: Vec<std::path::PathBuf>,
    /// CAN recordings beside them this adapter cannot decode, as `(file name, what it is)`.
    undecoded: Vec<(String, &'static str)>,
}

#[cfg(test)]
mod tests {
    use super::*;

    const DBC: &str = "\
BO_ 256 EngineData: 8 ECU
 SG_ EngineSpeed : 0|16@1+ (0.25,0) [0|16383.75] \"rpm\" Vector__XXX
 SG_ CoolantTemp : 16|8@1+ (1,-40) [-40|215] \"degC\" Vector__XXX
 SG_ MotorolaSig : 24|8@0+ (1,0) [0|255] \"\" Vector__XXX
";

    #[test]
    fn parses_dbc_messages_and_signals() {
        let m = parse_dbc(DBC);
        let msg = m.get(&256).expect("message 256");
        assert_eq!(msg.name, "EngineData");
        assert_eq!(msg.signals.len(), 3);
        let speed = &msg.signals[0];
        assert_eq!(speed.name, "EngineSpeed");
        assert_eq!(speed.start_bit, 0);
        assert_eq!(speed.length, 16);
        assert!(speed.little_endian);
        assert_eq!(speed.factor, 0.25);
    }

    #[test]
    fn decodes_little_endian_signals_with_scale_and_offset() {
        let m = parse_dbc(DBC);
        let msg = &m[&256];
        let data = [0x40, 0x01, 0x00, 0x00, 0, 0, 0, 0];
        // EngineSpeed: raw 0x0140 = 320, *0.25 = 80 rpm.
        assert_eq!(decode_signal(&msg.signals[0], &data), Some(80.0));
        // CoolantTemp: raw 0x00, +(-40) = -40 degC.
        assert_eq!(decode_signal(&msg.signals[1], &data), Some(-40.0));
    }

    #[test]
    fn decodes_signed_signals() {
        let sig = DbcSignal {
            name: "s".into(),
            start_bit: 0,
            length: 8,
            little_endian: true,
            signed: true,
            factor: 1.0,
            offset: 0.0,
            mux: Mux::Plain,
            range: None,
        };
        // 0xFF as signed 8-bit = -1.
        assert_eq!(decode_signal(&sig, &[0xFF]), Some(-1.0));
    }

    #[test]
    fn a_too_short_frame_skips_the_signal() {
        let m = parse_dbc(DBC);
        // CoolantTemp needs bits 16..24 (byte 2); a 1-byte frame can't supply it.
        assert_eq!(decode_signal(&m[&256].signals[1], &[0x40]), None);
    }

    fn sig(start_bit: u32, length: u32, signed: bool) -> DbcSignal {
        DbcSignal {
            name: "s".into(),
            start_bit,
            length,
            little_endian: true,
            signed,
            factor: 1.0,
            offset: 0.0,
            mux: Mux::Plain,
            range: None,
        }
    }

    fn be_sig(start_bit: u32, length: u32, signed: bool) -> DbcSignal {
        DbcSignal {
            little_endian: false,
            ..sig(start_bit, length, signed)
        }
    }

    #[test]
    fn extreme_signal_shapes_never_panic() {
        let full = [0xFFu8; 8];
        // Signed 64-bit with the top bit set: `1i64 << 64` must not be evaluated.
        assert_eq!(decode_signal(&sig(0, 64, true), &full), Some(-1.0));
        // Unsigned 64-bit of all-ones is 2^64 - 1, decoded via u64 -> f64 (not `as i64`).
        assert_eq!(
            decode_signal(&sig(0, 64, false), &full),
            Some(u64::MAX as f64)
        );
        // A zero-length signal, an over-wide one, and a start bit at/over 64 are all declined, not
        // panics (each would otherwise reach a shift by >= 64).
        assert_eq!(decode_signal(&sig(64, 0, false), &full), None);
        assert_eq!(decode_signal(&sig(0, 65, false), &full), None);
        assert_eq!(decode_signal(&sig(64, 1, false), &full), None);
        // The same shapes on the Motorola path, where the walk itself must stay in bounds.
        assert_eq!(decode_signal(&be_sig(7, 0, false), &full), None);
        assert_eq!(decode_signal(&be_sig(7, 65, false), &full), None);
        assert_eq!(decode_signal(&be_sig(u32::MAX, 1, false), &full), None);
        // A full-width Motorola signal has to start at byte 0's MSB; starting anywhere else runs off
        // the end of an 8-byte frame and is declined rather than truncated.
        assert_eq!(decode_signal(&be_sig(7, 64, true), &full), Some(-1.0));
        assert_eq!(
            decode_signal(&be_sig(7, 64, false), &full),
            Some(u64::MAX as f64)
        );
        assert_eq!(decode_signal(&be_sig(0, 64, false), &full), None);
    }

    #[test]
    fn decodes_big_endian_motorola_signals() {
        // A byte-aligned 16-bit Motorola signal starting at bit 7 spans bytes 0..2, MSB first:
        // 0x1234 = 4660.
        let data = [0x12, 0x34, 0x00, 0x00, 0, 0, 0, 0];
        assert_eq!(decode_signal(&be_sig(7, 16, false), &data), Some(4660.0));
        // The same bytes read as Intel from bit 0 give the byte-swapped 0x3412 — the two orders are
        // genuinely different, so a mislabeled signal cannot accidentally agree.
        assert_eq!(decode_signal(&sig(0, 16, false), &data), Some(13330.0)); // 0x3412
                                                                             // Signed: 0xFF80 as a 16-bit two's-complement value is -128.
        let neg = [0xFF, 0x80, 0, 0, 0, 0, 0, 0];
        assert_eq!(decode_signal(&be_sig(7, 16, true), &neg), Some(-128.0));
    }

    #[test]
    fn a_motorola_signal_crossing_a_byte_boundary_walks_the_sawtooth() {
        // 12-bit Motorola signal starting at bit 3 of byte 0: the low nibble of byte 0 (high bits)
        // followed by all of byte 1. Bytes 0xAB, 0xCD -> 0xB<<8 | 0xCD = 0xBCD = 3021.
        let data = [0xAB, 0xCD, 0, 0, 0, 0, 0, 0];
        assert_eq!(decode_signal(&be_sig(3, 12, false), &data), Some(3021.0));
        // Two bytes are exactly enough; one byte is not, and is declined rather than truncated.
        assert_eq!(
            decode_signal(&be_sig(3, 12, false), &data[..2]),
            Some(3021.0)
        );
        assert_eq!(decode_signal(&be_sig(3, 12, false), &data[..1]), None);
    }

    #[test]
    fn scale_and_offset_apply_to_motorola_signals_too() {
        let m = parse_dbc(DBC);
        // `MotorolaSig : 24|8@0+ (1,0)` — start bit 24 is byte 3's LSB-numbered bit 0, so an
        // 8-bit big-endian signal there walks byte 3 then byte 4's high bits... but with start bit
        // 24 (bit_in_byte 0) the very next step wraps to byte 4 bit 7.
        let mut scaled = m[&256].signals[2].clone();
        scaled.factor = 0.5;
        scaled.offset = -1.0;
        // byte 3 bit 0 = 1, then byte 4 bits 7..1 = 0b1111111 -> 0b1_1111111 truncated to 8 bits:
        // bits collected = 1 then 1111111 = 0xFF -> 255 * 0.5 - 1 = 126.5.
        let data = [0, 0, 0, 0x01, 0xFE, 0, 0, 0];
        assert_eq!(decode_signal(&scaled, &data), Some(126.5));
    }

    #[test]
    fn parses_candump_lines() {
        let f = parse_candump_line("(1000.000000) can0 100#40010000").expect("frame");
        assert_eq!(f.id, 0x100);
        assert_eq!(f.data, vec![0x40, 0x01, 0x00, 0x00]);
        assert_eq!(f.ts_ns, 1_000_000_000_000);
        assert!(parse_candump_line("# a comment").is_none());
        assert!(parse_candump_line("").is_none());
    }
}
