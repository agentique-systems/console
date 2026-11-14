//! Property tests for segmentation under arbitrary marker/output interleavings (spec §14.1
//! "Property-based: segmentation state machine under random marker/byte interleavings").
//!
//! The per-step invariants (every action applies, the document validates, one output is
//! routed by exactly one action to the active region) are checked by `Rig::feed`.

mod common;

use std::collections::{HashMap, HashSet};

use common::Rig;
use console_blocks::{
    BlockEntry, MarkerKind, SegAction, SegDiagnostic, SegInput, SegLimits, SegPhase, ShellMarker,
};
use console_domain::{BlockId, BlockKind, BlockLifecycle, ExitInfo, Trust};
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

/// Payloads: plain, with control characters, non-ASCII, and longer than the small limits.
fn payload() -> impl Strategy<Value = String> {
    prop_oneof![
        3 => "[a-z /.-]{0,12}",
        2 => "[a-z\\x00-\\x1f\\x7f]{0,16}",
        1 => "[a-zé漢\u{1F600}\u{85}]{0,12}",
        1 => "[a-z]{30,60}",
    ]
}

fn marker_kind() -> impl Strategy<Value = MarkerKind> {
    prop_oneof![
        4 => Just(MarkerKind::PromptStart),
        2 => Just(MarkerKind::InputStart),
        4 => Just(MarkerKind::OutputStart),
        4 => proptest::option::of(-2i32..4).prop_map(|exit| MarkerKind::CommandEnd { exit }),
        2 => payload().prop_map(MarkerKind::CommandLine),
        2 => payload().prop_map(MarkerKind::Cwd),
    ]
}

fn marker() -> impl Strategy<Value = SegInput> {
    (marker_kind(), aid(), any::<bool>())
        .prop_map(|(kind, aid, verified)| SegInput::Marker(ShellMarker { kind, aid, verified }))
}

fn input() -> impl Strategy<Value = SegInput> {
    prop_oneof![
        24 => (0usize..300, any::<bool>())
            .prop_map(|(len, cursor_at_line_start)| SegInput::Output { len, cursor_at_line_start }),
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

/// An independent statement of spec §5.4 rule 5: control characters removed, at most
/// `max_bytes` bytes kept, cut at a character boundary. Returns the text and whether it
/// differs from what was sent.
fn expected_payload(raw: &str, max_bytes: usize) -> (String, bool) {
    let visible: String = raw.chars().filter(|c| !c.is_control()).collect();
    let mut end = visible.len().min(max_bytes);
    while !visible.is_char_boundary(end) {
        end -= 1;
    }
    let kept = visible[..end].to_owned();
    let lossy = kept != raw;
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
            MarkerKind::CommandLine(raw) => {
                let (text, lossy) = expected_payload(raw, limits.max_payload_bytes);
                self.command_lines.insert((text, lossy, marker.verified));
            }
            MarkerKind::Cwd(raw) => {
                // A cwd that does not fit is dropped, never truncated.
                let (path, _) = expected_payload(raw, usize::MAX);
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
/// (attribution without `aid` downgrades, spec §5.4 rule 3).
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

// ---- driver -----------------------------------------------------------------------------------

/// Feeds `inputs`, then ends the session, checking every required property on the way.
fn run(limits: SegLimits, inputs: Vec<SegInput>) -> Result<(), TestCaseError> {
    let mut rig = Rig::with_limits(limits);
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

        let actions = rig.feed(input);

        // Trust never upgrades (spec §5.4 rule 2, ADR-008): whatever an unverified marker
        // opens or sets is labelled unverified, in any interleaving with verified markers.
        if is_unverified_marker {
            for action in &actions {
                match action {
                    SegAction::OpenBlock { trust, .. }
                    | SegAction::SetCommandMeta { trust, .. } => {
                        prop_assert_eq!(*trust, Trust::Unverified, "{:?}", action);
                    }
                    _ => {}
                }
            }
        }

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
                prop_assert!(!command.value.chars().any(char::is_control));
                prop_assert!(!command.value.is_empty());
            }
            if let Some(cwd) = &record.cwd {
                prop_assert!(carried(&fed.cwds, &cwd.value, cwd.trust), "cwd {:?} never fed", cwd);
                prop_assert!(cwd.value.len() <= limits.max_payload_bytes);
                prop_assert!(!cwd.value.chars().any(char::is_control));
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
    prop_assert!(rig.doc.active_region().is_none());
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
        if entry.envelope.kind == BlockKind::Command {
            prop_assert_eq!(routed, 0, "command blocks hold no bytes themselves");
        }
    }
    // Each region is one contiguous run of the stream: once routing moves on from a block,
    // it never comes back, except across an alt-screen stretch.
    let mut finished_targets = HashSet::new();
    let mut previous: Option<BlockId> = None;
    for block in rig.routes.iter().filter_map(|(target, _)| *target) {
        if previous != Some(block) {
            prop_assert!(!finished_targets.contains(&block), "routing returned to a block");
            if let Some(previous) = previous {
                finished_targets.insert(previous);
            }
            previous = Some(block);
        }
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, ..ProptestConfig::default() })]

    /// The brief's five properties, for arbitrary interleavings of outputs, markers (valid
    /// and invalid, verified and not, with and without `aid`), alt-screen toggles, clears,
    /// idle timeouts, and session ends, under default limits.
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
    /// exactly the metadata and bytes that were sent (spec §5.4 states, rule 6).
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
            if *send_b {
                mark(&mut rig, MarkerKind::InputStart);
            }
            rig.output(*typed);
            if let Some(line) = line {
                mark(&mut rig, MarkerKind::CommandLine(line.clone()));
            }
            mark(&mut rig, MarkerKind::OutputStart);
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
            prop_assert_eq!(prompt_block.output_bytes, (*prompt + *typed) as u64);
            prop_assert_eq!(output.output_bytes, chunks.iter().sum::<usize>() as u64);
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
}

/// The oracle itself, pinned on fixed cases so that it cannot drift with the implementation.
#[test]
fn the_payload_oracle_matches_spec_rule_5() {
    assert_eq!(expected_payload("ls -la", 4096), ("ls -la".to_owned(), false));
    assert_eq!(expected_payload("a\x1bb\n", 4096), ("ab".to_owned(), true));
    assert_eq!(expected_payload("abcdef", 4), ("abcd".to_owned(), true));
    assert_eq!(expected_payload("ééé", 5), ("éé".to_owned(), true));
    assert_eq!(expected_payload("", 4), (String::new(), false));
}
