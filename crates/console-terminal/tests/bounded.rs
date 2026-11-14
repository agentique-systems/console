//! Pathological output must not cause unbounded allocation (spec §5.6).
//!
//! This is a separate test binary because it installs a counting global allocator. Run it
//! with `cargo nextest`, which gives every test its own process; the counters are global. It measures
//! the Rust heap, so it covers the `alacritty` backend and the scanner; a native backend
//! allocates outside of it.

#![cfg(feature = "alacritty")]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use console_terminal::{AlacrittyScreen, MarkerScanner, ScreenOptions, VtScreen};

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

fn grew(bytes: usize) {
    let live = LIVE.fetch_add(bytes, Ordering::Relaxed) + bytes;
    PEAK.fetch_max(live, Ordering::Relaxed);
}

// SAFETY: every method forwards to `System` with the caller's arguments unchanged and only
// adds bookkeeping, so the `GlobalAlloc` contract is upheld by `System`.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller upholds the contract of `GlobalAlloc::alloc`.
        let pointer = unsafe { System.alloc(layout) };
        if !pointer.is_null() {
            grew(layout.size());
        }
        pointer
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        // SAFETY: the caller upholds the contract of `GlobalAlloc::dealloc`.
        unsafe { System.dealloc(pointer, layout) };
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: the caller upholds the contract of `GlobalAlloc::realloc`.
        let new_pointer = unsafe { System.realloc(pointer, layout, new_size) };
        if !new_pointer.is_null() {
            LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
            grew(new_size);
        }
        new_pointer
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const MIB: usize = 1024 * 1024;

/// Runs `flood` and returns by how much the peak of live heap bytes rose above the level
/// before it.
fn peak_growth(flood: impl FnOnce()) -> usize {
    let before = LIVE.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    flood();
    PEAK.load(Ordering::Relaxed).saturating_sub(before)
}

fn new_screen() -> AlacrittyScreen {
    AlacrittyScreen::new(80, 24, ScreenOptions::default()).expect("the backend creates a screen")
}

/// Feeds `total` bytes produced by repeating `pattern`, in 64 KiB pieces, harvesting after
/// each piece like the daemon does.
fn flood(screen: &mut AlacrittyScreen, pattern: &[u8], total: usize) {
    let block: Vec<u8> = pattern.iter().copied().cycle().take(64 * 1024).collect();
    let block = &block[..block.len() - block.len() % pattern.len()];
    let mut fed = 0;
    while fed < total {
        screen.feed(block);
        drop(screen.take_scrolled_rows());
        drop(screen.take_replies());
        fed += block.len();
    }
}

#[test]
fn unterminated_osc_string_is_bounded() {
    let mut screen = new_screen();
    screen.feed(b"warm up\r\n");
    let growth = peak_growth(|| {
        screen.feed(b"\x1b]0;");
        flood(&mut screen, b"x", 48 * MIB);
    });
    assert!(growth < 4 * MIB, "a 48 MiB OSC string grew the heap by {growth} bytes");
    screen.feed(b"\x07visible");
    assert_eq!(screen.row(1).text, "visible");
}

#[test]
fn combining_mark_flood_is_bounded() {
    let mut screen = new_screen();
    screen.feed(b"warm up\r\na");
    let growth = peak_growth(|| flood(&mut screen, "\u{301}".as_bytes(), 16 * MIB));
    assert!(growth < MIB, "8 million combining marks grew the heap by {growth} bytes");
}

#[test]
fn newline_flood_is_bounded() {
    let mut screen = new_screen();
    screen.feed(b"warm up\r\n");
    let growth = peak_growth(|| flood(&mut screen, b"\n", 2 * MIB));
    // One 64 KiB piece of line feeds scrolls 65,536 rows; they are harvested as empty rows and
    // dropped by the caller. Nothing accumulates across pieces.
    assert!(growth < 24 * MIB, "2 million line feeds grew the heap by {growth} bytes");
}

#[test]
fn scroll_up_flood_is_bounded() {
    let mut screen = new_screen();
    screen.feed(b"warm up\r\n");
    // `CSI 9999 S` scrolls a whole screen with seven bytes.
    let growth = peak_growth(|| flood(&mut screen, b"\x1b[9999S", MIB));
    assert!(growth < 64 * MIB, "a scroll-up flood grew the heap by {growth} bytes");
}

#[test]
fn title_stack_and_hyperlink_floods_are_bounded() {
    let mut screen = new_screen();
    screen.feed(b"warm up\r\n");
    let growth = peak_growth(|| {
        // A long title pushed on the title stack over and over.
        let mut title = b"\x1b]2;".to_vec();
        title.extend(std::iter::repeat_n(b't', 20_000));
        title.extend_from_slice(b"\x07\x1b[22;0t");
        for _ in 0..5000 {
            screen.feed(&title);
        }
        // A very long hyperlink target on every cell.
        let mut link = b"\x1b]8;;http://example.com/".to_vec();
        link.extend(std::iter::repeat_n(b'a', 20_000));
        link.extend_from_slice(b"\x1b\\x");
        for _ in 0..3000 {
            screen.feed(&link);
            drop(screen.take_scrolled_rows());
        }
    });
    assert!(growth < 16 * MIB, "title and hyperlink floods grew the heap by {growth} bytes");
}

#[test]
fn scanner_holds_at_most_its_limit() {
    let mut scanner = MarkerScanner::default();
    let block = vec![b'x'; 64 * 1024];
    let growth = peak_growth(|| {
        assert_eq!(scanner.feed(b"\x1b_G").count(), 0);
        for _ in 0..512 {
            assert_eq!(scanner.feed(&block).count(), 0);
        }
    });
    assert!(growth < 64 * 1024, "a 32 MiB APC grew the scanner by {growth} bytes");
}

// ---------------------------------------------------------------------------------------------
// The library without the adapter. These tests pin the upstream behaviour that the limits in
// `src/alacritty.rs` exist for (ADR-011). When one fails, the library changed and the
// corresponding limit can be reconsidered.
// ---------------------------------------------------------------------------------------------

mod upstream {
    use alacritty_terminal::Term;
    use alacritty_terminal::event::VoidListener;
    use alacritty_terminal::grid::Dimensions;
    use alacritty_terminal::term::Config;
    use alacritty_terminal::vte::ansi::Processor;

    use super::{MIB, peak_growth};

    struct Size;

    impl Dimensions for Size {
        fn total_lines(&self) -> usize {
            24
        }

        fn screen_lines(&self) -> usize {
            24
        }

        fn columns(&self) -> usize {
            80
        }
    }

    fn feed_repeated(
        term: &mut Term<VoidListener>,
        parser: &mut Processor,
        pattern: &[u8],
        total: usize,
    ) {
        let block: Vec<u8> = pattern.iter().copied().cycle().take(64 * 1024).collect();
        let block = &block[..block.len() - block.len() % pattern.len()];
        let mut fed = 0;
        while fed < total {
            parser.advance(term, block);
            fed += block.len();
        }
    }

    #[test]
    fn parser_reserves_two_mebibytes_for_synchronized_updates() {
        let mut parser = None;
        let growth = peak_growth(|| {
            parser = Some(Processor::<alacritty_terminal::vte::ansi::StdSyncHandler>::new())
        });
        assert!(growth >= 2 * MIB, "a new parser allocated {growth} bytes");
        drop(parser);
    }

    #[test]
    fn osc_string_grows_without_limit() {
        let mut term = Term::new(Config::default(), &Size, VoidListener);
        let mut parser: Processor = Processor::new();
        let growth = peak_growth(|| {
            parser.advance(&mut term, b"\x1b]0;");
            feed_repeated(&mut term, &mut parser, b"x", 8 * MIB);
        });
        assert!(growth >= 8 * MIB, "an 8 MiB OSC string grew the heap by only {growth} bytes");
    }

    #[test]
    fn zero_width_characters_grow_one_cell_without_limit() {
        let mut term = Term::new(Config::default(), &Size, VoidListener);
        let mut parser: Processor = Processor::new();
        parser.advance(&mut term, b"a");
        let growth = peak_growth(|| {
            feed_repeated(&mut term, &mut parser, "\u{301}".as_bytes(), 2 * MIB);
        });
        // One million combining marks of four bytes each in a single cell.
        assert!(growth >= 4 * MIB, "a combining-mark flood grew the heap by only {growth} bytes");
    }
}
