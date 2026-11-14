//! Splitting a transport's start-up noise off the head of a session's output (spec §5.3
//! "ConPTY caveat" MUST 3: start-up output of the transport never creates blocks).
//!
//! A console host writes a fixed sequence when a session starts, before the child can write
//! anything ([`crate::pin::STARTUP_NOISE`] for the pinned build). [`NoiseFilter`] removes
//! **exactly one leading copy** of that sequence and keeps it aside. Everything else is the
//! child's output and passes through untouched, in order (spec §5.3 invariant "no terminal
//! byte is dropped or reordered"):
//!
//! * a child that writes the same sequence itself keeps it, because only the first copy at the
//!   very start of the stream is the transport's;
//! * a stream that does not start with the expected sequence is passed through whole, and the
//!   noise is reported as empty: the filter never guesses.

/// Removes one expected prefix from a byte stream that arrives in arbitrary pieces.
#[derive(Debug)]
pub(crate) struct NoiseFilter {
    /// What the transport writes first.
    expected: &'static [u8],
    /// How many leading bytes of `expected` the stream has matched so far. These bytes are
    /// held back until the match completes (noise) or fails (output).
    matched: usize,
    /// Whether the head of the stream has been classified.
    decided: bool,
    /// The noise, once recognized and until it is taken.
    noise: Vec<u8>,
}

impl NoiseFilter {
    /// A filter for a transport that starts every stream with `expected` (may be empty).
    pub(crate) fn new(expected: &'static [u8]) -> NoiseFilter {
        NoiseFilter { expected, matched: 0, decided: expected.is_empty(), noise: Vec::new() }
    }

    /// Whether the head of the stream has been classified. From then on [`feed`](Self::feed)
    /// passes everything through, and callers may bypass the filter.
    pub(crate) fn is_decided(&self) -> bool {
        self.decided
    }

    /// Takes the next piece of the stream and appends to `output` what is the child's.
    pub(crate) fn feed(&mut self, input: &[u8], output: &mut Vec<u8>) {
        if self.decided {
            output.extend_from_slice(input);
            return;
        }
        let rest = &self.expected[self.matched..];
        let common = input.iter().zip(rest).take_while(|(a, b)| a == b).count();
        if common == rest.len() {
            self.noise = self.expected.to_vec();
            self.decided = true;
            output.extend_from_slice(&input[common..]);
        } else if common == input.len() {
            self.matched += common;
        } else {
            // Not the transport's sequence after all: what was held back is output.
            output.extend_from_slice(&self.expected[..self.matched]);
            output.extend_from_slice(input);
            self.decided = true;
        }
    }

    /// The stream has ended. Bytes still held back were not the complete sequence, so they
    /// are appended to `output`.
    pub(crate) fn finish(&mut self, output: &mut Vec<u8>) {
        if !self.decided {
            output.extend_from_slice(&self.expected[..self.matched]);
            self.decided = true;
        }
    }

    /// Hands out the recognized noise, once. Empty before the head of the stream has been
    /// classified, when the stream did not start with the expected sequence, and after the
    /// first call.
    pub(crate) fn take_noise(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.noise)
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    const NOISE: &[u8] = b"\x1b[1t\x1b[c\x1b[?1004h\x1b[?9001h";

    /// Feeds `stream` in the pieces given by `cuts` and returns `(noise, output)`.
    fn run(stream: &[u8], cuts: &[usize]) -> (Vec<u8>, Vec<u8>) {
        let mut filter = NoiseFilter::new(NOISE);
        let mut output = Vec::new();
        let mut rest = stream;
        for &cut in cuts {
            let (piece, tail) = rest.split_at(cut.min(rest.len()));
            filter.feed(piece, &mut output);
            rest = tail;
        }
        filter.feed(rest, &mut output);
        filter.finish(&mut output);
        assert!(filter.is_decided());
        (filter.take_noise(), output)
    }

    #[test]
    fn one_leading_copy_is_noise() {
        let stream = [NOISE, b"hello"].concat();
        assert_eq!(run(&stream, &[]), (NOISE.to_vec(), b"hello".to_vec()));
        // Byte by byte.
        assert_eq!(run(&stream, &vec![1; stream.len()]), (NOISE.to_vec(), b"hello".to_vec()));
    }

    /// The Windows-specific requirement of WP M1-07: the noise never contains child output,
    /// even when the child writes the very same sequence as its first bytes.
    #[test]
    fn a_second_copy_written_by_the_child_is_output() {
        let stream = [NOISE, NOISE, b"x"].concat();
        assert_eq!(run(&stream, &[7, 30]), (NOISE.to_vec(), [NOISE, b"x"].concat()));
    }

    #[test]
    fn a_stream_that_starts_differently_passes_through_whole() {
        let streams: [&[u8]; 4] =
            [b"hello", b"\x1b[1t\x1b[c\x1b[?1004hX", b"\x1b[2J\x1b[m\x1b[H", b""];
        for stream in streams {
            assert_eq!(run(stream, &[3]), (Vec::new(), stream.to_vec()), "{stream:?}");
        }
    }

    #[test]
    fn a_stream_that_ends_inside_the_sequence_is_output() {
        let partial = &NOISE[..9];
        assert_eq!(run(partial, &[4]), (Vec::new(), partial.to_vec()));
    }

    #[test]
    fn a_transport_without_noise_is_transparent() {
        let mut filter = NoiseFilter::new(b"");
        assert!(filter.is_decided());
        let mut output = Vec::new();
        filter.feed(NOISE, &mut output);
        filter.finish(&mut output);
        assert_eq!(output, NOISE);
        assert!(filter.take_noise().is_empty());
    }

    #[test]
    fn noise_is_handed_out_once() {
        let mut filter = NoiseFilter::new(NOISE);
        let mut output = Vec::new();
        assert!(filter.take_noise().is_empty(), "nothing has been read yet");
        filter.feed(NOISE, &mut output);
        assert_eq!(filter.take_noise(), NOISE);
        assert!(filter.take_noise().is_empty());
        assert!(output.is_empty());
    }

    /// A stream that may or may not start with the noise, or with a part of it.
    fn any_stream() -> impl Strategy<Value = Vec<u8>> {
        let tail = proptest::collection::vec(
            prop_oneof![Just(0x1b_u8), Just(b'['), Just(b'1'), Just(b't'), any::<u8>()],
            0..64,
        );
        (0..=NOISE.len() + 1, tail).prop_map(|(prefix, tail)| {
            let mut stream = NOISE[..prefix.min(NOISE.len())].to_vec();
            if prefix > NOISE.len() {
                stream.extend_from_slice(NOISE);
            }
            stream.extend_from_slice(&tail);
            stream
        })
    }

    proptest! {
        /// However the stream is cut into reads: no byte is dropped or reordered, and the
        /// noise is the expected sequence exactly when the stream starts with it.
        #[test]
        fn the_split_does_not_depend_on_how_the_stream_is_cut(
            stream in any_stream(),
            cuts in proptest::collection::vec(0usize..12, 0..24),
        ) {
            let (noise, output) = run(&stream, &cuts);
            if let Some(rest) = stream.strip_prefix(NOISE) {
                prop_assert_eq!(noise, NOISE);
                prop_assert_eq!(output, rest);
            } else {
                prop_assert!(noise.is_empty());
                prop_assert_eq!(output, stream);
            }
        }
    }
}
