//! The session runtime over a scripted pseudoterminal: lifecycle, ordered input, size
//! authority and debounce, backpressure, fairness, the security-software fallback, the
//! environment, and the thread account (spec §6.2, §6.3, §6.4, §6.6, §4.5; brief M1-17,
//! required tests 1 and 3 to 11). Nothing here starts a process: every outcome is decided by
//! the script, so every assertion is deterministic.

mod session_util;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use console_blocks::engine::EventKind;
use console_domain::{
    BlockKind, EnvPath, ExecEnv, ExitInfo, ExitStatus, SessionState, Timestamp, Trust,
};
use console_mux::session::{
    ClientId, EngineAccess, EngineCall, FailureReason, InputSeq, IntegrationLevel, LaunchPath,
    PlainReason, READ_CHUNK, SINK_CALL_BUDGET, SessionConfig, SessionError, SessionHandle,
    SessionInfo, SessionRuntime, SessionSink, SessionVerification, ShellAuth, VerificationLoss,
    VerifierFactory, spawn_session,
};
use console_shell::TOKEN_ENV;
use proptest::prelude::*;

use session_util::*;

/// A runtime over a scripted host. The runtime is declared first so that it shuts down
/// before the integration directory goes away.
struct Fixture {
    runtime: SessionRuntime,
    host: FakeHost,
    verifiers: ScriptedFactory,
    dir: tempfile::TempDir,
}

fn fixture_with_env(options: FakeOptions, env: &[(&str, &str)]) -> Fixture {
    fixture_with(options, env, None)
}

/// A fixture whose sessions get their verifier from `factory`, or from the scripted one.
fn fixture_with(
    options: FakeOptions,
    env: &[(&str, &str)],
    factory: Option<Arc<dyn VerifierFactory>>,
) -> Fixture {
    let host = FakeHost::new(options);
    let verifiers = ScriptedFactory::default();
    let factory = factory.unwrap_or_else(|| Arc::new(verifiers.clone()));
    let runtime = fake_runtime(&host, small_env(env), factory);
    let dir = tempfile::Builder::new().prefix("mux-fake-").tempdir().expect("temp dir");
    Fixture { runtime, host, verifiers, dir }
}

fn fixture(options: FakeOptions) -> Fixture {
    fixture_with_env(options, &[("PATH", "nowhere")])
}

impl Fixture {
    fn config(&self, program: &str, args: &[&str]) -> SessionConfig {
        config(&fake_program(program), args, self.dir.path().join("integration"))
    }

    /// Starts a session with a recording sink.
    fn start_with(
        &self,
        config: SessionConfig,
        hook: Option<EngineHook>,
    ) -> (SessionHandle, Recorder) {
        let (sink, recorder) = TestSink::new(&self.host.log);
        let sink = match hook {
            Some(hook) => sink.with_hook(hook),
            None => sink,
        };
        let session = spawn_session(config, Box::new(sink), &self.runtime).expect("spawned");
        (session, recorder)
    }

    /// Starts a plain program (no shell integration exists for its name) and waits until it
    /// runs.
    fn start(&self, tweak: impl FnOnce(&mut SessionConfig)) -> (SessionHandle, Recorder, FakePty) {
        let mut config = self.config("prog", &[]);
        tweak(&mut config);
        let (session, recorder) = self.start_with(config, None);
        recorder.wait_state(SessionState::Running);
        (session, recorder, self.host.pty(0))
    }
}

const A: ClientId = ClientId(1);
const B: ClientId = ClientId(2);

/// The exit code of a command block of a shell at the partial level, as the engine keeps it.
const PARTIAL_LEVEL_EXIT: Option<ExitInfo> = Some(ExitInfo::Code(0));

// ---------------------------------------------------------------------------------------
// Lifecycle (required tests 1, 4, 11)
// ---------------------------------------------------------------------------------------

#[test]
fn a_session_runs_shows_output_exits_and_keeps_its_history() {
    let fx = fixture(FakeOptions { echo: true, ..FakeOptions::default() });
    let (session, seen, pty) = fx.start(|_| {});
    let info = session.info();
    assert_eq!(info.state, SessionState::Running);
    assert_eq!((info.pid, info.size), (Some(4242), (80, 24)));
    assert_eq!((session.process_count(), info.processes_at_end), (Some(1), None));
    assert_eq!(info.launch, Some(LaunchPath::Plain(PlainReason::NotAvailable)));

    assert_eq!(session.input(A, b"echo hi\r\n".to_vec()).expect("accepted"), InputSeq(1));
    wait_for_row(&session, "the echoed line", |row| row == "echo hi");
    assert!(pty.emit(b"hi\r\n"));
    wait_for_row(&session, "the output", |row| row == "hi");

    // The child exits; the output ends only when the session closes the terminal.
    pty.exit(ExitStatus::Code(0));
    let exited = seen.wait_state(SessionState::Exited(ExitStatus::Code(0)));
    assert_eq!((exited.pid, exited.output_incomplete, exited.failure), (None, false, None));
    assert_eq!((exited.processes_at_end, exited.terminal_held), (Some(0), false));
    assert_eq!(session.process_count(), None, "the session holds no pseudoterminal any more");
    assert_eq!(seen.states(), [SessionState::Running, SessionState::Exited(ExitStatus::Code(0))]);
    assert_eq!(fx.host.log.count(&Entry::Terminate), 1, "the terminal was closed once");
    assert_eq!(fx.host.log.count(&Entry::Kill), 0, "nothing was killed");

    // History stays readable (spec §6.2 "history kept"); every block is closed.
    let rows = all_rows(&session);
    assert_eq!(rows, ["echo hi", "hi"]);
    assert_eq!(query(&session, |engine| engine.document().open_region_count()), 0);

    // An exited session takes no input, no resize, and no terminate (required test 4).
    let exited_state = SessionState::Exited(ExitStatus::Code(0));
    for refused in [
        session.input(A, b"x".to_vec()).map(|_| ()),
        session.resize(A, 100, 30),
        session.terminate(false),
        session.terminate(true),
    ] {
        match refused {
            Err(SessionError::NotRunning { state }) => assert_eq!(state, exited_state),
            other => panic!("{other:?}"),
        }
    }
    assert!(matches!(session.remove(), Ok(())), "an exited session can be removed");

    // Removal ends the worker: nothing of the session is left.
    wait_until("the session to leave the runtime", || fx.runtime.stats().sessions == 0);
    assert!(fx.runtime.session(session.id()).is_none());
    assert!(matches!(session.with_engine(Box::new(|_| {})), Err(SessionError::Removed)));
    assert!(matches!(session.input(A, vec![1]), Err(SessionError::Removed)));
    assert_eq!(session.info().state, exited_state, "the last state is still known");
    fx.runtime.shutdown();
    assert_eq!(fx.runtime.stats().threads, 0);
}

#[test]
fn only_the_worker_is_left_after_the_exit() {
    let fx = fixture(FakeOptions::default());
    let (_session, seen, pty) = fx.start(|_| {});
    assert_eq!(fx.runtime.stats().threads, 4, "worker, reader, writer, waiter");
    pty.exit(ExitStatus::Code(3));
    seen.wait_state(SessionState::Exited(ExitStatus::Code(3)));
    // The worker joined the other three before it reported the exit.
    assert_eq!(fx.runtime.stats().threads, 1);
    assert_eq!(fx.runtime.stats().sessions, 1);
}

#[test]
fn a_session_that_still_runs_cannot_be_removed() {
    let fx = fixture(FakeOptions::default());
    let (session, seen, _pty) = fx.start(|_| {});
    assert!(matches!(session.remove(), Err(SessionError::StillRunning)));
    session.terminate(false).expect("accepted");
    seen.wait_state(SessionState::Exited(ExitStatus::Signaled(1)));
    session.remove().expect("exited");
    session.remove().expect("removing twice is not an error");
}

#[test]
fn dropping_every_handle_leaves_the_session_running_and_shutdown_ends_all() {
    let fx = fixture(FakeOptions { echo: true, ..FakeOptions::default() });
    let mut ids = Vec::new();
    for _ in 0..3 {
        let (session, seen) = fx.start_with(fx.config("prog", &[]), None);
        seen.wait_state(SessionState::Running);
        ids.push(session.id());
        // The handle and the recorder go away here.
    }
    assert_eq!(fx.runtime.stats().sessions, 3);
    assert_eq!(fx.runtime.stats().threads, 12);
    assert_eq!(fx.host.log.count(&Entry::Terminate) + fx.host.log.count(&Entry::Kill), 0);

    // Still there, still working (spec §4.5 invariant).
    assert_eq!(fx.runtime.sessions().len(), 3);
    let again = fx.runtime.session(ids[1]).expect("still registered");
    assert_eq!(again.info().state, SessionState::Running);
    again.input(A, b"still here\r\n".to_vec()).expect("accepted");
    wait_for_row(&again, "the echo", |row| row == "still here");
    drop(again);

    // Shutdown is the one thing that ends them all.
    fx.runtime.shutdown();
    let stats = fx.runtime.stats();
    assert_eq!((stats.sessions, stats.threads, stats.abandoned_threads), (0, 0, 0));
    assert_eq!(fx.host.log.count(&Entry::Kill), 3);
    for index in 0..3 {
        assert_eq!(fx.host.pty(index).exit_status(), Some(ExitStatus::Signaled(9)));
    }
    // A runtime that was shut down starts nothing.
    let (sink, _) = TestSink::new(&fx.host.log);
    let refused = spawn_session(fx.config("prog", &[]), Box::new(sink), &fx.runtime);
    assert!(matches!(refused, Err(SessionError::RuntimeClosed)));
    fx.runtime.shutdown();
}

#[test]
fn the_sink_hears_the_end_of_a_session_that_the_shutdown_ended() {
    let fx = fixture(FakeOptions::default());
    let (session, seen, _pty) = fx.start(|_| {});
    fx.runtime.shutdown();
    let last = seen.infos().last().cloned().expect("reported");
    assert_eq!(last.state, SessionState::Exited(ExitStatus::Signaled(9)));
    assert!(matches!(session.input(A, vec![1]), Err(SessionError::Removed)));
}

#[test]
fn session_ids_are_never_reused_and_limits_must_not_be_zero() {
    let fx = fixture(FakeOptions::default());
    let config = fx.config("prog", &[]);
    let (first, seen) = fx.start_with(config.clone(), None);
    seen.wait_state(SessionState::Running);
    let (sink, _) = TestSink::new(&fx.host.log);
    let duplicate = spawn_session(config.clone(), Box::new(sink), &fx.runtime);
    assert!(matches!(duplicate, Err(SessionError::DuplicateSession)));
    assert_eq!(first.info().state, SessionState::Running);

    for zero in 0..4 {
        let mut config = fx.config("prog", &[]);
        match zero {
            0 => config.limits.input_queue_bytes = 0,
            1 => config.limits.parse_quantum_bytes = 0,
            2 => config.limits.output_budget_bytes = 0,
            _ => config.limits.max_engine_calls = 0,
        }
        let (sink, _) = TestSink::new(&fx.host.log);
        let refused = spawn_session(config, Box::new(sink), &fx.runtime);
        assert!(matches!(refused, Err(SessionError::InvalidConfig(_))), "{zero}");
    }
    assert_eq!(fx.runtime.stats().sessions, 1);
}

// ---------------------------------------------------------------------------------------
// Ordered input (required tests 3 and 4)
// ---------------------------------------------------------------------------------------

/// One piece of what was written to the terminal.
#[derive(Debug, PartialEq, Eq)]
enum Written {
    /// A client's chunk, `<client>:<index>:<payload>|`.
    Chunk(String),
    /// A cursor-position report, `ESC [ row ; col R`.
    Reply,
}

/// Splits the bytes written to the terminal into whole chunks and whole replies; fails if a
/// reply sits inside a chunk or anything is cut.
fn parse_written(bytes: &[u8]) -> Result<Vec<Written>, String> {
    let mut items = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == 0x1b {
            let end = bytes[at..]
                .iter()
                .position(|byte| *byte == b'R')
                .ok_or_else(|| format!("unterminated reply at {at}"))?;
            let body = &bytes[at + 1..at + end];
            let well_formed = body.first() == Some(&b'[')
                && body[1..].split(|byte| *byte == b';').count() == 2
                && body[1..].iter().all(|byte| byte.is_ascii_digit() || *byte == b';');
            if !well_formed {
                return Err(format!("malformed reply at {at}: {body:?}"));
            }
            items.push(Written::Reply);
            at += end + 1;
        } else {
            let end = bytes[at..]
                .iter()
                .position(|byte| *byte == b'|')
                .ok_or_else(|| format!("unterminated chunk at {at}"))?;
            let chunk = &bytes[at..=at + end];
            if chunk.contains(&0x1b) {
                return Err(format!("a reply inside the chunk at {at}"));
            }
            items.push(Written::Chunk(String::from_utf8_lossy(chunk).into_owned()));
            at += end + 1;
        }
    }
    Ok(items)
}

/// One input that the session accepted.
#[derive(Debug, Clone)]
struct Accepted {
    seq: InputSeq,
    client: usize,
    index: usize,
    text: String,
}

/// Runs one interleaving: `payloads[c]` are the chunks of client `c`, sent from a thread of
/// its own, while the program asks for the cursor position `queries` times. Returns what was
/// written, and every accepted chunk with its sequence number.
fn run_interleaving(
    payloads: &[Vec<String>],
    queries: usize,
    max_write: usize,
    capacity: usize,
) -> (Vec<u8>, Vec<Accepted>) {
    let fx = fixture(FakeOptions { max_write, ..FakeOptions::default() });
    let (session, _seen, pty) = fx.start(|config| config.limits.input_queue_bytes = capacity);
    let refusals = AtomicUsize::new(0);
    let accepted: Vec<Accepted> = std::thread::scope(|scope| {
        let clients: Vec<_> = payloads
            .iter()
            .enumerate()
            .map(|(client, chunks)| {
                let (session, refusals) = (&session, &refusals);
                scope.spawn(move || {
                    let mut accepted = Vec::new();
                    for (index, payload) in chunks.iter().enumerate() {
                        let text = format!("{client}:{index}:{payload}|");
                        let seq = wait_for("room in the input queue", || {
                            match session.input(ClientId(client as u64), text.clone().into_bytes())
                            {
                                Ok(seq) => Some(seq),
                                Err(SessionError::InputQueueFull { .. }) => {
                                    refusals.fetch_add(1, Ordering::SeqCst);
                                    None
                                }
                                Err(other) => panic!("{other}"),
                            }
                        });
                        accepted.push(Accepted { seq, client, index, text });
                    }
                    accepted
                })
            })
            .collect();
        let program = scope.spawn(|| {
            for _ in 0..queries {
                assert!(pty.emit(b"\x1b[6n"));
                std::thread::yield_now();
            }
        });
        let accepted = clients.into_iter().flat_map(|client| client.join().expect("no panic"));
        let accepted = accepted.collect();
        program.join().expect("no panic");
        accepted
    });
    // Everything accepted has been written, and every query has been answered.
    let expected_chunks: usize = accepted.iter().map(|input| input.text.len()).sum();
    wait_until("the input and the replies to be written", || {
        let stats = session.stats();
        stats.inputs_written == accepted.len() as u64
            && stats.bytes_parsed == (queries * 4) as u64
            && stats.reply_queued_bytes == 0
            && pty.written().iter().filter(|byte| **byte == b'R').count() >= queries
            && pty.written().len() >= expected_chunks
    });
    (pty.written(), accepted)
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]

    /// Spec §6.3: one order for all clients, each chunk contiguous, each client's own order
    /// kept, a refused input not queued, and replies between chunks, never inside one.
    #[test]
    fn concurrent_clients_are_written_whole_and_in_sequence_order(
        payloads in prop::collection::vec(
            prop::collection::vec("[a-zA-Z0-9 ]{0,24}", 1..12),
            2..5,
        ),
        queries in 0usize..12,
        max_write in 1usize..9,
        capacity in 40usize..200,
    ) {
        let (written, mut accepted) = run_interleaving(&payloads, queries, max_write, capacity);
        let items = parse_written(&written).map_err(TestCaseError::fail)?;

        // Sequence numbers are 1..=n, each exactly once.
        accepted.sort_by_key(|input| input.seq);
        let sequence: Vec<u64> = accepted.iter().map(|input| input.seq.0).collect();
        prop_assert_eq!(&sequence, &(1..=accepted.len() as u64).collect::<Vec<_>>());

        // The chunks on the terminal are exactly the accepted ones, whole, in that order.
        let chunks: Vec<&str> = items
            .iter()
            .filter_map(|item| match item {
                Written::Chunk(text) => Some(text.as_str()),
                Written::Reply => None,
            })
            .collect();
        let in_sequence: Vec<&str> = accepted.iter().map(|input| input.text.as_str()).collect();
        prop_assert_eq!(chunks, in_sequence);

        // Each client's chunks are in the order it sent them.
        for (client, chunks) in payloads.iter().enumerate() {
            let own: Vec<usize> = accepted
                .iter()
                .filter(|input| input.client == client)
                .map(|input| input.index)
                .collect();
            prop_assert_eq!(own, (0..chunks.len()).collect::<Vec<_>>());
        }

        // Every query was answered exactly once.
        let replies = items.iter().filter(|item| **item == Written::Reply).count();
        prop_assert_eq!(replies, queries);
    }
}

#[test]
fn replies_are_written_before_queued_input_and_never_inside_a_chunk() {
    let fx = fixture(FakeOptions { max_write: 3, ..FakeOptions::default() });
    let (session, _seen, pty) = fx.start(|_| {});
    // The program stops reading: the first chunk is stuck in its write.
    pty.close_gate();
    session.input(A, b"first-chunk|".to_vec()).expect("accepted");
    pty.wait_blocked_write();
    session.input(B, b"second-chunk|".to_vec()).expect("accepted");
    session.input(A, b"third-chunk|".to_vec()).expect("accepted");
    // The program asks for the cursor position; the answer is ready within that parse turn.
    let turns_before = session.stats().parse_turns;
    assert!(pty.emit(b"\x1b[6n"));
    wait_until("the reply to be queued", || session.stats().reply_queued_bytes > 0);
    assert_eq!(session.stats().parse_turns, turns_before + 1, "answered in the turn it came");
    assert!(pty.written().is_empty(), "nothing can be written yet");

    pty.open_gate();
    wait_until("everything to be written", || session.stats().inputs_written == 3);
    let items = parse_written(&pty.written()).expect("whole chunks and replies");
    assert_eq!(
        items,
        [
            // The chunk that was being written is finished first, never split.
            Written::Chunk("first-chunk|".to_owned()),
            // Then the reply, ahead of everything that was only queued.
            Written::Reply,
            Written::Chunk("second-chunk|".to_owned()),
            Written::Chunk("third-chunk|".to_owned()),
        ]
    );
}

#[test]
fn a_full_input_queue_refuses_with_a_typed_error_and_drops_nothing() {
    let fx = fixture(FakeOptions::default());
    let (session, _seen, pty) = fx.start(|config| config.limits.input_queue_bytes = 64);
    pty.close_gate();
    let first = vec![b'a'; 40];
    let second = vec![b'b'; 20];
    assert_eq!(session.input(A, first.clone()).expect("fits"), InputSeq(1));
    pty.wait_blocked_write();
    assert_eq!(session.input(B, second.clone()).expect("fits"), InputSeq(2));
    // The chunk that is being written still counts: the bound is on bytes not yet written.
    match session.input(A, vec![b'c'; 10]) {
        Err(SessionError::InputQueueFull { queued: 60, capacity: 64 }) => {}
        other => panic!("{other:?}"),
    }
    match session.input(A, vec![b'd'; 65]) {
        Err(SessionError::InputTooLarge { len: 65, capacity: 64 }) => {}
        other => panic!("{other:?}"),
    }
    assert_eq!(session.stats().input_queued_bytes, 60);
    // An empty input is an input: it gets a number and writes nothing.
    assert_eq!(session.input(B, Vec::new()).expect("fits"), InputSeq(3));

    pty.open_gate();
    let written = pty.wait_written(60);
    assert_eq!(written, [first, second].concat(), "exactly what was accepted, in order");
    wait_until("the queue to drain", || session.stats().input_queued_bytes == 0);
    // A refusal took no sequence number.
    assert_eq!(session.input(A, vec![b'e'; 64]).expect("room again"), InputSeq(4));
    assert_eq!(pty.wait_written(124).len(), 124);
    // The writer counts an input after its write call returned, so the bytes can be visible a
    // moment before the count: wait for the count, as the test above does.
    wait_until("the last input to be counted", || session.stats().inputs_written == 4);
    let stats = session.stats();
    assert_eq!((stats.inputs_accepted, stats.inputs_written), (4, 4));
}

// ---------------------------------------------------------------------------------------
// Size (required test 5)
// ---------------------------------------------------------------------------------------

fn pty_resizes(log: &Log) -> Vec<(u16, u16)> {
    log.entries()
        .into_iter()
        .filter_map(|entry| match entry {
            Entry::PtyResize(cols, rows) => Some((cols, rows)),
            _ => None,
        })
        .collect()
}

#[test]
fn only_the_size_authority_resizes() {
    let fx = fixture(FakeOptions::default());
    let (session, seen, _pty) = fx.start(|config| {
        config.limits.resize_debounce = Duration::from_millis(1);
    });
    // A has the focus and types: A is the authority.
    session.focus(A);
    session.input(A, b"a".to_vec()).expect("accepted");
    assert!(matches!(session.resize(B, 100, 30), Err(SessionError::NotSizeAuthority)));
    session.resize(A, 100, 30).expect("the authority");
    seen.wait_info("the new size", |info| info.size == (100, 30));
    assert_eq!(session.info().size, (100, 30));

    // B focuses: still A's. B types with the focus: now B's.
    session.focus(B);
    assert!(matches!(session.resize(B, 90, 20), Err(SessionError::NotSizeAuthority)));
    session.input(B, b"b".to_vec()).expect("accepted");
    assert!(matches!(session.resize(A, 70, 20), Err(SessionError::NotSizeAuthority)));
    session.resize(B, 90, 20).expect("the authority");
    seen.wait_info("the new size", |info| info.size == (90, 20));

    // B disconnects: the session is untouched, and the focus decides again.
    session.detach(B);
    assert_eq!(session.info().state, SessionState::Running);
    session.resize(A, 85, 25).expect("nobody else is there");
    seen.wait_info("the new size", |info| info.size == (85, 25));
    assert_eq!(pty_resizes(&fx.host.log), [(100, 30), (90, 20), (85, 25)]);
}

#[test]
fn sizes_are_clamped_and_an_unchanged_size_is_not_applied() {
    let fx = fixture(FakeOptions::default());
    let (session, seen, _pty) = fx.start(|config| {
        config.limits.resize_debounce = Duration::from_millis(1);
        config.limits.min_size = (20, 5);
        // The initial size is clamped like a resize.
        config.size = (3, 2);
    });
    assert_eq!(session.info().size, (20, 5));
    assert_eq!((fx.host.specs()[0].size.cols, fx.host.specs()[0].size.rows), (20, 5));
    assert_eq!(query(&session, |engine| engine.size()), (20, 5));

    session.resize(A, 1, 1).expect("accepted");
    session.resize(A, 60_000, 60_000).expect("accepted");
    let info = seen.wait_info("the largest size", |info| info.size.0 > 20);
    let largest = (console_terminal::MAX_COLS, console_terminal::MAX_ROWS);
    assert_eq!(info.size, largest);
    assert_eq!(query(&session, |engine| engine.size()), largest);

    session.resize(A, 0, 0).expect("accepted");
    wait_until("the smallest size", || pty_resizes(&fx.host.log).last() == Some(&(20, 5)));
    wait_until("the report of it", || session.info().size == (20, 5));
    // Asking for the size the session has does nothing.
    let before = pty_resizes(&fx.host.log);
    session.resize(A, 20, 5).expect("accepted");
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(pty_resizes(&fx.host.log), before);
    assert!(before.iter().all(|size| *size == largest || *size == (20, 5)), "{before:?}");
}

#[test]
fn a_resize_reaches_the_pty_before_the_engine_and_is_reported_once() {
    let fx = fixture(FakeOptions::default());
    let (session, seen, pty) = fx.start(|config| {
        config.limits.resize_debounce = Duration::from_millis(1);
    });
    // An open block, so that the engine has something to say about the resize.
    assert!(pty.emit(b"hello"));
    wait_for_row(&session, "the output", |row| row == "hello");
    session.resize(A, 100, 30).expect("accepted");
    seen.wait_info("the new size", |info| info.size == (100, 30));

    let entries = fx.host.log.entries();
    let at = |wanted: &Entry| entries.iter().position(|entry| entry == wanted);
    let pty_at = at(&Entry::PtyResize(100, 30)).expect("the PTY was resized");
    for (index, entry) in entries.iter().enumerate() {
        if let Entry::Engine { size, .. } = entry {
            // The engine has the new size only after the PTY has it (ADR-022).
            assert_eq!(*size == (100, 30), index > pty_at, "{entries:?}");
        }
    }
    let engine_at = entries
        .iter()
        .position(|entry| matches!(entry, Entry::Engine { size: (100, 30), events } if *events > 0))
        .expect("the engine reported the resize");
    let state = Entry::State { state: SessionState::Running, size: (100, 30) };
    let state_at = at(&state).expect("the state was reported");
    assert!(pty_at < engine_at && engine_at < state_at, "{entries:?}");
    assert_eq!(fx.host.log.count(&state), 1, "one notification");
    assert_eq!(pty_resizes(&fx.host.log), [(100, 30)]);
}

#[test]
fn many_resizes_within_the_debounce_become_one_with_the_last_value() {
    const DEBOUNCE: Duration = Duration::from_millis(300);
    let fx = fixture(FakeOptions::default());
    let (session, seen, _pty) = fx.start(|config| config.limits.resize_debounce = DEBOUNCE);
    let mut proven = false;
    // A burst that this thread could not send quickly enough (the machine is shared) proves
    // less; such a burst is repeated, not counted.
    for attempt in 0..20u16 {
        let before = fx.host.log.timed().len();
        let target = (100 + attempt, 40);
        let started = Instant::now();
        for step in 0..50u16 {
            session.resize(A, 30 + step, 10 + (step % 7)).expect("accepted");
        }
        session.resize(A, target.0, target.1).expect("accepted");
        let burst = started.elapsed();
        seen.wait_info("the last size", |info| info.size == target);
        // No later resize is pending: everything the burst caused has happened.
        let applied: Vec<(Instant, (u16, u16))> = fx.host.log.timed()[before..]
            .iter()
            .filter_map(|(at, entry)| match entry {
                Entry::PtyResize(cols, rows) => Some((*at, (*cols, *rows))),
                _ => None,
            })
            .collect();
        // Always: the last value wins, and no resize is applied before its debounce.
        assert_eq!(applied.last().map(|(_, size)| *size), Some(target));
        assert!(applied[0].0.duration_since(started) >= DEBOUNCE, "applied too early");
        for pair in applied.windows(2) {
            assert!(pair[1].0.duration_since(pair[0].0) >= DEBOUNCE.mul_f32(0.9), "{applied:?}");
        }
        if burst < DEBOUNCE / 2 {
            assert_eq!(applied.len(), 1, "51 requests in {burst:?}: {applied:?}");
            assert_eq!(query(&session, |engine| engine.size()), target);
            proven = true;
            break;
        }
    }
    assert!(proven, "no burst of 51 requests was sent within {:?}", DEBOUNCE / 2);
}

// ---------------------------------------------------------------------------------------
// Termination (required test 6)
// ---------------------------------------------------------------------------------------

fn time_of(log: &Log, wanted: &Entry) -> Instant {
    log.timed()
        .into_iter()
        .find(|(_, entry)| entry == wanted)
        .map(|(at, _)| at)
        .unwrap_or_else(|| panic!("{wanted:?} is not in the log"))
}

#[test]
fn a_graceful_end_that_is_honoured_never_kills() {
    let fx = fixture(FakeOptions::default());
    let (session, seen, pty) = fx.start(|_| {});
    assert!(pty.emit(b"last words\r\n"));
    session.terminate(false).expect("accepted");
    session.terminate(false).expect("asking twice is not an error");
    let exited = seen.wait_state(SessionState::Exited(ExitStatus::Signaled(1)));
    assert!(!exited.output_incomplete);
    assert_eq!(
        seen.states(),
        [
            SessionState::Running,
            SessionState::Terminating,
            SessionState::Exited(ExitStatus::Signaled(1))
        ]
    );
    assert_eq!(fx.host.log.count(&Entry::Kill), 0);
    // What the program wrote before it ended is in the history.
    assert_eq!(all_rows(&session), ["last words"]);
    assert_eq!(fx.runtime.stats().threads, 1);
}

#[test]
fn a_program_that_ignores_the_graceful_end_is_forced_after_the_grace() {
    const GRACE: Duration = Duration::from_millis(300);
    let fx = fixture(FakeOptions { ignore_terminate: true, ..FakeOptions::default() });
    let (session, seen, pty) = fx.start(|config| config.limits.terminate_grace = GRACE);
    session.terminate(false).expect("accepted");
    seen.wait_state(SessionState::Terminating);
    assert_eq!(pty.exit_status(), None, "the program ignored the request");
    seen.wait_state(SessionState::Exited(ExitStatus::Signaled(9)));
    let waited = time_of(&fx.host.log, &Entry::Kill)
        .duration_since(time_of(&fx.host.log, &Entry::Terminate));
    assert!(waited >= GRACE, "forced after {waited:?}, before the grace of {GRACE:?}");
    assert_eq!(fx.host.log.count(&Entry::Kill), 1);
    assert_eq!(fx.runtime.stats().threads, 1);
    assert!(matches!(session.terminate(true), Err(SessionError::NotRunning { .. })));
}

#[test]
fn a_forced_end_does_not_wait_and_overtakes_a_graceful_one() {
    let fx = fixture(FakeOptions { ignore_terminate: true, ..FakeOptions::default() });
    let long = Duration::from_secs(3600);
    let (session, seen, _pty) = fx.start(|config| config.limits.terminate_grace = long);
    session.terminate(false).expect("accepted");
    seen.wait_state(SessionState::Terminating);
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(fx.host.log.count(&Entry::Kill), 0, "the grace has an hour to go");
    session.terminate(true).expect("a terminating session can still be forced");
    seen.wait_state(SessionState::Exited(ExitStatus::Signaled(9)));

    let (second, seen, _) = {
        let (session, seen) = fx.start_with(fx.config("prog", &[]), None);
        seen.wait_state(SessionState::Running);
        (session, seen, ())
    };
    second.terminate(true).expect("accepted");
    seen.wait_state(SessionState::Exited(ExitStatus::Signaled(9)));
    assert_eq!(
        seen.states(),
        [
            SessionState::Running,
            SessionState::Terminating,
            SessionState::Exited(ExitStatus::Signaled(9))
        ]
    );
}

#[test]
fn a_terminal_that_stays_open_after_a_forced_end_is_given_up_after_the_grace() {
    const DRAIN: Duration = Duration::from_millis(200);
    let fx = fixture(FakeOptions { hold_after_kill: true, ..FakeOptions::default() });
    let (session, seen, pty) = fx.start(|config| config.limits.drain_grace = DRAIN);
    assert!(pty.emit(b"before\r\n"));
    wait_for_row(&session, "the output", |row| row == "before");
    let asked = Instant::now();
    session.terminate(true).expect("accepted");
    let exited = seen.wait_state(SessionState::Exited(ExitStatus::Signaled(9)));
    assert!(asked.elapsed() >= DRAIN, "the terminal was given its grace");
    assert!(exited.output_incomplete, "the end of the output was never seen");
    assert_eq!(all_rows(&session), ["before"]);

    // The reader is still blocked on the terminal, and is accounted for: it and the worker.
    let stats = fx.runtime.stats();
    assert_eq!((stats.abandoned_threads, stats.threads), (1, 2), "{stats:?}");
    // Whatever the foreign process still writes is taken out of the terminal and dropped.
    assert!(pty.emit(b"late\r\n"));
    wait_until("the late output to be taken", || pty.taken() == 14);
    assert_eq!(all_rows(&session), ["before"]);
    // It lets go: the reader ends by itself.
    pty.release();
    wait_until("the reader to end", || fx.runtime.stats().threads == 1);
}

/// Unix by nature (a background job keeps the terminal open after the shell), and the same
/// rule everywhere: the session reports the shell's exit, leaves the survivors alone, and
/// keeps their terminal empty.
#[test]
fn a_shell_that_exits_while_something_holds_the_terminal_is_reported_exited() {
    const DRAIN: Duration = Duration::from_millis(200);
    let fx = fixture(FakeOptions::default());
    let (session, seen, pty) = fx.start(|config| config.limits.drain_grace = DRAIN);
    assert!(pty.emit(b"before\r\n"));
    wait_for_row(&session, "the output", |row| row == "before");

    // The shell exits; a background job still has the terminal.
    pty.hold();
    let exited_at = Instant::now();
    pty.exit(ExitStatus::Code(3));
    let exited = seen.wait_state(SessionState::Exited(ExitStatus::Code(3)));
    assert!(exited_at.elapsed() >= DRAIN, "the terminal was given the grace to close");
    assert!(exited.terminal_held);
    assert!(!exited.output_incomplete, "nothing of the shell's output is missing");
    assert_eq!(exited.processes_at_end, Some(1), "the survivor was counted, not ended");
    assert_eq!(seen.states(), [SessionState::Running, SessionState::Exited(ExitStatus::Code(3))]);
    // The survivors were told that the terminal is going (the hang-up), and nothing more.
    assert_eq!(fx.host.log.count(&Entry::Terminate), 1);
    assert_eq!(fx.host.log.count(&Entry::Kill), 0);
    assert_eq!(all_rows(&session), ["before"]);

    // What they write now is taken out of the terminal, so that they never block, and is
    // not shown: the document was final when the session ended.
    assert!(pty.emit(b"from the background job\r\n"));
    wait_until("the late output to be taken", || pty.taken() == 8 + 25);
    assert_eq!(all_rows(&session), ["before"]);
    let stats = fx.runtime.stats();
    assert_eq!((stats.abandoned_threads, stats.threads), (1, 2), "the reader stays: {stats:?}");

    // Removing the session does not end them either: the reader keeps the pseudoterminal.
    session.remove().expect("exited");
    wait_until("the worker to leave", || fx.runtime.stats().sessions == 0);
    assert_eq!(fx.host.log.count(&Entry::Kill), 0);
    assert!(pty.emit(b"still writing\r\n"), "the terminal is still open for them");
    // The last of them exits: the terminal closes and the reader ends by itself.
    pty.release();
    wait_until("the reader to end", || fx.runtime.stats().threads == 0);
    assert_eq!(fx.host.log.count(&Entry::Kill), 0);
}

#[test]
fn losing_the_pty_while_the_program_runs_makes_the_session_lost() {
    let fx = fixture(FakeOptions::default());
    let (session, seen, pty) = fx.start(|_| {});
    assert!(pty.emit(b"partial"));
    wait_for_row(&session, "the output", |row| row == "partial");
    pty.fail_reads();
    let lost = seen.wait_state(SessionState::Lost);
    assert!(lost.output_incomplete);
    assert_eq!(lost.pid, None);
    // Nothing of a session that cannot be served is left running.
    assert_eq!(fx.host.log.count(&Entry::Kill), 1);
    assert_eq!(pty.exit_status(), Some(ExitStatus::Signaled(9)));
    assert_eq!(fx.runtime.stats().threads, 1);
    assert_eq!(all_rows(&session), ["partial"], "history is kept");
    assert!(matches!(session.input(A, vec![1]), Err(SessionError::NotRunning { .. })));
}

// ---------------------------------------------------------------------------------------
// Panics in foreign code never end a session (spec §4.5)
// ---------------------------------------------------------------------------------------

#[test]
fn a_sink_that_panics_is_retired_and_the_session_runs_on_until_a_new_sink_is_attached() {
    let fx = fixture(FakeOptions { echo: true, ..FakeOptions::default() });
    let hook: EngineHook = Box::new(|_, _| panic!("scripted sink failure (expected by the test)"));
    let (session, seen) = fx.start_with(fx.config("prog", &[]), Some(hook));
    seen.wait_state(SessionState::Running);
    let pty = fx.host.pty(0);
    assert!(pty.emit(b"first\r\n"));
    wait_until("the failure to show", || session.info().sink_failed);

    // The session is untouched: it runs, nothing was ended, and it still parses and takes
    // input. Only nobody is told.
    let info = session.info();
    assert_eq!((info.state, info.pid), (SessionState::Running, Some(4242)));
    assert_eq!(fx.host.log.count(&Entry::Kill) + fx.host.log.count(&Entry::Terminate), 0);
    assert_eq!(pty.exit_status(), None);
    session.input(A, b"typed\r\n".to_vec()).expect("accepted");
    wait_for_row(&session, "the echo", |row| row == "typed");
    assert_eq!(all_rows(&session)[..2], ["first", "typed"]);
    assert_eq!(fx.runtime.stats().threads, 4, "every thread of the session is still there");
    let told_before = (seen.infos().len(), seen.engine_calls());

    // A new sink gets the whole picture first, then everything from there on.
    let (sink, again) = TestSink::new(&fx.host.log);
    session.attach_sink(Box::new(sink)).expect("accepted");
    wait_until("the resynchronisation", || again.attached().len() == 1);
    let (attached, rows) = again.attached().remove(0);
    assert_eq!((attached.state, attached.sink_failed), (SessionState::Running, false));
    assert_eq!(rows[..2], ["first", "typed"], "history was not dropped");
    assert!(!session.info().sink_failed);
    assert!(pty.emit(b"later\r\n"));
    wait_until("events for the new sink", || again.engine_calls() > 0);
    assert_eq!((seen.infos().len(), seen.engine_calls()), told_before, "the old sink is gone");

    pty.exit(ExitStatus::Code(0));
    again.wait_state(SessionState::Exited(ExitStatus::Code(0)));
    assert_eq!(fx.host.log.count(&Entry::Kill), 0);
    let rows = all_rows(&session);
    assert_eq!(rows, ["first", "typed", "later"]);
}

#[test]
fn a_sink_that_panics_in_any_call_is_retired() {
    /// Panics where it is told to.
    struct Fragile(&'static str);
    impl SessionSink for Fragile {
        fn on_engine(
            &mut self,
            _: &mut dyn EngineAccess,
            _: &[console_blocks::EngineEvent],
            _: Timestamp,
        ) {
        }
        fn on_state(&mut self, info: &SessionInfo) {
            if self.0 == "on_state" && info.size != (80, 24) {
                panic!("scripted sink failure in on_state (expected by the test)");
            }
        }
        fn next_deadline(&self) -> Option<Timestamp> {
            if self.0 == "next_deadline" {
                panic!("scripted sink failure in next_deadline (expected by the test)");
            }
            None
        }
    }
    impl Drop for Fragile {
        fn drop(&mut self) {
            if self.0 == "drop" && !std::thread::panicking() {
                panic!("scripted sink failure in drop (expected by the test)");
            }
        }
    }
    let fx = fixture(FakeOptions::default());
    for place in ["on_state", "next_deadline", "drop"] {
        let config = fx.config("prog", &[]);
        let session =
            spawn_session(config, Box::new(Fragile(place)), &fx.runtime).expect("spawned");
        wait_until("the session to run", || session.info().state == SessionState::Running);
        match place {
            // The state changes: the sink hears of it and panics.
            "on_state" => {
                session.resize(A, 100, 30).expect("accepted");
                wait_until("the failure to show", || session.info().sink_failed);
            }
            // The first question after the start already panicked.
            "next_deadline" => wait_until("the failure to show", || session.info().sink_failed),
            // The sink is replaced: its destructor panics on the worker, and nothing happens.
            _ => {
                let (sink, again) = TestSink::new(&fx.host.log);
                session.attach_sink(Box::new(sink)).expect("accepted");
                wait_until("the new sink", || again.attached().len() == 1);
            }
        }
        assert_eq!(session.info().state, SessionState::Running, "{place}");
        assert_eq!(query(&session, |engine| engine.document().len()), 0, "{place}: still served");
    }
    assert_eq!(fx.host.log.count(&Entry::Kill) + fx.host.log.count(&Entry::Terminate), 0);
    assert_eq!(fx.runtime.stats().sessions, 3);
}

#[test]
fn an_engine_call_that_panics_is_reported_and_the_session_carries_on() {
    let fx = fixture(FakeOptions { echo: true, ..FakeOptions::default() });
    let (session, seen, pty) = fx.start(|_| {});
    assert!(pty.emit(b"before\r\n"));
    wait_for_row(&session, "the output", |row| row == "before");

    // Through `call`: a typed error for the caller.
    let reply = session
        .call(|_| -> u32 { panic!("scripted call failure (expected by the test)") })
        .expect("queued");
    assert!(matches!(reply.wait(PATIENCE), Err(SessionError::EngineCallPanicked)));
    // Through `with_engine`: the call simply has no result.
    let (sender, result) = mpsc::channel::<u32>();
    session
        .with_engine(Box::new(move |_| {
            let _keep = sender;
            panic!("scripted call failure (expected by the test)");
        }))
        .expect("queued");
    assert!(result.recv_timeout(PATIENCE).is_err(), "the channel closes without a value");
    wait_until("both panics to be counted", || session.stats().engine_call_panics == 2);

    // Nothing else happened: the session runs, its sink works, and calls are served.
    let info = session.info();
    assert_eq!((info.state, info.sink_failed), (SessionState::Running, false));
    assert_eq!(fx.host.log.count(&Entry::Kill) + fx.host.log.count(&Entry::Terminate), 0);
    assert_eq!(
        session.call(|engine| engine.size()).expect("queued").wait(PATIENCE).ok(),
        Some((80, 24))
    );
    session.input(A, b"after\r\n".to_vec()).expect("accepted");
    wait_for_row(&session, "the echo", |row| row == "after");
    assert_eq!(all_rows(&session)[..2], ["before", "after"]);
    assert_eq!(seen.states(), [SessionState::Running]);
    assert_eq!(fx.runtime.stats().threads, 4);

    // A reply that is asked too early says so, and one for a removed session too.
    let (entered, in_call) = mpsc::channel::<()>();
    let (release, released) = mpsc::channel::<()>();
    let slow = session
        .call(move |_| {
            entered.send(()).expect("the test listens");
            let _ = released.recv_timeout(PATIENCE);
            7
        })
        .expect("queued");
    in_call.recv_timeout(PATIENCE).expect("the call runs");
    assert!(matches!(slow.wait(Duration::from_millis(10)), Err(SessionError::Timeout)));
    release.send(()).expect("the call waits");
    assert_eq!(slow.wait(PATIENCE).ok(), Some(7));
}

/// A sink must not block. Debug builds measure every call and count the ones that take longer
/// than the budget, so that a blocking sink is found in tests.
#[test]
fn a_sink_call_that_blocks_is_counted_in_debug_builds() {
    let fx = fixture(FakeOptions::default());
    let mut slow_once = true;
    let hook: EngineHook = Box::new(move |_, _| {
        if std::mem::take(&mut slow_once) {
            std::thread::sleep(SINK_CALL_BUDGET + Duration::from_millis(50));
        }
    });
    let (session, seen) = fx.start_with(fx.config("prog", &[]), Some(hook));
    seen.wait_state(SessionState::Running);
    let pty = fx.host.pty(0);
    assert_eq!(session.stats().slow_sink_calls, 0);
    assert!(pty.emit(b"one\r\n"));
    wait_for_row(&session, "the output", |row| row == "one");
    assert!(pty.emit(b"two\r\n"));
    wait_for_row(&session, "the output", |row| row == "two");
    // (On a machine that stalls, another call can be slow as well: at least the one.)
    let counted = session.stats().slow_sink_calls;
    assert!(if cfg!(debug_assertions) { counted >= 1 } else { counted == 0 }, "{counted}");
    assert!(!session.info().sink_failed);
}

// ---------------------------------------------------------------------------------------
// Backpressure (required test 7)
// ---------------------------------------------------------------------------------------

/// Line `index` of the generated output: recognisable, and different from every other line.
fn line(index: usize) -> String {
    let fill: String = (0..40).map(|at| char::from(b'a' + ((index + at) % 26) as u8)).collect();
    format!("L{index:06}-{fill}")
}

#[test]
fn unparsed_output_is_bounded_the_writer_blocks_and_every_byte_arrives_in_order() {
    const LINES: usize = 20_000;
    const BUDGET: usize = 64 * 1024;
    const QUANTUM: usize = 4 * 1024;
    // The terminal buffers four chunks, then the program blocks.
    let fx = fixture(FakeOptions { pipe_chunks: 4, ..FakeOptions::default() });
    let stalled = Arc::new(AtomicBool::new(true));
    let hook: EngineHook = {
        let stalled = Arc::clone(&stalled);
        Box::new(move |_, _| {
            // The slow consumer: nothing is parsed while it sits here.
            let deadline = Instant::now() + PATIENCE;
            while stalled.load(Ordering::SeqCst) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
        })
    };
    let mut config = fx.config("prog", &[]);
    config.limits.output_budget_bytes = BUDGET;
    config.limits.parse_quantum_bytes = QUANTUM;
    let (session, seen) = fx.start_with(config, Some(hook));
    seen.wait_state(SessionState::Running);
    let pty = fx.host.pty(0);

    let total: usize = (0..LINES).map(|index| line(index).len() + 2).sum();
    let emitted = Arc::new(AtomicU64::new(0));
    let program = {
        let (pty, emitted) = (pty.clone(), Arc::clone(&emitted));
        std::thread::spawn(move || {
            // A bounded generator: a fixed number of lines, a hundred per write.
            for chunk in (0..LINES).collect::<Vec<_>>().chunks(100) {
                let bytes: String = chunk.iter().map(|index| line(*index) + "\r\n").collect();
                assert!(pty.emit(bytes.as_bytes()), "the output ended early");
                emitted.fetch_add(bytes.len() as u64, Ordering::SeqCst);
            }
        })
    };

    // The reader pauses, with at most the budget and one read buffer unparsed.
    wait_until("the reader to pause", || session.stats().reader_paused);
    let stats = session.stats();
    assert!(stats.reader_pauses >= 1);
    assert!(stats.unparsed_bytes >= BUDGET, "{stats:?}");
    assert!(stats.unparsed_bytes <= BUDGET + READ_CHUNK, "{stats:?}");
    assert!(stats.bytes_parsed <= QUANTUM as u64, "one turn was taken before the stall");
    // The program is blocked on its write (standard flow control): it has written what the
    // session took, what the terminal buffers, and not a byte more, however long we wait.
    wait_until("the program to block", || {
        let before = emitted.load(Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(100));
        before == emitted.load(Ordering::SeqCst)
    });
    let written = emitted.load(Ordering::SeqCst);
    assert!(written < total as u64, "the program was never held back");
    assert_eq!(pty.taken(), session.stats().bytes_read, "nothing read is unaccounted for");
    assert!(session.stats().reader_paused);

    // The consumer catches up: everything flows, in order, and the program finishes.
    stalled.store(false, Ordering::SeqCst);
    program.join().expect("the program finished");
    pty.exit(ExitStatus::Code(0));
    seen.wait_state(SessionState::Exited(ExitStatus::Code(0)));
    let stats = session.stats();
    assert_eq!((stats.bytes_read, stats.bytes_parsed), (total as u64, total as u64));
    assert_eq!(stats.unparsed_bytes, 0);
    assert!(stats.unparsed_peak <= BUDGET + READ_CHUNK, "{stats:?}");
    let rows = all_rows(&session);
    assert_eq!(rows.len(), LINES);
    for (index, row) in rows.iter().enumerate() {
        assert_eq!(*row, line(index), "row {index}");
    }
}

#[test]
fn a_program_that_never_reads_its_replies_stops_being_parsed_until_it_does() {
    let fx = fixture(FakeOptions::default());
    let (session, _seen, pty) = fx.start(|config| {
        config.limits.reply_queue_bytes = 64;
        config.limits.parse_quantum_bytes = 256;
    });
    pty.close_gate();
    // Far more queries than the reply limit allows answers to wait.
    let queries = 4000;
    let flood = b"\x1b[6n".repeat(queries);
    assert!(pty.emit(&flood));
    wait_until("parsing to stop at the reply limit", || {
        let before = session.stats();
        std::thread::sleep(Duration::from_millis(50));
        before.reply_queued_bytes > 64 && before == session.stats()
    });
    let stalled = session.stats();
    assert!(stalled.bytes_parsed < flood.len() as u64, "{stalled:?}");
    // The bound: the limit plus what one parse turn can add.
    assert!(stalled.reply_queued_bytes <= 64 + 256 * 8, "{stalled:?}");

    // The program reads again: every query gets its answer, none was dropped.
    pty.open_gate();
    wait_until("every query to be answered", || {
        session.stats().bytes_parsed == flood.len() as u64
            && session.stats().reply_queued_bytes == 0
    });
    wait_until("the replies to be written", || {
        pty.written().iter().filter(|byte| **byte == b'R').count() == queries
    });
    let items = parse_written(&pty.written()).expect("whole replies");
    assert_eq!(items.len(), queries);
}

// ---------------------------------------------------------------------------------------
// The memory ceiling (spec §5.6, M-08, ADR-022 "bound the growth of an open block")
// ---------------------------------------------------------------------------------------

const CEILING: usize = 512 * 1024;
/// How far past the ceiling a document can get: what one check interval of output adds.
const CEILING_SLACK: usize = 256 * 1024;

/// One command of an integrated shell with about 64 KiB of output.
fn command_with_output(index: usize) -> Vec<u8> {
    let osc = |payload: &str| format!("\x1b]7711;{payload}\x07");
    let mut text =
        [osc("ok;P"), "$ ".to_owned(), osc("ok;I"), osc(&format!("ok;X;job {index}"))].concat();
    for row in 0..1024 {
        text.push_str(&line(index * 1024 + row));
        text.push_str("\r\n");
    }
    text.push_str(&osc("ok;E;0"));
    text.into_bytes()
}

/// Evicts every closed command of the document, with its output; returns how many.
fn evict_closed_commands(engine: &mut dyn EngineAccess) -> usize {
    let closed: Vec<_> = engine
        .document()
        .blocks()
        .filter(|block| {
            block.envelope.kind == BlockKind::Command
                && block.envelope.lifecycle != console_domain::BlockLifecycle::Active
        })
        .map(|block| block.envelope.id)
        .collect();
    closed.into_iter().filter(|block| engine.evict(*block).is_ok()).count()
}

#[test]
fn the_memory_ceiling_holds_output_back_until_room_is_made() {
    const COMMANDS: usize = 40;
    let fx = fixture(FakeOptions { pipe_chunks: 2, ..FakeOptions::default() });
    let mut config = fx.config("bash", &[]);
    config.limits.memory_budget_bytes = CEILING;
    config.limits.parse_quantum_bytes = 8 * 1024;
    let (session, seen) = fx.start_with(config, None);
    seen.wait_state(SessionState::Running);
    let pty = fx.host.pty(0);
    let total: usize = (0..COMMANDS).map(|index| command_with_output(index).len()).sum();
    let program = {
        let pty = pty.clone();
        std::thread::spawn(move || {
            // A bounded generator: forty commands, then it stops.
            for index in 0..COMMANDS {
                assert!(pty.emit(&command_with_output(index)), "the output ended early");
            }
        })
    };

    // The document reaches its ceiling: parsing stops, the reader stops at its budget, and
    // the program blocks. The session says so.
    let limited = seen.wait_info("the ceiling", |info| info.memory_limited);
    assert_eq!(limited.state, SessionState::Running);
    wait_until("the reader to pause", || session.stats().reader_paused);
    let held = session.stats();
    assert!(
        held.memory_bytes > CEILING && held.memory_bytes <= CEILING + CEILING_SLACK,
        "{held:?}"
    );
    assert!(held.bytes_parsed < total as u64);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(session.stats(), held, "nothing moves while the session is at its ceiling");

    // Room is made, again and again, until the program has finished: memory never passes
    // the ceiling by more than the slack, however much is printed.
    let mut evicted = 0;
    let mut peak = held.memory_bytes;
    wait_until("the program's output to be parsed", || {
        if session.info().memory_limited {
            let reply = session.call(evict_closed_commands).expect("queued");
            evicted += reply.wait(PATIENCE).expect("the call ran");
        }
        let stats = session.stats();
        peak = peak.max(stats.memory_bytes);
        stats.bytes_parsed == total as u64
    });
    program.join().expect("the program finished");
    assert!(evicted > 0);
    assert!(peak <= CEILING + CEILING_SLACK, "peak {peak}");
    assert!(session.stats().reader_pauses >= 1);
    // The last check may have found the document over its ceiling once more.
    wait_until("the session to be below its ceiling", || {
        if session.info().memory_limited {
            let reply = session.call(evict_closed_commands).expect("queued");
            reply.wait(PATIENCE).expect("the call ran");
        }
        !session.info().memory_limited
    });
    let limits: Vec<bool> = seen.infos().iter().map(|info| info.memory_limited).collect();
    assert!(limits.contains(&true) && limits.last() == Some(&false), "{limits:?}");
    assert_eq!(fx.host.log.count(&Entry::Kill) + fx.host.log.count(&Entry::Terminate), 0);
}

#[test]
fn a_retention_policy_in_the_sink_keeps_the_session_below_its_ceiling() {
    const COMMANDS: usize = 40;
    let fx = fixture(FakeOptions::default());
    let mut config = fx.config("bash", &[]);
    config.limits.memory_budget_bytes = CEILING;
    let (sink, seen) = TestSink::new(&fx.host.log);
    // The policy: when asked to make room, forget the commands that have ended.
    let sink = sink.with_pressure_hook(Box::new(|engine, used, budget| {
        assert!(used > budget);
        evict_closed_commands(engine);
    }));
    let session = spawn_session(config, Box::new(sink), &fx.runtime).expect("spawned");
    seen.wait_state(SessionState::Running);
    let pty = fx.host.pty(0);
    let mut total = 0;
    for index in 0..COMMANDS {
        let command = command_with_output(index);
        total += command.len();
        assert!(pty.emit(&command));
    }
    wait_until("everything to be parsed", || session.stats().bytes_parsed == total as u64);
    assert!(seen.pressure_calls() > 0, "the policy was asked");
    assert!(seen.infos().iter().all(|info| !info.memory_limited), "and it was enough");
    let stats = session.stats();
    assert!(stats.memory_bytes <= CEILING + CEILING_SLACK, "{stats:?}");
}

/// What cannot be done here: an open block cannot be trimmed (the engine has no operation
/// for it). One command that prints more than the ceiling stops at the ceiling; the session
/// says so, stays bounded, and can still be ended.
#[test]
fn one_open_block_at_the_ceiling_stops_the_session_and_it_can_still_be_ended() {
    const DRAIN: Duration = Duration::from_millis(200);
    let fx = fixture(FakeOptions { pipe_chunks: 2, ..FakeOptions::default() });
    let (sink, seen) = TestSink::new(&fx.host.log);
    let sink = sink.with_pressure_hook(Box::new(|engine, _, _| {
        assert_eq!(evict_closed_commands(engine), 0, "there is nothing to evict");
    }));
    let mut config = fx.config("prog", &[]);
    config.limits.memory_budget_bytes = CEILING;
    config.limits.drain_grace = DRAIN;
    let session = spawn_session(config, Box::new(sink), &fx.runtime).expect("spawned");
    seen.wait_state(SessionState::Running);
    let pty = fx.host.pty(0);
    let program = {
        let pty = pty.clone();
        std::thread::spawn(move || {
            // Bounded: four megabytes of lines at most, less when the output ends.
            for chunk in 0..64 {
                let lines: String =
                    (0..1024).map(|row| line(chunk * 1024 + row) + "\r\n").collect();
                if !pty.emit(lines.as_bytes()) {
                    break;
                }
            }
        })
    };
    seen.wait_info("the ceiling", |info| info.memory_limited);
    wait_until("the reader to pause", || session.stats().reader_paused);
    let held = session.stats();
    assert!(held.memory_bytes <= CEILING + CEILING_SLACK, "{held:?}");
    assert!(seen.pressure_calls() >= 1);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(session.stats(), held, "bounded: nothing grows while the session waits");
    assert_eq!(session.info().state, SessionState::Running);
    // History is readable while the session is held.
    assert_eq!(all_rows(&session)[0], line(0));

    // The way out that exists today: end the session.
    session.terminate(true).expect("accepted");
    let exited = seen.wait_state(SessionState::Exited(ExitStatus::Signaled(9)));
    assert!(exited.output_incomplete, "what was held back is not in the document");
    program.join().expect("the program stopped when its output ended");
    assert_eq!(all_rows(&session)[0], line(0), "what was parsed stays");
    wait_until("the reader to end", || fx.runtime.stats().threads == 1);
}

// ---------------------------------------------------------------------------------------
// Fairness (required test 8)
// ---------------------------------------------------------------------------------------

#[test]
fn a_flooding_session_delays_another_by_at_most_one_parse_turn() {
    const QUANTUM: usize = 4 * 1024;
    const FLOOD_TURNS: usize = 60;
    let fx = fixture(FakeOptions::default());
    let turns = Arc::new(Mutex::new(Vec::<char>::new()));
    let (in_third_turn, third_turn) = mpsc::channel::<()>();
    let (go, may_go) = mpsc::channel::<()>();

    // The noisy session stops inside its third turn until the test lets it go.
    let noisy_hook: EngineHook = {
        let turns = Arc::clone(&turns);
        Box::new(move |_, _| {
            let count = {
                let mut turns = turns.lock().unwrap();
                turns.push('N');
                turns.len()
            };
            if count == 3 {
                in_third_turn.send(()).expect("the test listens");
                let _ = may_go.recv_timeout(PATIENCE);
            }
        })
    };
    let quiet_hook: EngineHook = {
        let turns = Arc::clone(&turns);
        Box::new(move |_, _| turns.lock().unwrap().push('Q'))
    };
    let mut noisy_config = fx.config("prog", &[]);
    noisy_config.limits.parse_quantum_bytes = QUANTUM;
    let (noisy, noisy_seen) = fx.start_with(noisy_config, Some(noisy_hook));
    noisy_seen.wait_state(SessionState::Running);
    let (quiet, quiet_seen) = fx.start_with(fx.config("prog", &[]), Some(quiet_hook));
    quiet_seen.wait_state(SessionState::Running);
    let (noisy_pty, quiet_pty) = (fx.host.pty(0), fx.host.pty(1));

    // Sixty quanta of output for the noisy session, all of it there before it starts.
    let flood = "x".repeat(78) + "\r\n";
    let flood = flood.repeat(QUANTUM * FLOOD_TURNS / 80);
    assert!(noisy_pty.emit(flood.as_bytes()));
    third_turn.recv_timeout(PATIENCE).expect("the noisy session parses");

    // A keystroke's echo arrives for the quiet session while the noisy one holds the turn.
    assert!(quiet_pty.emit(b"k"));
    wait_until("the quiet session to ask for a turn", || fx.runtime.stats().waiting_for_turn == 1);
    go.send(()).expect("the noisy session waits");
    wait_for_row(&quiet, "the echo", |row| row == "k");

    // The noisy session had three turns when the echo arrived, the one in progress
    // included. The very next turn is the quiet session's, with 57 quanta still waiting.
    wait_until("the flood to be parsed", || noisy.stats().bytes_parsed == flood.len() as u64);
    let turns = turns.lock().unwrap().clone();
    assert_eq!(turns[..4], ['N', 'N', 'N', 'Q'], "{turns:?}");
    let noisy_turns = turns.iter().filter(|turn| **turn == 'N').count();
    assert!(noisy_turns >= FLOOD_TURNS, "the flood took {noisy_turns} turns");
    assert!(noisy.stats().parse_turns >= FLOOD_TURNS as u64);
    // The quantum is a budget of work, as the engine counts it: no turn of the flood cost
    // more than the quantum plus the engine's overshoot (at most six grid units of
    // `cols x rows / 16 + 64` for the one sequence that ends a call).
    let stats = noisy.stats();
    assert!(stats.max_turn_work <= (QUANTUM + 6 * (80 * 24 / 16 + 64)) as u64, "{stats:?}");
    assert!(stats.work_units >= stats.bytes_parsed, "a byte costs at least one unit");
}

// ---------------------------------------------------------------------------------------
// Starting: failures, the fallback, the environment (required test 9)
// ---------------------------------------------------------------------------------------

fn env_names(spec: &console_pty::SpawnSpec) -> Vec<String> {
    spec.env.iter().map(|(name, _)| name.to_string_lossy().into_owned()).collect()
}

fn env_value(spec: &console_pty::SpawnSpec, name: &str) -> Option<String> {
    spec.env
        .iter()
        .find(|(key, _)| key.to_string_lossy() == name)
        .map(|(_, value)| value.to_string_lossy().into_owned())
}

fn args(spec: &console_pty::SpawnSpec) -> Vec<String> {
    spec.args.iter().map(|arg| arg.to_string_lossy().into_owned()).collect()
}

#[test]
fn a_missing_program_fails_with_a_typed_reason_and_keeps_an_empty_history() {
    let fx = fixture(FakeOptions::default());
    fx.host.script([SpawnOutcome::NotFound]);
    let (session, seen) = fx.start_with(fx.config("prog", &[]), None);
    let failed = seen.wait_state(SessionState::Failed);
    assert_eq!(failed.failure, Some(FailureReason::ProgramNotFound));
    assert_eq!(failed.launch, Some(LaunchPath::Plain(PlainReason::NotAvailable)));
    assert_eq!(failed.pid, None);
    assert_eq!(seen.states(), [SessionState::Failed]);
    assert_eq!(fx.host.specs().len(), 1, "one attempt, no retry");
    assert_eq!(fx.runtime.stats().threads, 1, "only the worker");

    assert!(all_rows(&session).is_empty());
    assert!(matches!(session.input(A, vec![1]), Err(SessionError::NotRunning { .. })));
    assert!(matches!(session.terminate(true), Err(SessionError::NotRunning { .. })));
    session.remove().expect("a failed session can be removed");
}

#[test]
fn launches_that_cannot_be_tried_fail_before_any_spawn() {
    let fx = fixture(FakeOptions::default());
    let mut relative = fx.config("prog", &[]);
    relative.launch.program = "bash".to_owned();
    let mut wsl = fx.config("prog", &[]);
    wsl.launch.env = ExecEnv::Wsl { distro: "Ubuntu".to_owned() };
    let mut wsl_cwd = fx.config("prog", &[]);
    wsl_cwd.launch.cwd = Some(EnvPath::Wsl { distro: "Ubuntu".into(), path: "/home".into() });
    let mut bad_env = fx.config("prog", &[]);
    bad_env.launch.env_overrides = vec![("A=B".to_owned(), "value".to_owned())];
    for (config, reason) in [
        (relative, FailureReason::ProgramNotAbsolute),
        (wsl, FailureReason::UnsupportedEnvironment),
        (wsl_cwd, FailureReason::UnsupportedEnvironment),
        (bad_env, FailureReason::InvalidEnvironment),
    ] {
        let (_session, seen) = fx.start_with(config, None);
        let failed = seen.wait_state(SessionState::Failed);
        assert_eq!((failed.failure, failed.launch), (Some(reason), None));
    }
    assert!(fx.host.specs().is_empty(), "nothing was started");
}

#[test]
fn a_refused_integrated_launch_is_followed_by_exactly_one_plain_spawn() {
    let fx = fixture(FakeOptions { echo: true, ..FakeOptions::default() });
    fx.host.script([SpawnOutcome::Denied]);
    let user_args = ["-i"];
    let (session, seen) = fx.start_with(fx.config("bash", &user_args), None);
    let running = seen.wait_state(SessionState::Running);
    // The session says which way it was started.
    assert_eq!(running.launch, Some(LaunchPath::Plain(PlainReason::AccessDenied)));
    assert_eq!(running.failure, None);
    assert_eq!(
        PlainReason::ACCESS_DENIED_NOTICE,
        "The system refused to start the shell with Console's integration (access denied; \
         security software can cause this). Started without integration."
    );

    let specs = fx.host.specs();
    assert_eq!(specs.len(), 2, "the integrated launch and one plain one, no third");
    // The first was the plan's launch line, unchanged: bash's init file and the secret.
    assert_eq!(args(&specs[0])[0], "--init-file");
    assert!(env_names(&specs[0]).contains(&TOKEN_ENV.to_owned()));
    // The second is what the user asked for, with nothing added: not an argument, not a
    // variable of the plan.
    assert_eq!(specs[1].program, specs[0].program);
    assert_eq!(args(&specs[1]), user_args);
    let console: Vec<String> =
        env_names(&specs[1]).into_iter().filter(|name| name.starts_with("CONSOLE_")).collect();
    assert_eq!(console, ["CONSOLE_SESSION_ID"]);
    assert_eq!((specs[1].cwd.clone(), specs[1].size), (specs[0].cwd.clone(), specs[0].size));

    // No verifier was made for it: nothing on the verified channel is trusted.
    assert!(fx.verifiers.0.launches.lock().unwrap().is_empty());
    let pty = fx.host.pty(0);
    assert!(pty.emit(b"\x1b]7711;ok;P\x07$ "));
    wait_for_row(&session, "the prompt text", |row| row == "$");
    assert!(fx.verifiers.0.payloads.lock().unwrap().is_empty());
    let kinds = query(&session, |engine| {
        engine.document().blocks().map(|block| block.envelope.kind).collect::<Vec<_>>()
    });
    assert_eq!(kinds, [BlockKind::GenericOutput]);
}

#[test]
fn a_refusal_of_the_plain_spawn_too_fails_the_session_without_a_third_attempt() {
    let fx = fixture(FakeOptions::default());
    fx.host.script([SpawnOutcome::Denied, SpawnOutcome::Denied]);
    let (_session, seen) = fx.start_with(fx.config("bash", &[]), None);
    let failed = seen.wait_state(SessionState::Failed);
    assert_eq!(failed.failure, Some(FailureReason::AccessDenied));
    assert_eq!(failed.launch, Some(LaunchPath::Plain(PlainReason::AccessDenied)));
    assert_eq!(fx.host.specs().len(), 2);

    // A plain launch that is refused has nothing to fall back to: one attempt.
    fx.host.script([SpawnOutcome::Denied]);
    let (_session, seen) = fx.start_with(fx.config("prog", &[]), None);
    let failed = seen.wait_state(SessionState::Failed);
    assert_eq!(failed.failure, Some(FailureReason::AccessDenied));
    assert_eq!(failed.launch, Some(LaunchPath::Plain(PlainReason::NotAvailable)));
    assert_eq!(fx.host.specs().len(), 3);
}

#[test]
fn another_failure_of_the_integrated_launch_is_not_retried() {
    let fx = fixture(FakeOptions::default());
    fx.host.script([SpawnOutcome::NotFound]);
    let (_session, seen) = fx.start_with(fx.config("bash", &[]), None);
    let failed = seen.wait_state(SessionState::Failed);
    assert_eq!(failed.failure, Some(FailureReason::ProgramNotFound));
    assert_eq!(failed.launch, Some(LaunchPath::Integrated(IntegrationLevel::Full)));
    assert_eq!(fx.host.specs().len(), 1);
}

#[test]
fn integration_files_are_written_below_the_integration_directory_only() {
    let fx = fixture(FakeOptions::default());
    let config = fx.config("bash", &[]);
    let dir = config.integration_dir.clone();
    let (_session, seen) = fx.start_with(config, None);
    let running = seen.wait_state(SessionState::Running);
    assert_eq!(running.launch, Some(LaunchPath::Integrated(IntegrationLevel::Full)));
    let init = dir.join("console-init.bash");
    assert!(init.is_file());
    assert_eq!(args(&fx.host.specs()[0]), ["--init-file", &init.to_string_lossy()]);
    // Nothing else appeared next to the integration directory.
    let siblings: Vec<PathBuf> = std::fs::read_dir(fx.dir.path())
        .expect("readable")
        .map(|entry| entry.expect("entry").path())
        .collect();
    assert_eq!(siblings, [dir]);
}

#[test]
fn an_integration_directory_that_cannot_be_used_means_a_plain_start() {
    let fx = fixture(FakeOptions::default());
    // A file where the directory should be: nothing can be written below it.
    let blocked = fx.dir.path().join("blocked");
    std::fs::write(&blocked, b"").expect("written");
    let mut config = fx.config("bash", &["-i"]);
    config.integration_dir = blocked;
    let (_session, seen) = fx.start_with(config, None);
    let running = seen.wait_state(SessionState::Running);
    assert_eq!(running.launch, Some(LaunchPath::Plain(PlainReason::NotPrepared)));
    assert_eq!(args(&fx.host.specs()[0]), ["-i"]);
    assert!(!env_names(&fx.host.specs()[0]).contains(&TOKEN_ENV.to_owned()));
}

#[test]
fn a_session_inherits_no_console_variable_and_gets_its_own() {
    // The daemon's environment, as a login environment that carries it (Linux), with every
    // kind of Console variable in it.
    let fx = fixture_with_env(
        FakeOptions::default(),
        &[
            ("PATH", "somewhere"),
            ("CONSOLE_FOO", "1"),
            ("CONSOLE_SESSION_ID", "the session the daemon was started from"),
            ("CONSOLE_BOOTSTRAP_TOKEN", "00000000000000000000000000000000"),
            ("CONSOLE_REKEY_SOURCE", "none"),
            ("console_lower_case", "reserved all the same"),
            ("CONSOLE_CROP_TOKEN", "secret"),
            ("CONSOLE_INTERNAL_KEY", "secret"),
            ("CONSOLE_LOG", "trace"),
            ("TERM", "dumb"),
            ("EDITOR", "vi"),
        ],
    );
    // Plain: the only Console variable is the session's own id.
    let mut plain = fx.config("prog", &[]);
    // Reserved names are no more accepted from a launch spec than from the environment.
    plain.launch.env_overrides = vec![
        ("EDITOR".to_owned(), "hx".to_owned()),
        ("CONSOLE_BOOTSTRAP_TOKEN".to_owned(), "11111111111111111111111111111111".to_owned()),
        ("Console_Session_Id".to_owned(), "another session".to_owned()),
    ];
    let plain_id = plain.id;
    let (_session, seen) = fx.start_with(plain, None);
    seen.wait_state(SessionState::Running);
    let spec = &fx.host.specs()[0];
    let console = |spec: &console_pty::SpawnSpec| -> Vec<String> {
        let mut names: Vec<String> = env_names(spec)
            .into_iter()
            .filter(|name| name.to_ascii_uppercase().starts_with("CONSOLE_"))
            .collect();
        names.sort();
        names
    };
    assert_eq!(console(spec), ["CONSOLE_SESSION_ID"]);
    assert_eq!(env_value(spec, "CONSOLE_SESSION_ID"), Some(plain_id.to_string()));
    assert_eq!(env_value(spec, "PATH").as_deref(), Some("somewhere"));
    assert_eq!(env_value(spec, "TERM").as_deref(), Some("xterm-256color"));
    assert_eq!(env_value(spec, "COLORTERM").as_deref(), Some("truecolor"));
    assert_eq!(env_value(spec, "TERM_PROGRAM").as_deref(), Some("Console"));
    assert!(env_value(spec, "TERM_PROGRAM_VERSION").is_some());
    assert_eq!(env_value(spec, "EDITOR").as_deref(), Some("hx"), "the launch spec's override");

    // Integrated: plus exactly what the injection plan sets, with a fresh secret.
    let (_session, seen) = fx.start_with(fx.config("bash", &["--login"]), None);
    seen.wait_state(SessionState::Running);
    let spec = &fx.host.specs()[1];
    assert_eq!(
        console(spec),
        ["CONSOLE_BASH_LOGIN", "CONSOLE_BOOTSTRAP_TOKEN", "CONSOLE_SESSION_ID"]
    );
    let secret = env_value(spec, TOKEN_ENV).expect("set by the plan");
    assert_eq!(secret.len(), 32);
    assert_ne!(secret, "00000000000000000000000000000000", "never the inherited one");
    // The secret is in the child's environment and nowhere in what the session reports.
    let reported = format!("{:?} {:?}", seen.infos(), fx.runtime);
    assert!(!reported.contains(&secret));

    // Without a working directory in the launch spec the session starts in no directory of
    // the daemon's choosing: none is named when the environment has no home.
    assert_eq!(spec.cwd, None);
}

#[test]
fn a_session_without_a_working_directory_starts_in_the_users_home() {
    let home = tempfile::tempdir().expect("temp dir");
    let home_text = home.path().to_string_lossy().into_owned();
    let fx = fixture_with_env(FakeOptions::default(), &[("HOME", &home_text)]);
    let (_session, seen) = fx.start_with(fx.config("prog", &[]), None);
    seen.wait_state(SessionState::Running);
    assert_eq!(fx.host.specs()[0].cwd.as_deref(), Some(home.path()));

    let mut elsewhere = fx.config("prog", &[]);
    elsewhere.launch.cwd = Some(EnvPath::Host(fx.dir.path().to_path_buf()));
    let (_session, seen) = fx.start_with(elsewhere, None);
    seen.wait_state(SessionState::Running);
    assert_eq!(fx.host.specs()[1].cwd.as_deref(), Some(fx.dir.path()));
}

// ---------------------------------------------------------------------------------------
// The verified channel
// ---------------------------------------------------------------------------------------

#[test]
fn an_integrated_session_gets_verified_blocks_and_its_channel_ends_with_the_shell() {
    let fx = fixture(FakeOptions::default());
    let (session, seen) = fx.start_with(fx.config("bash", &[]), None);
    seen.wait_state(SessionState::Running);
    assert_eq!(*fx.verifiers.0.launches.lock().unwrap(), [4242]);
    let pty = fx.host.pty(0);
    let osc = |payload: &str| format!("\x1b]7711;{payload}\x07");
    let stream = [
        osc("ok;W;/home/me"),
        osc("ok;P"),
        "$ ".to_owned(),
        osc("ok;I"),
        "echo hi\r\n".to_owned(),
        osc("ok;X;echo hi"),
        "hi\r\n".to_owned(),
        osc("ok;E;0"),
        osc("ok;P"),
        "$ ".to_owned(),
        osc("ok;I"),
    ]
    .concat();
    assert!(pty.emit(stream.as_bytes()));
    seen.wait_info("the working directory", |info| info.cwd.is_some());
    let info = session.info();
    let cwd = info.cwd.expect("reported");
    assert_eq!((cwd.path.as_str(), cwd.trust), ("/home/me", Trust::Verified));
    // Neither the path nor a title can reach a log through `Debug`.
    assert!(!format!("{:?}", session.info()).contains("/home/me"));

    wait_until("the second prompt", || query(&session, |engine| engine.document().len()) == 4);
    let blocks = query(&session, |engine| {
        engine
            .document()
            .blocks()
            .map(|block| {
                let command = block.command.as_ref();
                (
                    block.envelope.kind,
                    block.envelope.trust,
                    command.and_then(|record| record.command.clone()).map(|text| text.value),
                    command.and_then(|record| record.exit).map(|exit| exit.value),
                )
            })
            .collect::<Vec<_>>()
    });
    assert_eq!(
        blocks,
        [
            (BlockKind::Prompt, Trust::Verified, None, None),
            (
                BlockKind::Command,
                Trust::Verified,
                Some("echo hi".to_owned()),
                Some(ExitInfo::Code(0))
            ),
            (BlockKind::TerminalOutput, Trust::Verified, None, None),
            (BlockKind::Prompt, Trust::Verified, None, None),
        ]
    );
    assert!(!fx.verifiers.0.shell_exited.load(Ordering::SeqCst), "the shell is still there");
    assert_eq!(session.info().verification, SessionVerification::Verified);
    let pending = seen.infos().first().map(|info| info.verification);
    assert_eq!(pending, Some(SessionVerification::Pending), "before the shell announced itself");

    // The shell exits: the channel ends, and what was verified stays verified.
    pty.exit(ExitStatus::Code(0));
    let exited = seen.wait_state(SessionState::Exited(ExitStatus::Code(0)));
    assert!(fx.verifiers.0.shell_exited.load(Ordering::SeqCst));
    assert_eq!(fx.verifiers.0.after_exit.load(Ordering::SeqCst), 0);
    // "Verification ended", which is not "verification lost": every label stays.
    assert_eq!(exited.verification, SessionVerification::Ended);
    assert!(seen.losses().is_empty());
    let trusts = query(&session, |engine| {
        engine.document().blocks().map(|block| block.envelope.trust).collect::<Vec<_>>()
    });
    assert_eq!(trusts, [Trust::Verified; 4]);
}

/// The shell's last bytes can arrive after its exit was seen (two threads, one
/// pseudoterminal). They are still the shell's: the channel ends with the output.
#[test]
fn markers_that_arrive_between_the_exit_and_the_end_of_the_output_are_the_shells() {
    let fx = fixture(FakeOptions::default());
    let mut config = fx.config("bash", &[]);
    config.limits.exit_settle = Duration::from_secs(3600);
    let (session, seen) = fx.start_with(config, None);
    seen.wait_state(SessionState::Running);
    let pty = fx.host.pty(0);
    let osc = |payload: &str| format!("\x1b]7711;{payload}\x07");
    assert!(pty.emit([osc("ok;P"), "$ ".to_owned(), osc("ok;I")].concat().as_bytes()));
    wait_for_row(&session, "the prompt", |row| row == "$");

    // The exit is seen first; the last command's markers are still in the terminal.
    pty.hold();
    pty.exit(ExitStatus::Code(0));
    wait_until("the session to see the exit", || fx.host.log.count(&Entry::Terminate) == 1);
    assert!(pty.emit([osc("ok;X;exit"), "bye\r\n".to_owned(), osc("ok;E;0")].concat().as_bytes()));
    pty.release();
    let exited = seen.wait_state(SessionState::Exited(ExitStatus::Code(0)));
    assert_eq!(exited.verification, SessionVerification::Ended);
    assert_eq!(fx.verifiers.0.after_exit.load(Ordering::SeqCst), 0, "nothing was turned away");
    assert!(seen.losses().is_empty());
    let last_command = query(&session, |engine| {
        let record =
            engine.document().blocks().filter_map(|block| block.command.clone()).next_back();
        record.map(|record| {
            (record.command.map(|text| text.value), record.exit.map(|exit| exit.value))
        })
    });
    assert_eq!(last_command, Some((Some("exit".to_owned()), Some(ExitInfo::Code(0)))));
}

/// When something keeps the terminal open after the shell is gone, the channel ends after
/// the settle time: what arrives later is not the shell's, and is ignored without any loss
/// of trust in what the shell reported.
#[test]
fn a_terminal_that_stays_open_after_the_shell_has_a_channel_that_ends_anyway() {
    let fx = fixture(FakeOptions::default());
    let mut config = fx.config("bash", &[]);
    config.limits.exit_settle = Duration::from_millis(50);
    let (session, seen) = fx.start_with(config, None);
    seen.wait_state(SessionState::Running);
    let pty = fx.host.pty(0);
    assert!(pty.emit(b"\x1b]7711;ok;P\x07$ \x1b]7711;ok;I\x07"));
    wait_for_row(&session, "the prompt", |row| row == "$");

    pty.hold();
    pty.exit(ExitStatus::Code(0));
    wait_until("the channel to end", || fx.verifiers.0.shell_exited.load(Ordering::SeqCst));
    assert_eq!(session.info().state, SessionState::Running, "the output has not ended");
    wait_until("the session to say so", || {
        session.info().verification == SessionVerification::Ended
    });
    assert!(seen.losses().is_empty(), "the engine is not told, and need not be");
    // A survivor imitates the shell: nothing comes of it. The verifier answers the first
    // payload with the reason that withdraws no label, and the engine asks no more.
    assert!(pty.emit(b"\x1b]7711;ok;X;forged\x07\r\nforged output\r\n\x1b]7711;poison\x07"));
    wait_for_row(&session, "the survivor's output", |row| row == "forged output");
    assert_eq!(fx.verifiers.0.after_exit.load(Ordering::SeqCst), 1);
    assert_eq!(seen.losses(), [VerificationLoss::Revoked]);
    assert_eq!(session.info().verification, SessionVerification::Ended, "ended, not lost");
    let (commands, prompt_trust) = query(&session, |engine| {
        let mut blocks = engine.document().blocks();
        let prompt_trust = blocks.next().map(|block| block.envelope.trust);
        let commands = engine.document().blocks().filter(|block| block.command.is_some()).count();
        (commands, prompt_trust)
    });
    assert_eq!(commands, 0, "no command block from a marker that is not the shell's");
    assert_eq!(prompt_trust, Some(Trust::Verified), "what the shell reported keeps its label");
    pty.release();
    seen.wait_state(SessionState::Exited(ExitStatus::Code(0)));
}

/// `console_shell` "What the caller must do", item 3: a shell that does not announce itself
/// within the start-up deadline loses its token.
#[test]
fn a_shell_that_does_not_announce_itself_in_time_loses_its_token() {
    const DEADLINE: Duration = Duration::from_millis(150);
    let fx = fixture(FakeOptions::default());
    let mut config = fx.config("bash", &[]);
    config.limits.hello_timeout = DEADLINE;
    let started = Instant::now();
    let (session, seen) = fx.start_with(config, None);
    let running = seen.wait_state(SessionState::Running);
    assert_eq!(running.verification, SessionVerification::Pending);
    let revoked = SessionVerification::Lost(VerificationLoss::Revoked);
    let info = seen.wait_info("the deadline", |info| info.verification == revoked);
    assert!(started.elapsed() >= DEADLINE);
    assert_eq!(info.state, SessionState::Running, "the session carries on");
    assert!(seen.events().is_empty(), "nothing happened in the document");

    // The late announcement is told to the engine as what it is.
    let pty = fx.host.pty(0);
    assert!(pty.emit(b"\x1b]7711;ok;P\x07late\r\n"));
    wait_for_row(&session, "the output", |row| row == "late");
    assert_eq!(seen.losses(), [VerificationLoss::Revoked]);
    assert_eq!(session.info().verification, revoked);

    // One deadline, served once: the worker does not keep waking for it.
    let before = session.stats().worker_wakeups;
    std::thread::sleep(DEADLINE * 2);
    assert_eq!(session.stats().worker_wakeups, before);
}

#[test]
fn a_shell_that_announced_itself_keeps_its_channel_past_the_deadline() {
    const DEADLINE: Duration = Duration::from_millis(150);
    let fx = fixture(FakeOptions::default());
    let mut config = fx.config("bash", &[]);
    config.limits.hello_timeout = DEADLINE;
    let (session, seen) = fx.start_with(config, None);
    seen.wait_state(SessionState::Running);
    assert!(fx.host.pty(0).emit(b"\x1b]7711;ok;P\x07$ "));
    seen.wait_info("the announcement", |info| info.verification == SessionVerification::Verified);
    std::thread::sleep(DEADLINE * 3);
    assert_eq!(session.info().verification, SessionVerification::Verified);
    // A session without integration has no channel and no deadline.
    let (plain, plain_seen, _pty) = {
        let (session, seen) = fx.start_with(fx.config("prog", &[]), None);
        seen.wait_state(SessionState::Running);
        (session, seen, ())
    };
    assert_eq!(plain.info().verification, SessionVerification::Unavailable);
    assert_eq!(plain_seen.infos().len(), 1);
}

/// `cmd.exe` is integrated through its prompt and has no script that could take a token:
/// it gets none, and it has no verified channel that could be lost.
#[test]
fn a_shell_that_is_integrated_without_a_token_has_no_verified_channel() {
    let fx = fixture(FakeOptions::default());
    let mut config = fx.config("cmd.exe", &[]);
    config.limits.hello_timeout = Duration::from_millis(50);
    let (session, seen) = fx.start_with(config, None);
    let running = seen.wait_state(SessionState::Running);
    assert_eq!(running.launch, Some(LaunchPath::Integrated(IntegrationLevel::Partial)));
    assert_eq!(running.verification, SessionVerification::Unavailable);
    let spec = &fx.host.specs()[0];
    assert!(env_value(spec, "PROMPT").is_some(), "the plan's prompt markers");
    assert_eq!(env_value(spec, TOKEN_ENV), None);
    assert!(fx.verifiers.0.launches.lock().unwrap().is_empty(), "no verifier was made");
    // No deadline runs for it.
    std::thread::sleep(Duration::from_millis(250));
    assert_eq!(session.info().verification, SessionVerification::Unavailable);
    assert_eq!(seen.infos().len(), 1);
}

// ---------------------------------------------------------------------------------------
// The verified channel through the real adapter (`ShellAuth` over `console_shell`)
// ---------------------------------------------------------------------------------------

const NONCE: &str = "fedcba9876543210fedcba9876543210";
const OTHER_NONCE: &str = "00112233445566778899aabbccddeeff";

/// An OSC 7711 with `payload`.
fn osc(payload: &str) -> String {
    format!("\x1b]7711;{payload}\x07")
}

fn base64url(text: &str) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(text)
}

/// Starts `pwsh` (by name only: the scripted terminal starts nothing) with the real
/// adapter, and returns the start-up token the session put into the child's environment.
fn start_with_real_auth(
    tweak: impl FnOnce(&mut SessionConfig),
) -> (Fixture, SessionHandle, Recorder, FakePty, String) {
    let fx =
        fixture_with(FakeOptions::default(), &[("PATH", "nowhere")], Some(Arc::new(ShellAuth)));
    let mut config = fx.config("pwsh", &[]);
    tweak(&mut config);
    let (session, seen) = fx.start_with(config, None);
    let running = seen.wait_state(SessionState::Running);
    assert_eq!(running.launch, Some(LaunchPath::Integrated(IntegrationLevel::Full)));
    assert_eq!(running.verification, SessionVerification::Pending);
    let token = env_value(&fx.host.specs()[0], TOKEN_ENV).expect("the plan sets the token");
    let pty = fx.host.pty(0);
    (fx, session, seen, pty, token)
}

type BlockSummary = (BlockKind, Trust, Option<String>, Option<ExitInfo>);

fn block_summaries(session: &SessionHandle) -> Vec<BlockSummary> {
    query(session, |engine| {
        engine
            .document()
            .blocks()
            .map(|block| {
                let command = block.command.as_ref();
                (
                    block.envelope.kind,
                    block.envelope.trust,
                    command.and_then(|record| record.command.clone()).map(|text| text.value),
                    command.and_then(|record| record.exit).map(|exit| exit.value),
                )
            })
            .collect()
    })
}

#[test]
fn the_real_adapter_verifies_a_shell_and_a_second_hello_loses_it_with_the_reason() {
    let (_fx, session, seen, pty, token) = start_with_real_auth(|_| {});
    // Nothing is verified before the hello, whatever is presented.
    assert!(pty.emit(osc(&format!("{token};P")).as_bytes()));
    assert!(pty.emit(osc(&format!("{NONCE};P")).as_bytes()));

    let hello = osc(&format!("{token};H;pwsh;31337;2;full;n={NONCE}"));
    let marker = |verb: &str| osc(&format!("{NONCE};{verb}"));
    let stream = [
        hello,
        marker(&format!("W;{}", base64url("C:\\src"))),
        marker("P"),
        "PS> ".to_owned(),
        marker("I"),
        "echo hi\r\n".to_owned(),
        marker(&format!("X;{}", base64url("echo hi"))),
        "hi\r\n".to_owned(),
        marker("E;0"),
        marker("P"),
        "PS> ".to_owned(),
        marker("I"),
    ]
    .concat();
    assert!(pty.emit(stream.as_bytes()));
    let verified = seen
        .wait_info("the announcement", |info| info.verification == SessionVerification::Verified);
    assert_eq!(verified.state, SessionState::Running);
    wait_until("the second prompt", || block_summaries(&session).len() == 4);
    assert_eq!(
        block_summaries(&session),
        [
            (BlockKind::Prompt, Trust::Verified, None, None),
            (
                BlockKind::Command,
                Trust::Verified,
                Some("echo hi".to_owned()),
                Some(ExitInfo::Code(0))
            ),
            (BlockKind::TerminalOutput, Trust::Verified, None, None),
            (BlockKind::Prompt, Trust::Verified, None, None),
        ]
    );
    let cwd = session.info().cwd.expect("reported");
    assert_eq!((cwd.path.as_str(), cwd.trust), ("C:\\src", Trust::Verified));
    let hellos = seen
        .events()
        .iter()
        .filter(|kind| matches!(kind, EventKind::ShellHello { shell, .. } if shell == "pwsh"))
        .count();
    assert_eq!(hellos, 1);

    // Something else holds the token and says hello: nobody can tell which is the shell.
    assert!(pty.emit(osc(&format!("{token};H;pwsh;31337;2;full;n={OTHER_NONCE}")).as_bytes()));
    let lost = SessionVerification::Lost(VerificationLoss::ConflictingHello);
    let info = seen.wait_info("the conflict", |info| info.verification == lost);
    assert_eq!(info.state, SessionState::Running, "the session carries on");
    assert_eq!(seen.losses(), [VerificationLoss::ConflictingHello]);
    // The label is withdrawn from everything the session reported, closed blocks included,
    // and from what the session itself reports with a label.
    let blocks = block_summaries(&session);
    assert!(blocks.iter().all(|block| block.1 == Trust::Unverified), "{blocks:?}");
    assert_eq!(blocks[1].2.as_deref(), Some("echo hi"), "content stays");
    let cwd = session.info().cwd.expect("the last directory is kept");
    assert_eq!((cwd.path.as_str(), cwd.trust), ("C:\\src", Trust::Unverified));

    // Neither nonce is worth anything now: what follows is not verified.
    let later =
        [osc(&format!("{NONCE};P")), osc(&format!("{OTHER_NONCE};P")), "after\r\n".to_owned()]
            .concat();
    assert!(pty.emit(later.as_bytes()));
    wait_for_row(&session, "the later output", |row| row == "after");
    let blocks = block_summaries(&session);
    let after = blocks.last().expect("a block for the later output");
    assert_ne!(after.1, Trust::Verified, "{blocks:?}");
    assert_eq!(session.info().verification, lost);
    // The secrets are in the child's environment and in the stream, nowhere in a report.
    let reported = format!("{:?} {:?}", seen.infos(), session.stats());
    assert!(!reported.contains(&token) && !reported.contains(NONCE));
}

/// The mapping the author of `SessionAuth` flagged as untested, seen through the engine: a
/// shell at the partial level sends no output start, so its input start is prompt-level and
/// the command block opens there. Its exit code arrives with `E`.
#[test]
fn a_shell_at_the_partial_level_gets_command_blocks_from_its_input_starts() {
    let (_fx, session, seen, pty, token) = start_with_real_auth(|_| {});
    let marker = |verb: &str| osc(&format!("{NONCE};{verb}"));
    let stream = [
        osc(&format!("{token};H;powershell;31337;2;partial;n={NONCE}")),
        marker("P"),
        "PS> ".to_owned(),
        marker("I"),
        "echo hi\r\nhi\r\n".to_owned(),
        marker("E;0"),
        marker("P"),
        "PS> ".to_owned(),
    ]
    .concat();
    assert!(pty.emit(stream.as_bytes()));
    seen.wait_info("the announcement", |info| info.verification == SessionVerification::Verified);
    wait_until("the second prompt", || {
        block_summaries(&session).iter().filter(|block| block.0 == BlockKind::Prompt).count() == 2
    });
    let blocks = block_summaries(&session);
    let kinds: Vec<BlockKind> = blocks.iter().map(|block| block.0).collect();
    assert_eq!(
        kinds,
        [BlockKind::Prompt, BlockKind::Command, BlockKind::TerminalOutput, BlockKind::Prompt]
    );
    assert!(blocks.iter().all(|block| block.1 == Trust::Verified), "{blocks:?}");
    // No command text was sent, and none is invented (spec §5.4 rule 6).
    assert_eq!(blocks[1].2, None);
    // What the engine's prompt-level context does with the code that `E` carries: recorded
    // here, decided there (ADR-021 §2).
    assert_eq!(blocks[1].3, PARTIAL_LEVEL_EXIT, "{blocks:?}");
    assert_eq!(all_rows(&session), ["PS>", "echo hi", "hi", "PS>"]);
}

#[test]
fn the_real_adapter_revokes_a_token_that_was_not_used_in_time() {
    let (_fx, session, seen, pty, token) = start_with_real_auth(|config| {
        config.limits.hello_timeout = Duration::from_millis(100);
    });
    let revoked = SessionVerification::Lost(VerificationLoss::Revoked);
    seen.wait_info("the deadline", |info| info.verification == revoked);
    // The genuine hello, too late: the token is dead, and so is the nonce it announces.
    let late = [
        osc(&format!("{token};H;pwsh;31337;2;full;n={NONCE}")),
        osc(&format!("{NONCE};P")),
        "PS> ".to_owned(),
    ]
    .concat();
    assert!(pty.emit(late.as_bytes()));
    wait_for_row(&session, "the prompt text", |row| row == "PS>");
    assert_eq!(session.info().verification, revoked);
    let blocks = block_summaries(&session);
    assert!(blocks.iter().all(|block| block.1 != Trust::Verified), "{blocks:?}");
    assert_eq!(seen.losses(), [VerificationLoss::Revoked]);
}

#[test]
fn a_poisoned_verifier_surfaces_as_verification_lost_and_the_session_carries_on() {
    let fx = fixture(FakeOptions { echo: true, ..FakeOptions::default() });
    let (session, seen) = fx.start_with(fx.config("bash", &[]), None);
    seen.wait_state(SessionState::Running);
    let pty = fx.host.pty(0);
    assert!(pty.emit(b"\x1b]7711;ok;P\x07$ \x1b]7711;ok;I\x07"));
    wait_for_row(&session, "the prompt", |row| row == "$");
    assert_eq!(session.info().verification, SessionVerification::Verified);

    assert!(pty.emit(b"\x1b]7711;poison\x07"));
    let lost = SessionVerification::Lost(VerificationLoss::ConflictingHello);
    let info = seen.wait_info("verification lost", |info| info.verification == lost);
    assert_eq!(info.state, SessionState::Running, "the session carries on");
    assert_eq!(seen.losses(), [VerificationLoss::ConflictingHello]);
    let trusts = query(&session, |engine| {
        engine.document().blocks().map(|block| block.envelope.trust).collect::<Vec<_>>()
    });
    assert_eq!(trusts, [Trust::Unverified], "the label is withdrawn from the prompt block");

    // Still a working terminal: input is written, output is parsed, the exit is reported.
    session.input(A, b"still works\r\n".to_vec()).expect("accepted");
    wait_for_row(&session, "the echo", |row| row == "still works");
    // The engine does not ask the verifier again.
    let asked = fx.verifiers.0.payloads.lock().unwrap().len();
    assert!(pty.emit(b"\x1b]7711;ok;P\x07"));
    assert!(pty.emit(b"more\r\n"));
    wait_for_row(&session, "later output", |row| row == "more");
    assert_eq!(fx.verifiers.0.payloads.lock().unwrap().len(), asked);
    pty.exit(ExitStatus::Code(7));
    seen.wait_state(SessionState::Exited(ExitStatus::Code(7)));
}

#[test]
fn the_title_and_modes_a_program_sets_are_reported() {
    let fx = fixture(FakeOptions::default());
    let (session, seen, pty) = fx.start(|_| {});
    assert!(pty.emit(b"\x1b]2;build: 3 of 7\x07\x1b[?2004h"));
    let info = seen.wait_info("the title and the mode", |info| {
        info.title.is_some() && info.modes.bracketed_paste
    });
    assert_eq!(info.title.as_deref(), Some("build: 3 of 7"));
    assert!(!format!("{info:?}").contains("build"), "a title never reaches a log");
    assert_eq!(session.info().title, info.title);
}

// ---------------------------------------------------------------------------------------
// Engine calls, deadlines, and idleness (required test 10)
// ---------------------------------------------------------------------------------------

#[test]
fn engine_calls_run_in_order_and_their_queue_is_bounded() {
    let fx = fixture(FakeOptions::default());
    let (session, _seen, _pty) = fx.start(|config| config.limits.max_engine_calls = 2);
    let (entered, in_first) = mpsc::channel::<()>();
    let (release, released) = mpsc::channel::<()>();
    let order = Arc::new(Mutex::new(Vec::new()));
    let record = |name: u8| -> EngineCall {
        let order = Arc::clone(&order);
        Box::new(move |_| order.lock().unwrap().push(name))
    };
    session
        .with_engine(Box::new(move |_| {
            entered.send(()).expect("the test listens");
            let _ = released.recv_timeout(PATIENCE);
        }))
        .expect("accepted");
    in_first.recv_timeout(PATIENCE).expect("the worker runs the call");
    session.with_engine(record(1)).expect("room");
    session.with_engine(record(2)).expect("room");
    assert!(matches!(session.with_engine(record(3)), Err(SessionError::Busy)));
    release.send(()).expect("the call waits");
    wait_until("the calls to run", || order.lock().unwrap().len() == 2);
    assert_eq!(*order.lock().unwrap(), [1, 2]);
    session.with_engine(record(4)).expect("room again");
    wait_until("the last call", || order.lock().unwrap().len() == 3);
}

/// A sink with a deadline: `on_deadline` is counted; the deadline moves only if `moves`.
struct DeadlineSink {
    deadline: Option<Timestamp>,
    moves: bool,
    served: Arc<AtomicUsize>,
    started: Arc<AtomicBool>,
}

impl SessionSink for DeadlineSink {
    fn on_engine(
        &mut self,
        _: &mut dyn EngineAccess,
        _: &[console_blocks::EngineEvent],
        _: Timestamp,
    ) {
    }

    fn on_state(&mut self, info: &SessionInfo) {
        if info.state == SessionState::Running {
            self.started.store(true, Ordering::SeqCst);
        }
    }

    fn next_deadline(&self) -> Option<Timestamp> {
        self.deadline
    }

    fn on_deadline(&mut self, engine: &mut dyn EngineAccess, now: Timestamp) {
        assert!(self.deadline.is_some_and(|at| at <= now), "called before its time");
        assert_eq!(engine.size(), (80, 24));
        self.served.fetch_add(1, Ordering::SeqCst);
        if self.moves {
            self.deadline = None;
        }
    }
}

fn wall_clock_in(delay: Duration) -> Timestamp {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).expect("clock");
    Timestamp((now + delay).as_millis() as u64)
}

#[test]
fn the_sinks_deadline_is_served_once_at_its_time_without_polling() {
    let fx = fixture(FakeOptions::default());
    for moves in [true, false] {
        let served = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(AtomicBool::new(false));
        let sink = DeadlineSink {
            deadline: Some(wall_clock_in(Duration::from_millis(150))),
            moves,
            served: Arc::clone(&served),
            started: Arc::clone(&started),
        };
        let session =
            spawn_session(fx.config("prog", &[]), Box::new(sink), &fx.runtime).expect("spawned");
        wait_until("the session to run", || started.load(Ordering::SeqCst));
        wait_until("the deadline to be served", || served.load(Ordering::SeqCst) == 1);
        // A deadline that does not move after it was served is a defect of the sink; the
        // worker serves it once and then waits, it does not spin on it.
        let before = session.stats().worker_wakeups;
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(served.load(Ordering::SeqCst), 1, "moves: {moves}");
        assert_eq!(session.stats().worker_wakeups, before, "moves: {moves}");
    }
}

#[test]
fn an_idle_session_wakes_no_thread() {
    let fx = fixture(FakeOptions { echo: true, ..FakeOptions::default() });
    let (session, seen, pty) = fx.start(|_| {});
    session.input(A, b"warm up\r\n".to_vec()).expect("accepted");
    wait_for_row(&session, "the echo", |row| row == "warm up");
    // Quiet from here on. Every loop of every session thread counts its passes.
    wait_until("the session to settle", || {
        let before = session.stats();
        std::thread::sleep(Duration::from_millis(50));
        before == session.stats()
    });
    let before = (session.stats(), fx.runtime.stats(), pty.taken());
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!((session.stats(), fx.runtime.stats(), pty.taken()), before);
    assert_eq!(seen.states(), [SessionState::Running]);
}
