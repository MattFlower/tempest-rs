//! Reading transcripts a line at a time, within budgets, so that no file
//! is held whole in memory and a compressed one is expanded only as far
//! as it is read.

use std::io::{self, BufRead, BufReader, Read};
use std::path::Path;

use ruzstd::decoding::{FrameDecoder, StreamingDecoder};

/// How much one read of a transcript may take in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Budget {
    /// Bytes of text read at most; reading stops at the last whole line
    /// before them.
    pub bytes: u64,
    /// Longest line kept; a longer one is passed over, unread.
    pub line: usize,
}

impl Budget {
    /// For reading a whole transcript at once.
    pub const WHOLE: Budget = Budget { bytes: 256 << 20, line: 16 << 20 };
    /// For one read of what was appended to a transcript: the rest is
    /// read the next time.
    pub const APPENDED: Budget = Budget { bytes: 64 << 20, line: 16 << 20 };
}

/// What a read went through.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Lines {
    /// Bytes up to the end of the last line handed over or passed over.
    pub consumed: u64,
    /// Whether the text ended before the budget did.
    pub complete: bool,
    /// Lines passed over for being longer than the budget allows.
    pub long_lines: usize,
    /// Whether the read stopped inside such a line: what it read of it is
    /// counted as consumed, and the next read starts by passing over the
    /// rest ([`for_each_line_from`]).
    pub skipping: bool,
}

/// Hand each line of `reader` to `on_line`, without its end (`\n` or
/// `\r\n`) and with bytes that are not UTF-8 replaced. A last line with
/// no end is handed over only if `last_line` is set: a file still being
/// written is not, so that its line waits for its end.
pub fn for_each_line(
    reader: impl Read,
    budget: Budget,
    last_line: bool,
    on_line: impl FnMut(&str),
) -> io::Result<Lines> {
    for_each_line_from(reader, budget, last_line, false, on_line)
}

/// The same, going on from a read that stopped inside a line too long to
/// keep (`skipping`): the text up to the first line end is passed over.
pub fn for_each_line_from(
    reader: impl Read,
    budget: Budget,
    last_line: bool,
    skipping: bool,
    mut on_line: impl FnMut(&str),
) -> io::Result<Lines> {
    for_each_line_from_with_skips(reader, budget, last_line, skipping, |event| {
        if let Some(line) = event {
            on_line(line);
        }
    })
}

/// Like [`for_each_line_from`], passing `Some(line)` for each kept line and
/// `None` whenever an oversized line is passed over so callers with positional
/// line pairing can reset state.
pub fn for_each_line_from_with_skips(
    reader: impl Read,
    budget: Budget,
    last_line: bool,
    skipping: bool,
    mut on_event: impl FnMut(Option<&str>),
) -> io::Result<Lines> {
    let mut reader = BufReader::new(reader);
    let mut limited = (&mut reader).take(budget.bytes);
    let mut lines = Lines::default();
    let mut line: Vec<u8> = Vec::new();
    // Bytes of the line under way, kept or not.
    let mut pending: u64 = 0;
    let mut too_long = skipping;
    let mut hand = |line: &[u8], too_long: bool, lines: &mut Lines| {
        if too_long {
            lines.long_lines += 1;
            on_event(None);
        } else {
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            on_event(Some(&String::from_utf8_lossy(line)));
        }
    };
    loop {
        let available = limited.fill_buf()?;
        if available.is_empty() {
            break;
        }
        let (chunk, ended) = match available.iter().position(|byte| *byte == b'\n') {
            Some(end) => (&available[..end], true),
            None => (available, false),
        };
        if !too_long {
            if line.len() + chunk.len() > budget.line {
                too_long = true;
                line = Vec::new();
            } else {
                line.extend_from_slice(chunk);
            }
        }
        let taken = chunk.len() + usize::from(ended);
        pending += taken as u64;
        limited.consume(taken);
        if ended {
            hand(&line, too_long, &mut lines);
            lines.consumed += pending;
            pending = 0;
            line.clear();
            too_long = false;
        }
    }
    // The text ended, or the budget did: if the budget, a byte more
    // tells which.
    let exhausted = limited.limit() == 0;
    lines.complete = !exhausted || reader.fill_buf()?.is_empty();
    if lines.complete && last_line && pending > 0 {
        hand(&line, too_long, &mut lines);
        lines.consumed += pending;
    } else if too_long && pending > 0 {
        // Nothing of a line too long is kept, so what was read of it need
        // not be read again.
        lines.consumed += pending;
        lines.skipping = true;
    }
    Ok(lines)
}

/// Every value `parse` makes of a line of `reader`, within `budget`.
pub fn collect<T>(
    reader: impl Read,
    budget: Budget,
    mut parse: impl FnMut(&str) -> Option<T>,
) -> io::Result<Vec<T>> {
    let mut out = Vec::new();
    for_each_line(reader, budget, true, |line| out.extend(parse(line)))?;
    Ok(out)
}

/// Every value `parse` makes of a line of the file at `path`.
pub fn collect_file<T>(
    path: &Path,
    budget: Budget,
    parse: impl FnMut(&str) -> Option<T>,
) -> io::Result<Vec<T>> {
    collect(std::fs::File::open(path)?, budget, parse)
}

/// The text of a zstd stream, frame after frame, expanded only as it is
/// read. Fails at once if the stream does not start with a frame.
pub struct ZstdFrames<R: BufRead> {
    decoder: Option<StreamingDecoder<R, FrameDecoder>>,
}

impl<R: BufRead> ZstdFrames<R> {
    pub fn new(source: R) -> io::Result<Self> {
        let decoder =
            StreamingDecoder::new(source).map_err(|error| io::Error::other(error.to_string()))?;
        Ok(Self { decoder: Some(decoder) })
    }
}

impl<R: BufRead> Read for ZstdFrames<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let Some(decoder) = self.decoder.as_mut() else {
                return Ok(0);
            };
            let read = decoder.read(buf)?;
            if read > 0 || buf.is_empty() {
                return Ok(read);
            }
            // This frame is done: another may follow.
            let (mut source, frame) = self.decoder.take().expect("decoder").into_parts();
            if source.fill_buf()?.is_empty() {
                return Ok(0);
            }
            self.decoder = Some(
                StreamingDecoder::new_with_decoder(source, frame)
                    .map_err(|error| io::Error::other(error.to_string()))?,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines_of(text: &[u8], budget: Budget, last_line: bool) -> (Vec<String>, Lines) {
        let mut seen = Vec::new();
        let lines =
            for_each_line(text, budget, last_line, |line| seen.push(line.to_owned())).unwrap();
        (seen, lines)
    }

    #[test]
    fn lines_come_out_as_str_lines_gives_them() {
        let text = "one\r\ntwo\n\nthree";
        let (seen, lines) = lines_of(text.as_bytes(), Budget::WHOLE, true);
        assert_eq!(seen, text.lines().collect::<Vec<_>>());
        assert_eq!(
            lines,
            Lines { consumed: text.len() as u64, complete: true, long_lines: 0, skipping: false }
        );
        // A file still being written keeps its last line for later.
        let (seen, lines) = lines_of(text.as_bytes(), Budget::WHOLE, false);
        assert_eq!(seen, ["one", "two", ""]);
        assert_eq!(lines.consumed, 10);
        assert!(lines.complete);
    }

    #[test]
    fn a_read_stops_at_its_budget() {
        let text = b"aaaa\nbbbb\ncccc\n";
        // Ten bytes: two whole lines, and the read is not complete.
        let (seen, lines) = lines_of(text, Budget { bytes: 12, line: 100 }, true);
        assert_eq!(seen, ["aaaa", "bbbb"]);
        assert_eq!(lines, Lines { consumed: 10, complete: false, long_lines: 0, skipping: false });
        // Exactly the text's length is complete.
        let (seen, lines) = lines_of(text, Budget { bytes: 15, line: 100 }, true);
        assert_eq!(seen.len(), 3);
        assert!(lines.complete);
        // Ending exactly at the budget with no line end: the line is whole.
        let (seen, lines) = lines_of(b"aaaa\nbb", Budget { bytes: 7, line: 100 }, true);
        assert_eq!(seen, ["aaaa", "bb"]);
        assert!(lines.complete);
    }

    #[test]
    fn a_line_over_the_budget_is_passed_over() {
        let long = "x".repeat(100);
        let text = format!("short\n{long}\nafter\n{long}");
        let (seen, lines) = lines_of(text.as_bytes(), Budget { bytes: 1000, line: 50 }, true);
        assert_eq!(seen, ["short", "after"]);
        assert_eq!(lines.long_lines, 2);
        assert_eq!(lines.consumed, text.len() as u64);
    }

    #[test]
    fn a_line_longer_than_a_read_is_passed_over_across_reads() {
        let text = format!("{}\nafter\n", "x".repeat(30));
        let budget = Budget { bytes: 12, line: 8 };
        let (mut seen, mut skipping, mut offset) = (Vec::new(), false, 0usize);
        for _ in 0..10 {
            let lines =
                for_each_line_from(&text.as_bytes()[offset..], budget, false, skipping, |line| {
                    seen.push(line.to_owned())
                })
                .unwrap();
            offset += lines.consumed as usize;
            skipping = lines.skipping;
            if lines.complete {
                break;
            }
        }
        assert_eq!(seen, ["after"]);
        assert_eq!(offset, text.len());
        assert!(!skipping);
    }

    #[test]
    fn frames_are_read_one_after_another() {
        let one = ruzstd::encoding::compress_to_vec(
            &b"first\n"[..],
            ruzstd::encoding::CompressionLevel::Fastest,
        );
        let two = ruzstd::encoding::compress_to_vec(
            &b"second\n"[..],
            ruzstd::encoding::CompressionLevel::Fastest,
        );
        let both = [one, two].concat();
        let mut text = String::new();
        ZstdFrames::new(BufReader::new(&both[..])).unwrap().read_to_string(&mut text).unwrap();
        assert_eq!(text, "first\nsecond\n");
        assert!(ZstdFrames::new(BufReader::new(&b"not zstd"[..])).is_err());
    }

    #[test]
    fn a_compressed_stream_is_expanded_only_as_far_as_the_budget() {
        // Some 40 MB of text that compresses to almost nothing.
        let line = format!("{}\n", "y".repeat(1023));
        let text = line.repeat(40_000);
        let packed = ruzstd::encoding::compress_to_vec(
            text.as_bytes(),
            ruzstd::encoding::CompressionLevel::Fastest,
        );
        assert!(packed.len() < 1 << 20);
        let frames = ZstdFrames::new(BufReader::new(&packed[..])).unwrap();
        let mut count = 0;
        let lines =
            for_each_line(frames, Budget { bytes: 10 * 1024, line: 2048 }, true, |_| count += 1)
                .unwrap();
        assert_eq!(count, 10);
        assert!(!lines.complete);
    }
}
