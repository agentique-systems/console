//! Property tests for segmentation under arbitrary marker/output interleavings (spec §14.1
//! "Property-based: segmentation state machine under random marker/byte interleavings").
//!
//! The per-step invariants (every action applies, the document validates, one output is
//! routed by exactly one action to the innermost open region, an unverified marker touches
//! no verified block) are checked by `Rig::feed`.

mod common;

use std::collections::{HashMap, HashSet};

use common::Rig;
use console_blocks::{
    BlockEntry, MarkerKind, SegAction, SegDiagnostic, SegInput, SegLimits, SegPhase, ShellMarker,
};
use console_domain::{BlockId, BlockKind, BlockLifecycle, DocumentId, ExitInfo, ResourceId, Trust};
use proptest::prelude::*;

// ---- generators -------------------------------------------------------------------------------

fn aid() -> impl Strategy<Value = Option<String>> {
    prop_oneof![
        4 => Just(None),
        3 => Just(Some("a".to_owned())),
        2 => Just(Some("b".to_owned())),
        1 => Just(Some("c".to_owned())),
        1 => Just(Some(String::new())),
        1 => Just(Some("an-aid-that-is-too-long".to_owned())),
    ]
}

/// Payloads: plain, with control characters (line feeds, tabs, CR LF among them), non-ASCII,
/// and longer than the small limits.
fn payload() -> impl Strategy<Value = String> {
    prop_oneof![
        3 => "[a-z /.-]{0,12}",
        2 => "[a-z\\x00-\\x1f\\x7f]{0,16}",
        2 => "([a-z]{0,3}(\r\n|\n|\t|\r|\x1b)){0,5}[a-z]{0,3}",
        1 => "[a-zé漢\u{1F600}\u{85}]{0,12}",
        1 => "[a-z]{30,60}",
    ]
}

fn marker_kind() -> impl Strategy<Value = MarkerKind> {
    prop_oneof![
        8 => Just(MarkerKind::PromptStart),
        3 => Just(MarkerKind::InputStart { prompt_level: false }),
        2 => Just(MarkerKind::InputStart { prompt_level: true }),
        8 => Just(MarkerKind::OutputStart),
        8 => proptest::option::of(-2i32..4).prop_map(|exit| MarkerKind::CommandEnd { exit }),
        4 => (payload(), proptest::bool::weighted(0.2))
            .prop_map(|(text, truncated)| MarkerKind::CommandLine { text, truncated }),
        4 => payload().prop_map(MarkerKind::Cwd),
    ]
}

fn marker() -> impl Strategy<Value = SegInput> {
    (marker_kind(), aid(), any::<bool>())
        .prop_map(|(kind, aid, verified)| SegInput::Marker(ShellMarker { kind, aid, verified }))
}

fn input() -> impl Strategy<Value = SegInput> {
    prop_oneof![
        24 => (0usize..300, any::<bool>(), proptest::bool::weighted(0.8)).prop_map(
            |(len, cursor_at_line_start, draws)| SegInput::Output {
                len,
                cursor_at_line_start,
                draws
            }
        ),
        40 => marker(),
        4 => any::<bool>().prop_map(|entered| SegInput::AltScreen { entered }),
        4 => any::<bool>().prop_map(|scrollback| SegInput::Clear { scrollback }),
        2 => Just(SegInput::IdleTimeout),
        1 => Just(SegInput::SessionEnded),
    ]
}

fn limits() -> impl Strategy<Value = SegLimits> {
    (prop_oneof![Just(8usize), Just(32), Just(4096)], 0usize..5, prop_oneof![Just(1usize), Just(8)])
        .prop_map(|(max_payload_bytes, max_nesting_depth, max_aid_bytes)| SegLimits {
            max_payload_bytes,
            max_nesting_depth,
            max_aid_bytes,
        })
}

// ---- oracle -----------------------------------------------------------------------------------

/// An independent statement of spec §5.4 rule 5 as refined by ADR-021 §4. Returns the text
/// that may be kept and whether keeping it lost anything.
///
/// A path loses every control character. Command text keeps line feed and tab, and CR LF
/// counts as a line feed. At most `max_bytes` bytes are kept, cut at a character boundary.
fn expected_payload(raw: &str, max_bytes: usize, command_text: bool) -> (String, bool) {
    let normalized = if command_text { raw.replace("\r\n", "\n") } else { raw.to_owned() };
    let visible: String = normalized
        .chars()
        .filter(|c| !c.is_control() || (command_text && matches!(c, '\n' | '\t')))
        .collect();
    let mut end = visible.len().min(max_bytes);
    while !visible.is_char_boundary(end) {
        end -= 1;
    }
    let kept = visible[..end].to_owned();
    let lossy = kept != normalized;
    (kept, lossy)
}

/// What the markers fed so far could legitimately have put into command metadata.
#[derive(Default)]
struct Fed {
    /// (text, lossy, verified)
    command_lines: HashSet<(String, bool, bool)>,
    /// (path, verified)
    cwds: HashSet<(String, bool)>,
    /// (code, verified)
    exits: HashSet<(i32, bool)>,
}

impl Fed {
    fn record(&mut self, input: &SegInput, limits: SegLimits) {
        let SegInput::Marker(marker) = input else { return };
        match &marker.kind {
            MarkerKind::CommandLine { text, truncated } => {
                let (text, lossy) = expected_payload(text, limits.max_payload_bytes, true);
                self.command_lines.insert((text, lossy || *truncated, marker.verified));
            }
            MarkerKind::Cwd(raw) => {
                // A cwd that does not fit is dropped, never truncated.
                let (path, _) = expected_payload(raw, usize::MAX, false);
                if path.len() <= limits.max_payload_bytes {
                    self.cwds.insert((path, marker.verified));
                }
            }
            MarkerKind::CommandEnd { exit: Some(code) } => {
                self.exits.insert((*code, marker.verified));
            }
            _ => {}
        }
    }
}

/// A `Verified` label needs a verified marker; an `Unverified` one may come from either
/// (a guessed attribution downgrades, spec §5.4 rule 3).
fn carried<T: Clone + Eq + std::hash::Hash>(
    fed: &HashSet<(T, bool)>,
    value: &T,
    trust: Trust,
) -> bool {
    match trust {
        Trust::Verified => fed.contains(&(value.clone(), true)),
        Trust::Unverified => {
            fed.contains(&(value.clone(), true)) || fed.contains(&(value.clone(), false))
        }
    }
}

/// Everything about the verified commands of a document that markers decide: lifecycle,
/// metadata with labels, and which verified command each one nests under. Byte counts and
/// ids are left out on purpose.
#[derive(Debug, PartialEq, Eq)]
struct VerifiedCommand {
    lifecycle: BlockLifecycle,
    command: Option<(String, Trust, bool)>,
    cwd: Option<(String, Trust)>,
    exit: Option<(ExitInfo, Trust)>,
    /// Position of the parent among the verified commands, if it has a parent.
    parent: Option<usize>,
}

fn verified_commands(rig: &Rig) -> Vec<VerifiedCommand> {
    let verified: Vec<&BlockEntry> = rig
        .doc
        .blocks()
        .filter(|entry| {
            entry.envelope.kind == BlockKind::Command && entry.envelope.trust == Trust::Verified
        })
        .collect();
    verified
        .iter()
        .map(|entry| {
            let record = entry.command.as_ref().expect("a command block has a record");
            VerifiedCommand {
                lifecycle: entry.envelope.lifecycle,
                command: record
                    .command
                    .as_ref()
                    .map(|c| (c.value.clone(), c.trust, record.command_lossy)),
                cwd: record.cwd.as_ref().map(|c| (c.value.clone(), c.trust)),
                exit: record.exit.map(|e| (e.value, e.trust)),
                parent: entry.envelope.parent.map(|parent| {
                    verified
                        .iter()
                        .position(|other| other.envelope.id == parent)
                        .expect("a verified command nests under a verified command")
                }),
            }
        })
        .collect()
}

// ---- driver -----------------------------------------------------------------------------------

/// Feeds `inputs`, then ends the session, checking every required property on the way.
fn run(limits: SegLimits, inputs: Vec<SegInput>) -> Result<(), TestCaseError> {
    let mut rig = Rig::with_limits(limits);
    // The same session with every open-channel marker removed (ADR-021 §1).
    let mut shadow = Rig::with_limits(limits);
    let mut fed = Fed::default();
    let mut expected_route_lengths = Vec::new();
    // Blocks as they were when they closed: a closed block never changes again.
    let mut closed: HashMap<BlockId, BlockEntry> = HashMap::new();
    let mut trust_at_open: HashMap<BlockId, Trust> = HashMap::new();
    let depth_limit = limits.max_nesting_depth.max(1);

    for input in inputs.into_iter().chain([SegInput::SessionEnded]) {
        fed.record(&input, limits);
        if let SegInput::Output { len, .. } = input
            && len > 0
        {
            expected_route_lengths.push(len);
        }
        let is_marker = matches!(input, SegInput::Marker(_));
        let is_unverified_marker = matches!(&input, SegInput::Marker(marker) if !marker.verified);
        if !is_unverified_marker {
            shadow.feed(input.clone());
        }

        let actions = rig.feed(input);

        // ADR-021 §1: unverified markers never affect verified structure. Whatever the
        // open channel sends, in any interleaving, the verified commands (lifecycle, exit
        // code, command text, cwd, labels, nesting) are exactly what they would be had the
        // open channel been silent: nothing verified is closed, interrupted, evicted, or
        // relabelled by it, not even through the nesting bound.
        prop_assert_eq!(verified_commands(&rig), verified_commands(&shadow));

        // Bounded state.
        prop_assert!(rig.seg.state().depth <= depth_limit);

        // An ignored marker changes nothing: a diagnostic about an ignored marker comes
        // alone.
        if is_marker
            && actions.iter().any(|action| {
                matches!(action, SegAction::Diagnostic(SegDiagnostic::MarkerIgnored { .. }))
            })
        {
            prop_assert_eq!(actions.len(), 1, "{:?}", actions);
        }

        for entry in rig.doc.blocks() {
            let id = entry.envelope.id;
            // Lifecycles only move forward, and closed blocks are immutable: no output,
            // no second close, no metadata change.
            if let Some(snapshot) = closed.get(&id) {
                prop_assert_eq!(entry, snapshot, "a closed block changed");
            } else if entry.envelope.lifecycle.is_closed() {
                closed.insert(id, entry.clone());
            }
            // The trust label of a block never changes after it opens.
            let opened_with = *trust_at_open.entry(id).or_insert(entry.envelope.trust);
            prop_assert_eq!(entry.envelope.trust, opened_with);
            // Bounded nesting.
            prop_assert!(rig.depth_of(id) <= depth_limit);
        }
        // Nothing is ever removed from the document.
        prop_assert!(closed.keys().all(|id| rig.doc.get(*id).is_some()));

        // No inference (spec §5.4 rule 6): metadata only from markers, with honest labels.
        for entry in rig.doc.blocks() {
            let Some(record) = &entry.command else { continue };
            if let Some(command) = &record.command {
                let found = match command.trust {
                    Trust::Verified => fed.command_lines.contains(&(
                        command.value.clone(),
                        record.command_lossy,
                        true,
                    )),
                    Trust::Unverified => [true, false].into_iter().any(|verified| {
                        fed.command_lines.contains(&(
                            command.value.clone(),
                            record.command_lossy,
                            verified,
                        ))
                    }),
                };
                prop_assert!(found, "command text {:?} was never fed", command);
                prop_assert!(command.value.len() <= limits.max_payload_bytes);
                prop_assert!(
                    !command.value.chars().any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
                );
                prop_assert!(!command.value.is_empty());
            }
            if let Some(cwd) = &record.cwd {
                prop_assert!(carried(&fed.cwds, &cwd.value, cwd.trust), "cwd {:?} never fed", cwd);
                prop_assert!(cwd.value.len() <= limits.max_payload_bytes);
                prop_assert!(!cwd.value.chars().any(char::is_control));
            }
            // A verified block holds nothing the open channel sent, and the other way
            // round: a shell on the open channel never holds a verified value.
            if entry.envelope.trust == Trust::Unverified {
                prop_assert!(record.command.as_ref().is_none_or(|c| c.trust == Trust::Unverified));
                prop_assert!(record.cwd.as_ref().is_none_or(|c| c.trust == Trust::Unverified));
                prop_assert!(record.exit.is_none_or(|e| e.trust == Trust::Unverified));
            }
            match record.exit {
                Some(exit) => {
                    if let ExitInfo::Code(code) = exit.value {
                        prop_assert!(
                            carried(&fed.exits, &code, exit.trust),
                            "exit code {:?} was never fed",
                            exit
                        );
                        // A code only comes with a clean end.
                        prop_assert_ne!(entry.envelope.lifecycle, BlockLifecycle::Interrupted);
                    }
                }
                None => prop_assert_eq!(entry.envelope.lifecycle, BlockLifecycle::Active),
            }
        }
    }

    // The session ended: every block is closed and the machine is back at the start.
    for entry in rig.doc.blocks() {
        prop_assert!(entry.envelope.lifecycle.is_closed(), "left open: {:?}", entry.envelope);
    }
    prop_assert!(rig.doc.innermost_region().is_none());
    prop_assert!(rig.doc.alt_screen().is_none());
    prop_assert_eq!(rig.seg.state().phase, SegPhase::NotIntegrated);
    prop_assert_eq!(rig.seg.state().depth, 0);

    // Every output byte was routed exactly once, in order: the routing actions, in order,
    // carry exactly the lengths of the outputs, in order, and the document holds them all.
    let routed_lengths: Vec<usize> = rig.routes.iter().map(|(_, len)| *len).collect();
    prop_assert_eq!(routed_lengths, expected_route_lengths);
    prop_assert_eq!(rig.routed_bytes(), rig.fed_bytes);
    let mut per_block: HashMap<BlockId, u64> = HashMap::new();
    for (target, len) in &rig.routes {
        if let Some(block) = target {
            *per_block.entry(*block).or_default() += *len as u64;
        }
    }
    for entry in rig.doc.blocks() {
        let routed = per_block.get(&entry.envelope.id).copied().unwrap_or(0);
        prop_assert_eq!(entry.output_bytes, routed);
        match entry.envelope.kind {
            BlockKind::Command => {
                prop_assert_eq!(routed, 0, "command blocks hold no bytes themselves");
            }
            // ADR-021 §5: prompt and generic blocks exist only once they hold something.
            BlockKind::Prompt | BlockKind::GenericOutput => {
                prop_assert!(routed > 0, "an empty {:?} block was kept", entry.envelope.kind);
            }
            _ => {}
        }
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, ..ProptestConfig::default() })]

    /// The brief's five properties and ADR-021 §1, for arbitrary interleavings of outputs,
    /// markers (valid and invalid, verified and not, with and without `aid`), alt-screen
    /// toggles, clears, idle timeouts, and session ends, under default limits.
    #[test]
    fn arbitrary_interleavings_keep_every_invariant(
        inputs in proptest::collection::vec(input(), 0..120),
    ) {
        run(SegLimits::default(), inputs)?;
    }

    /// The same under tight limits: small payloads, shallow nesting, short `aid`s.
    #[test]
    fn arbitrary_interleavings_keep_every_invariant_under_tight_limits(
        limits in limits(),
        inputs in proptest::collection::vec(input(), 0..120),
    ) {
        run(limits, inputs)?;
    }

    /// Marker-heavy streams reach deep, unusual states.
    #[test]
    fn marker_storms_keep_every_invariant(
        limits in limits(),
        inputs in proptest::collection::vec(
            prop_oneof![6 => marker(), 1 => input()],
            0..200,
        ),
    ) {
        run(limits, inputs)?;
    }

    /// Without markers nothing but generic output exists (spec §5.4 "NotIntegrated", §4.6).
    #[test]
    fn without_markers_everything_is_generic_output(
        inputs in proptest::collection::vec(
            input().prop_filter("no markers", |input| !matches!(input, SegInput::Marker(_))),
            0..80,
        ),
    ) {
        let mut rig = Rig::new();
        for input in inputs {
            rig.feed(input);
            prop_assert_eq!(rig.phase(), SegPhase::NotIntegrated);
        }
        for entry in rig.doc.blocks() {
            prop_assert_eq!(entry.envelope.kind, BlockKind::GenericOutput);
            prop_assert_eq!(entry.envelope.trust, Trust::Unverified);
            prop_assert_eq!(entry.envelope.parent, None);
            prop_assert!(entry.command.is_none());
            prop_assert!(entry.output_bytes > 0, "no empty blocks");
        }
        prop_assert_eq!(rig.routed_bytes(), rig.fed_bytes);
    }

    /// Well-formed cycles from one shell give exactly one finished command per cycle, with
    /// exactly the metadata and bytes that were sent (spec §5.4 states, rule 6). A
    /// prompt-level shell (ADR-021 §2) gets the same shape from `A`, `B`, `D`.
    #[test]
    fn well_formed_cycles_produce_one_command_each(
        cycles in proptest::collection::vec(
            (
                1usize..40,                              // prompt text
                any::<bool>(),                           // send B
                0usize..40,                              // typed input
                proptest::option::of("[a-z ]{1,12}"),    // command line
                proptest::collection::vec(1usize..500, 0..4), // output chunks
                proptest::option::of(0i32..3),           // exit code
                0usize..20,                              // output after D
            ),
            1..12,
        ),
        aid in proptest::option::of("[0-9]{1,5}"),
        verified in any::<bool>(),
        prompt_level in any::<bool>(),
    ) {
        let mut rig = Rig::new();
        let trust = if verified { Trust::Verified } else { Trust::Unverified };
        let mark = |rig: &mut Rig, kind: MarkerKind| {
            rig.feed(SegInput::Marker(ShellMarker { kind, aid: aid.clone(), verified }))
        };
        let mut expected_kinds = Vec::new();
        for (prompt, send_b, typed, line, chunks, exit, after) in &cycles {
            mark(&mut rig, MarkerKind::PromptStart);
            rig.output_mid_line(*prompt);
            if let Some(line) = line {
                let kind = MarkerKind::CommandLine { text: line.clone(), truncated: false };
                mark(&mut rig, kind);
            }
            if prompt_level {
                // `B` starts the command; the typed line is echoed into its region.
                mark(&mut rig, MarkerKind::InputStart { prompt_level: true });
                rig.output(*typed);
            } else {
                if *send_b {
                    mark(&mut rig, MarkerKind::InputStart { prompt_level: false });
                }
                rig.output(*typed);
                mark(&mut rig, MarkerKind::OutputStart);
            }
            for chunk in chunks {
                rig.output(*chunk);
            }
            mark(&mut rig, MarkerKind::CommandEnd { exit: *exit });
            rig.output(*after);
            expected_kinds.extend([BlockKind::Prompt, BlockKind::Command, BlockKind::TerminalOutput]);
            if *after > 0 {
                expected_kinds.push(BlockKind::GenericOutput);
            }
        }
        prop_assert_eq!(rig.kinds(), expected_kinds);

        let blocks = rig.blocks();
        let mut next = 0;
        for (prompt, _, typed, line, chunks, exit, after) in &cycles {
            let (prompt_block, command, output) = (&blocks[next], &blocks[next + 1], &blocks[next + 2]);
            next += 3;
            let chunk_bytes = chunks.iter().sum::<usize>();
            let (prompt_bytes, output_bytes) = if prompt_level {
                (*prompt, *typed + chunk_bytes)
            } else {
                (*prompt + *typed, chunk_bytes)
            };
            prop_assert_eq!(prompt_block.output_bytes, prompt_bytes as u64);
            prop_assert_eq!(output.output_bytes, output_bytes as u64);
            prop_assert_eq!(output.envelope.parent, Some(command.envelope.id));
            prop_assert_eq!(command.envelope.parent, None);
            for entry in [prompt_block, command, output] {
                prop_assert_eq!(entry.envelope.lifecycle, BlockLifecycle::Finished);
                prop_assert_eq!(entry.envelope.trust, trust);
            }
            let record = command.command.clone().unwrap();
            prop_assert_eq!(record.command.as_ref().map(|c| &c.value), line.as_ref());
            prop_assert_eq!(record.command.as_ref().map(|c| c.trust), line.as_ref().map(|_| trust));
            prop_assert!(!record.command_lossy);
            prop_assert_eq!(record.cwd, None);
            let expected_exit = exit.map_or(ExitInfo::Unknown, ExitInfo::Code);
            prop_assert_eq!(record.exit.map(|e| e.value), Some(expected_exit));
            if *after > 0 {
                prop_assert_eq!(blocks[next].output_bytes, *after as u64);
                next += 1;
            }
        }
        prop_assert_eq!(rig.seg.state().depth, 1);
    }

    /// ADR-021 §6: with the same id source, the same inputs give the same actions and the
    /// same document, whatever the inputs are.
    #[test]
    fn a_recorded_session_replays_exactly(
        limits in limits(),
        inputs in proptest::collection::vec(input(), 0..100),
    ) {
        let (document, session) = (DocumentId::new(), ResourceId::new());
        let mut first = Rig::replayable(limits, document, session, 9);
        let mut second = Rig::replayable(limits, document, session, 9);
        for input in inputs {
            first.feed(input.clone());
            second.feed(input);
        }
        prop_assert_eq!(&first.log, &second.log);
        prop_assert_eq!(first.blocks(), second.blocks());
    }
}

/// The oracle itself, pinned on fixed cases so that it cannot drift with the implementation.
#[test]
fn the_payload_oracle_matches_spec_rule_5() {
    let text = |raw, max| expected_payload(raw, max, true);
    let path = |raw, max| expected_payload(raw, max, false);
    assert_eq!(text("ls -la", 4096), ("ls -la".to_owned(), false));
    assert_eq!(text("a\x1bb", 4096), ("ab".to_owned(), true));
    assert_eq!(text("a\nb\tc", 4096), ("a\nb\tc".to_owned(), false));
    assert_eq!(text("a\r\nb", 4096), ("a\nb".to_owned(), false));
    assert_eq!(text("a\rb", 4096), ("ab".to_owned(), true));
    assert_eq!(text("abcdef", 4), ("abcd".to_owned(), true));
    assert_eq!(text("ééé", 5), ("éé".to_owned(), true));
    assert_eq!(text("", 4), (String::new(), false));
    assert_eq!(path("/a\nb\t", 4096), ("/ab".to_owned(), true));
    assert_eq!(path("/srv/app", 4096), ("/srv/app".to_owned(), false));
}
