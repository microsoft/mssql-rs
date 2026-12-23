// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! What the engine streams: container output, which comes either as it is or
//! in frames that say which of stdout and stderr each piece belongs to, and
//! the lines in it.

/// A piece of output, and the stream it came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub channel: Channel,
    pub data: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Channel {
    Stdout,
    Stderr,
}

/// How the engine writes the output of a container or of a command in it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encoding {
    /// A container with a terminal: its stdout and stderr are one stream.
    Raw,
    /// Frames, each with an eight byte header: the stream (1 is stdout, 2 is
    /// stderr), three zero bytes and the frame's length in four, big-endian.
    Multiplexed,
}

/// The output the engine sent was not in the encoding it said, or one of its
/// frames carries something other than stdout or stderr: stream 3 is the
/// engine's own report that streaming the output failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the output has a frame for stream {0}, which carries neither stdout nor stderr")]
pub struct BadFrame(pub u8);

/// The stream ended before the frame it was in did.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the output ends inside a frame")]
pub struct Truncated;

const HEADER_SIZE: usize = 8;

/// Cuts the bytes of a stream, which arrive in pieces of any size, into frames.
#[derive(Debug)]
pub struct Decoder {
    encoding: Encoding,
    header: Vec<u8>,
    in_frame: usize,
    channel: Channel,
}

impl Decoder {
    pub fn new(encoding: Encoding) -> Self {
        Self {
            encoding,
            header: Vec::with_capacity(HEADER_SIZE),
            in_frame: 0,
            channel: Channel::Stdout,
        }
    }

    /// Whether the stream may end here: not in the middle of a frame or of
    /// the header of one.
    pub fn finish(&self) -> Result<(), Truncated> {
        if self.encoding == Encoding::Multiplexed && (self.in_frame > 0 || !self.header.is_empty())
        {
            return Err(Truncated);
        }
        Ok(())
    }

    /// The frames `bytes` completes or continues.
    pub fn feed(&mut self, mut bytes: &[u8]) -> Result<Vec<Frame>, BadFrame> {
        if self.encoding == Encoding::Raw {
            return Ok(vec![Frame {
                channel: Channel::Stdout,
                data: bytes.to_vec(),
            }]);
        }
        let mut frames = Vec::new();
        while !bytes.is_empty() {
            if self.in_frame == 0 {
                let missing = HEADER_SIZE - self.header.len();
                let take = missing.min(bytes.len());
                self.header.extend_from_slice(&bytes[..take]);
                bytes = &bytes[take..];
                if self.header.len() < HEADER_SIZE {
                    break;
                }
                self.channel = match self.header[0] {
                    // Standard input is echoed by a container with no terminal
                    // only in odd cases; it is output all the same.
                    0 | 1 => Channel::Stdout,
                    2 => Channel::Stderr,
                    other => return Err(BadFrame(other)),
                };
                let size = u32::from_be_bytes([
                    self.header[4],
                    self.header[5],
                    self.header[6],
                    self.header[7],
                ]);
                self.header.clear();
                self.in_frame = size as usize;
                continue;
            }
            let take = self.in_frame.min(bytes.len());
            frames.push(Frame {
                channel: self.channel,
                data: bytes[..take].to_vec(),
            });
            bytes = &bytes[take..];
            self.in_frame -= take;
        }
        Ok(frames)
    }
}

/// Cuts a stream of text into lines as its pieces arrive. A line that grows
/// past `limit` bytes without ending keeps only its last `limit` bytes, which
/// is enough to find a short text in it.
#[derive(Debug)]
pub struct LineSplitter {
    pending: Vec<u8>,
    limit: usize,
    truncated: bool,
}

impl LineSplitter {
    pub fn new(limit: usize) -> Self {
        Self {
            pending: Vec::new(),
            limit,
            truncated: false,
        }
    }

    /// Whether a line was ever cut to the limit, so that what was kept of it
    /// is not the whole line.
    pub fn truncated(&self) -> bool {
        self.truncated
    }

    /// The lines `bytes` completes, without their line endings.
    pub fn push(&mut self, bytes: &[u8]) -> Vec<String> {
        let mut lines = Vec::new();
        for &byte in bytes {
            if byte == b'\n' {
                lines.push(self.take_line());
            } else {
                self.pending.push(byte);
                if self.pending.len() > self.limit {
                    self.truncated = true;
                    let excess = self.pending.len() - self.limit;
                    self.pending.drain(..excess);
                }
            }
        }
        lines
    }

    /// The last line, which the stream ended without finishing.
    pub fn finish(&mut self) -> Option<String> {
        (!self.pending.is_empty()).then(|| self.take_line())
    }

    fn take_line(&mut self) -> String {
        let mut line = std::mem::take(&mut self.pending);
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        String::from_utf8_lossy(&line).into_owned()
    }
}

/// Looks for a text in the lines of a stream as its pieces arrive, in the
/// lines only: a text never spans a line ending. It keeps just enough of the
/// line it is in to find a text that a piece ends in the middle of, so a
/// match is found however long the line is.
#[derive(Debug)]
pub struct LineSearch {
    needle: Vec<u8>,
    carry: Vec<u8>,
}

impl LineSearch {
    pub fn new(needle: &str) -> Self {
        Self {
            needle: needle.as_bytes().to_vec(),
            carry: Vec::new(),
        }
    }

    /// Whether the text is in what has arrived, `bytes` included.
    pub fn push(&mut self, bytes: &[u8]) -> bool {
        if self.needle.is_empty() {
            return true;
        }
        let keep = self.needle.len() - 1;
        for (index, segment) in bytes.split(|&byte| byte == b'\n').enumerate() {
            // Every boundary between the segments is a line ending.
            if index > 0 {
                self.carry.clear();
            }
            self.carry.extend_from_slice(segment);
            if self
                .carry
                .windows(self.needle.len())
                .any(|window| window == self.needle)
            {
                return true;
            }
            if self.carry.len() > keep {
                let excess = self.carry.len() - keep;
                self.carry.drain(..excess);
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(stream: u8, data: &[u8]) -> Vec<u8> {
        let mut bytes = vec![stream, 0, 0, 0];
        bytes.extend_from_slice(&(data.len() as u32).to_be_bytes());
        bytes.extend_from_slice(data);
        bytes
    }

    fn collect(decoder: &mut Decoder, bytes: &[u8], step: usize) -> (Vec<u8>, Vec<u8>) {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        for piece in bytes.chunks(step) {
            for frame in decoder.feed(piece).unwrap() {
                match frame.channel {
                    Channel::Stdout => out.extend(frame.data),
                    Channel::Stderr => err.extend(frame.data),
                }
            }
        }
        (out, err)
    }

    #[test]
    fn raw_output_is_all_stdout() {
        let mut decoder = Decoder::new(Encoding::Raw);
        assert_eq!(
            collect(&mut decoder, b"one two", 3),
            (b"one two".to_vec(), Vec::new())
        );
    }

    #[test]
    fn frames_are_split_by_stream_however_the_bytes_arrive() {
        let mut bytes = frame(1, b"hello ");
        bytes.extend(frame(2, b"oops"));
        bytes.extend(frame(1, b"world"));
        for step in [1, 2, 7, 8, 9, 1000] {
            let mut decoder = Decoder::new(Encoding::Multiplexed);
            assert_eq!(
                collect(&mut decoder, &bytes, step),
                (b"hello world".to_vec(), b"oops".to_vec()),
                "step {step}"
            );
        }
    }

    #[test]
    fn an_empty_frame_is_skipped() {
        let mut bytes = frame(1, b"");
        bytes.extend(frame(1, b"x"));
        let mut decoder = Decoder::new(Encoding::Multiplexed);
        assert_eq!(collect(&mut decoder, &bytes, 3).0, b"x");
    }

    #[test]
    fn a_frame_for_an_unknown_stream_is_an_error() {
        let mut decoder = Decoder::new(Encoding::Multiplexed);
        assert_eq!(decoder.feed(&frame(9, b"x")), Err(BadFrame(9)));
    }

    #[test]
    fn the_engines_own_error_stream_is_an_error_and_not_stderr() {
        let mut bytes = frame(1, b"partial output");
        bytes.extend(frame(3, b"error from the daemon"));
        let mut decoder = Decoder::new(Encoding::Multiplexed);
        assert_eq!(decoder.feed(&bytes), Err(BadFrame(3)));
    }

    #[test]
    fn a_text_is_found_across_pieces_and_in_a_line_of_any_length() {
        let mut search = LineSearch::new("ready");
        assert!(!search.push(b"not re"));
        assert!(search.push(b"ady yet"));

        // The text begins a line that is far longer than any bound a line
        // could be kept to, and the text is cut by the end of a piece.
        let mut search = LineSearch::new("ready");
        let mut long = b"SQL is ready".to_vec();
        long.extend(std::iter::repeat_n(b'x', 200_000));
        assert!(search.push(&long));

        let mut search = LineSearch::new("ready");
        let mut long = vec![b'x'; 200_000];
        long.extend_from_slice(b"re");
        assert!(!search.push(&long));
        assert!(search.push(b"ady"));
    }

    #[test]
    fn a_text_does_not_span_a_line_ending() {
        let mut search = LineSearch::new("ab");
        assert!(!search.push(b"a\nb"));
        assert!(!search.push(b"a"));
        assert!(!search.push(b"\n"));
        assert!(!search.push(b"b"));
        assert!(search.push(b"\nab"));
    }

    #[test]
    fn a_stream_may_end_between_frames_and_not_inside_one() {
        let bytes = frame(1, b"hello");
        for (end, complete) in [(0, true), (3, false), (8, false), (12, false), (13, true)] {
            let mut decoder = Decoder::new(Encoding::Multiplexed);
            decoder.feed(&bytes[..end]).unwrap();
            assert_eq!(decoder.finish().is_ok(), complete, "ended after {end}");
        }
        let mut raw = Decoder::new(Encoding::Raw);
        raw.feed(b"anything").unwrap();
        assert_eq!(raw.finish(), Ok(()));
    }

    #[test]
    fn lines_are_cut_across_pieces_and_lose_their_endings() {
        let mut lines = LineSplitter::new(1024);
        assert_eq!(lines.push(b"first\r\nsec"), vec!["first"]);
        assert_eq!(lines.push(b"ond\n\nthi"), vec!["second", ""]);
        assert_eq!(lines.push(b"rd"), Vec::<String>::new());
        assert_eq!(lines.finish().as_deref(), Some("third"));
        assert_eq!(lines.finish(), None);
    }

    #[test]
    fn a_line_that_never_ends_keeps_its_tail() {
        let mut lines = LineSplitter::new(4);
        assert!(!lines.truncated());
        lines.push(b"abcdefgh");
        assert!(lines.truncated());
        assert_eq!(lines.push(b"ij\n"), vec!["ghij"]);
    }

    #[test]
    fn bytes_that_are_not_text_do_not_stop_the_lines() {
        let mut lines = LineSplitter::new(64);
        assert_eq!(lines.push(b"a\xffb\n"), vec!["a\u{fffd}b"]);
    }
}
