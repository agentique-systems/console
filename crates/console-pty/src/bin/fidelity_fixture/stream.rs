//! The volume stream of the ConPTY fidelity suite (spec §5.2 "bytes are processed strictly in
//! order", §5.8 MUST 2, §19.2 Spike E part 1): plain text lines with kernel-marker candidates at
//! deterministic positions, cut into console writes of varying size.
//!
//! The fixture writes the stream and the test regenerates it from the same seed, so the test
//! knows every byte and every marker position without the stream crossing a file or pipe.

/// A generated stream and how it is cut into console writes.
pub struct Stream {
    /// Every byte the program writes, in order.
    pub data: Vec<u8>,
    /// Lengths of the console writes; they add up to `data.len()`.
    pub writes: Vec<usize>,
    /// Where each marker is in `data`, as `start..end`, in stream order. Read by the test
    /// that checks the stream, not by the fixture that writes it.
    #[allow(dead_code)]
    pub markers: Vec<std::ops::Range<usize>>,
}

/// The private OSC number used for marker candidates throughout the suite.
pub const MARKER_INTRO: &[u8] = b"\x1b]7717;";

/// A small deterministic generator (xorshift64*), so that the fixture and the test agree on
/// every byte without a dependency.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Rng {
        Rng(seed.max(1))
    }

    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    /// A value in `0..n` (`n > 0`).
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// Payload lengths the markers cycle through (bytes after `OSC 7717 ;`).
const PAYLOADS: [usize; 5] = [16, 64, 256, 1024, 4096];

/// Generates at least `total` bytes of text lines of 0 to 78 printable characters, each ended
/// by CR LF, with a marker every 8 to 64 KiB, placed anywhere inside a line (at its start, in
/// its middle, or just before its CR LF). Markers alternate between the ST and the BEL
/// terminator. Writes are 1 to 64 KiB long, and one in eight is 1 to 16 bytes long, so that
/// write boundaries fall everywhere, also inside markers.
pub fn generate(seed: u64, total: usize) -> Stream {
    let mut rng = Rng::new(seed);
    let mut data = Vec::with_capacity(total + 8192);
    let mut markers = Vec::new();
    let mut next_marker = 8192 + rng.below(56 * 1024) as usize;
    while data.len() < total {
        let len = rng.below(79) as usize;
        let line: Vec<u8> = (0..len).map(|_| b' ' + rng.below(95) as u8).collect();
        if data.len() + len >= next_marker {
            let at = rng.below(len as u64 + 1) as usize;
            data.extend_from_slice(&line[..at]);
            let start = data.len();
            let index = markers.len();
            data.extend_from_slice(MARKER_INTRO);
            let payload = PAYLOADS[index % PAYLOADS.len()];
            let mut body = format!("v{index:06};").into_bytes();
            while body.len() < payload {
                body.push(b"0123456789abcdef"[rng.below(16) as usize]);
            }
            body.truncate(payload);
            data.extend_from_slice(&body);
            data.extend_from_slice(if index % 2 == 0 { b"\x1b\\" } else { b"\x07" });
            markers.push(start..data.len());
            data.extend_from_slice(&line[at..]);
            next_marker = data.len() + 8192 + rng.below(56 * 1024) as usize;
        } else {
            data.extend_from_slice(&line);
        }
        data.extend_from_slice(b"\r\n");
    }
    let mut writes = Vec::new();
    let mut left = data.len();
    while left > 0 {
        let size = if rng.below(8) == 0 {
            1 + rng.below(16) as usize
        } else {
            1 + rng.below(64 * 1024) as usize
        };
        let size = size.min(left);
        writes.push(size);
        left -= size;
    }
    Stream { data, writes, markers }
}
