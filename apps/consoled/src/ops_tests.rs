//! Tests for the operation log: operation IDs, sequenced IDs, bounds, and the window (spec
//! §7.5).

use std::collections::HashSet;

use super::*;

fn id(n: u32) -> OperationKey {
    let mut bytes = [0; 16];
    bytes[..4].copy_from_slice(&n.to_be_bytes());
    OperationKey::Unique(OperationId::from_bytes(bytes))
}

fn seq(stream: StreamId, counter: u64) -> OperationKey {
    OperationKey::Sequenced(SequencedId { stream, counter })
}

fn stop(force: bool) -> Request {
    Request::StopDaemon(pb::StopDaemon { force, hand_over: false })
}

fn stopping() -> Answer {
    Answer::DaemonStopping(pb::DaemonStopping { ending_kernels: Vec::new() })
}

fn refused() -> Answer {
    Answer::Error(RemoteError::new(ErrorCode::Busy, "kernel sessions are live").into())
}

fn create_workspace() -> Request {
    Request::CreateWorkspace(pb::CreateWorkspace { name: "w".into(), roots: Vec::new() })
}

fn input() -> Request {
    Request::Input(pb::Input::default())
}

fn accepted(seq: u64) -> Answer {
    Answer::InputAccepted(pb::InputAccepted { seq })
}

#[test]
fn a_repeated_id_gets_the_first_answer_whatever_it_was() {
    let mut log = OperationLog::default();
    assert_eq!(log.check(1, id(1), &stop(false)).unwrap(), Check::New);
    log.remember(1, id(1), &stop(false), &refused());
    // The first answer was an error: a repeat gets the same error, it is not tried again.
    assert_eq!(log.check(1, id(1), &stop(false)).unwrap(), Check::Repeat(Box::new(refused())));
    // Across connections too: the client reconnected.
    assert_eq!(log.check(2, id(1), &stop(false)).unwrap(), Check::Repeat(Box::new(refused())));
    // A second `remember` under the same ID does not replace the first answer.
    log.remember(2, id(1), &stop(false), &stopping());
    assert_eq!(log.check(2, id(1), &stop(false)).unwrap(), Check::Repeat(Box::new(refused())));
    assert_eq!(log.len(), 1);
}

#[test]
fn an_id_reused_for_another_kind_of_request_is_unsupported() {
    let mut log = OperationLog::default();
    log.remember(1, id(1), &stop(true), &stopping());
    let error = log.check(1, id(1), &create_workspace()).unwrap_err();
    assert_eq!(error.code, ErrorCode::Unsupported);
    // The same kind with other arguments is the same operation: the first answer stands.
    assert_eq!(log.check(1, id(1), &stop(false)).unwrap(), Check::Repeat(Box::new(stopping())));
}

#[tokio::test(start_paused = true)]
async fn ids_are_remembered_for_the_whole_window_and_its_margin_and_then_forgotten() {
    let mut log = OperationLog::default();
    assert_eq!(IDEMPOTENCY_WINDOW, Duration::from_secs(300), "spec §7.5: 5 minutes");
    // A client repeats within the window minus the margin; a late repeat is still recognised.
    let kept = IDEMPOTENCY_WINDOW + IDEMPOTENCY_MARGIN;
    assert_eq!(log.window, kept);
    log.remember(1, id(1), &stop(false), &stopping());
    tokio::time::advance(kept - Duration::from_millis(1)).await;
    assert_eq!(log.check(1, id(1), &stop(false)).unwrap(), Check::Repeat(Box::new(stopping())));
    tokio::time::advance(Duration::from_millis(1)).await;
    assert_eq!(log.check(1, id(1), &stop(false)).unwrap(), Check::New);
    assert!(log.is_empty());
    assert_eq!(log.bytes(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_full_log_refuses_new_ids_and_never_forgets_a_young_one() {
    let mut log = OperationLog::default();
    for n in 0..MAX_OPERATIONS as u32 {
        // Spread over the connections, so no share is the limit.
        let conn = u64::from(n) / MAX_OPERATIONS_PER_CONNECTION as u64;
        log.remember(conn, id(n), &stop(false), &stopping());
    }
    let full = log.check(99, id(999_999), &stop(false)).unwrap_err();
    assert_eq!(full.code, ErrorCode::QuotaExceeded);
    // What is remembered is still answered.
    assert_eq!(log.check(99, id(0), &stop(false)).unwrap(), Check::Repeat(Box::new(stopping())));
    // Once the window and its margin have passed, the old IDs make room.
    tokio::time::advance(IDEMPOTENCY_WINDOW + IDEMPOTENCY_MARGIN).await;
    assert_eq!(log.check(99, id(999_999), &stop(false)).unwrap(), Check::New);
    assert!(log.is_empty());
}

#[test]
fn one_connection_holds_at_most_its_share() {
    let mut log = OperationLog::default();
    for n in 0..MAX_OPERATIONS_PER_CONNECTION as u32 {
        assert_eq!(log.check(7, id(n), &stop(false)).unwrap(), Check::New);
        log.remember(7, id(n), &stop(false), &stopping());
    }
    let refused = log.check(7, id(999_999), &stop(false)).unwrap_err();
    assert_eq!(refused.code, ErrorCode::QuotaExceeded);
    // Another connection is not affected, and repeats still work, also from it.
    assert_eq!(log.check(8, id(999_999), &stop(false)).unwrap(), Check::New);
    assert_eq!(log.check(8, id(5), &stop(false)).unwrap(), Check::Repeat(Box::new(stopping())));
}

#[test]
fn large_answers_count_against_the_byte_bounds() {
    let mut log = OperationLog::default();
    let large =
        Answer::Error(RemoteError::new(ErrorCode::Unsupported, "x".repeat(64 * 1024)).into());
    let mut n = 0;
    while log.check(3, id(n), &stop(false)).is_ok() {
        log.remember(3, id(n), &stop(false), &large);
        n += 1;
    }
    assert!(log.bytes() >= MAX_ANSWER_BYTES_PER_CONNECTION);
    assert!(log.bytes() < MAX_ANSWER_BYTES_PER_CONNECTION + 70 * 1024);
    assert!((n as usize) < MAX_OPERATIONS_PER_CONNECTION, "the bytes were the bound");
    assert_eq!(log.check(4, id(n), &stop(false)).unwrap(), Check::New);
}

// --- sequenced IDs ---------------------------------------------------------------------------

#[test]
fn steady_typing_on_a_stream_never_fills_the_log() {
    // Plan decision 1: far more keystrokes than the log holds operation IDs, on one stream.
    let mut log = OperationLog::default();
    let stream = StreamId::new();
    for counter in 1..=(4 * MAX_OPERATIONS as u64) {
        assert_eq!(log.check(1, seq(stream, counter), &input()).unwrap(), Check::New);
        log.remember(1, seq(stream, counter), &input(), &accepted(counter));
    }
    assert_eq!((log.len(), log.stream_count()), (0, 1));
    assert!(log.bytes() < 256, "{} bytes", log.bytes());
}

#[test]
fn the_last_request_of_a_stream_is_answered_again_and_never_carried_out_twice() {
    let mut log = OperationLog::default();
    let stream = StreamId::new();
    // Any counter starts a stream the log does not know.
    assert_eq!(log.check(1, seq(stream, 41), &input()).unwrap(), Check::New);
    log.remember(1, seq(stream, 41), &input(), &accepted(9));
    // The connection was lost before the answer: the client repeats it on a new connection.
    let again = log.check(2, seq(stream, 41), &input()).unwrap();
    assert_eq!(again, Check::Repeat(Box::new(accepted(9))));
    // The same counter with another kind of request is malformed.
    let resize = Request::Resize(pb::Resize::default());
    assert_eq!(log.check(2, seq(stream, 41), &resize).unwrap_err().code, ErrorCode::Unsupported);
    // An earlier counter's answer is not kept, and a skipped counter means a lost request:
    // neither is carried out.
    assert_eq!(log.check(2, seq(stream, 40), &input()).unwrap_err().code, ErrorCode::Unsupported);
    assert_eq!(log.check(2, seq(stream, 43), &input()).unwrap_err().code, ErrorCode::Unsupported);
    // The next one is new; a `remember` for an older counter changes nothing.
    assert_eq!(log.check(2, seq(stream, 42), &resize).unwrap(), Check::New);
    log.remember(2, seq(stream, 42), &resize, &Answer::Done(pb::Done {}));
    log.remember(2, seq(stream, 41), &input(), &accepted(1));
    assert_eq!(
        log.check(3, seq(stream, 42), &resize).unwrap(),
        Check::Repeat(Box::new(Answer::Done(pb::Done {})))
    );
    // A stream's counter never wraps around.
    let other = StreamId::new();
    log.remember(1, seq(other, u64::MAX), &input(), &accepted(1));
    assert_eq!(log.check(1, seq(other, 1), &input()).unwrap_err().code, ErrorCode::Unsupported);
}

#[tokio::test(start_paused = true)]
async fn a_stream_is_remembered_for_the_window_after_its_last_request() {
    let mut log = OperationLog::default();
    let (busy, quiet) = (StreamId::new(), StreamId::new());
    log.remember(1, seq(quiet, 1), &input(), &accepted(1));
    // A stream in use is never forgotten, however old it is.
    for counter in 1..=10 {
        log.remember(1, seq(busy, counter), &input(), &accepted(counter));
        tokio::time::advance(IDEMPOTENCY_WINDOW / 4).await;
    }
    assert_eq!(log.check(1, seq(busy, 11), &input()).unwrap(), Check::New);
    assert_eq!(log.stream_count(), 1, "the quiet stream was forgotten");
    // A forgotten stream starts again at any counter.
    assert_eq!(log.check(1, seq(quiet, 1), &input()).unwrap(), Check::New);
    tokio::time::advance(IDEMPOTENCY_WINDOW).await;
    assert_eq!(log.check(1, seq(busy, 1), &input()).unwrap(), Check::New);
    assert!(log.is_empty());
    assert_eq!(log.bytes(), 0);
}

#[test]
fn new_streams_are_bounded_per_connection_but_known_streams_never_refused() {
    let mut log = OperationLog::default();
    let streams: Vec<StreamId> = (0..MAX_STREAMS_PER_CONNECTION).map(|_| StreamId::new()).collect();
    for stream in &streams {
        assert_eq!(log.check(5, seq(*stream, 1), &input()).unwrap(), Check::New);
        log.remember(5, seq(*stream, 1), &input(), &accepted(1));
    }
    let refused = log.check(5, seq(StreamId::new(), 1), &input()).unwrap_err();
    assert_eq!(refused.code, ErrorCode::QuotaExceeded);
    // The streams it holds go on, and another connection opens streams of its own.
    assert_eq!(log.check(5, seq(streams[0], 2), &input()).unwrap(), Check::New);
    assert_eq!(log.check(6, seq(StreamId::new(), 1), &input()).unwrap(), Check::New);
    // A stream counts against the connection that used it last: a client that reconnects
    // takes its stream along.
    log.remember(6, seq(streams[0], 2), &input(), &accepted(2));
    assert_eq!(log.check(5, seq(StreamId::new(), 1), &input()).unwrap(), Check::New);
}

#[test]
fn the_whole_log_holds_a_bounded_number_of_streams() {
    let mut log = OperationLog::default();
    for n in 0..MAX_STREAMS {
        let conn = (n / MAX_STREAMS_PER_CONNECTION) as u64;
        log.remember(conn, seq(StreamId::new(), 1), &input(), &accepted(1));
    }
    let full = log.check(99, seq(StreamId::new(), 1), &input()).unwrap_err();
    assert_eq!(full.code, ErrorCode::QuotaExceeded);
    assert_eq!(log.stream_count(), MAX_STREAMS);
}

/// A small deterministic generator: the property test below runs many seeds without a
/// dependency.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        // xorshift64*
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) % n
    }
}

/// One client stream: the counter it started at, the next one it sends, and the request it has
/// no answer for, with the time it was first sent.
struct ClientStream {
    id: StreamId,
    first: u64,
    next: u64,
    unanswered: Option<(u64, usize, Instant)>,
    /// The request the client gave up on: too old to repeat. It may or may not have been
    /// carried out; the stream takes no further request.
    abandoned: Option<u64>,
}

impl ClientStream {
    fn new(first: u64) -> Self {
        Self { id: StreamId::new(), first, next: first, unanswered: None, abandoned: None }
    }
}

const KINDS: u64 = 3;

fn request(kind: usize) -> Request {
    match kind {
        0 => input(),
        1 => Request::Resize(pb::Resize::default()),
        _ => Request::SetPaneState(pb::SetPaneState::default()),
    }
}

/// The answer the daemon gives the request of `counter` the first time.
fn first_answer(counter: u64) -> Answer {
    accepted(counter)
}

struct Daemon {
    log: OperationLog,
    carried_out: HashSet<(StreamId, u64)>,
}

impl Daemon {
    /// What the hub does with a request: carry it out if it is new, and never twice.
    fn handle(&mut self, conn: ConnId, key: OperationKey, request: &Request) -> Answer {
        match self.log.check(conn, key, request) {
            Ok(Check::New) => {
                let OperationKey::Sequenced(id) = key else { unreachable!("sequenced only") };
                assert!(self.carried_out.insert((id.stream, id.counter)), "carried out twice");
                let answer = first_answer(id.counter);
                self.log.remember(conn, key, request, &answer);
                answer
            }
            Ok(Check::Repeat(answer)) => *answer,
            Err(error) => Answer::Error(error.into()),
        }
    }

    /// The highest counter carried out on a stream the log holds: one it has not forgotten, or
    /// would not forget at the next check (a stream unused for the window is new again).
    fn highest(&self, stream: StreamId) -> Option<u64> {
        let held = |stream: &&Stream| {
            Instant::now().saturating_duration_since(stream.used) < self.log.window
        };
        self.log.streams.get(&stream).filter(held).map(|stream| stream.counter)
    }
}

/// How long a request travels: mostly at once, sometimes almost the whole margin.
async fn travel(rng: &mut Rng) {
    if rng.below(10) == 0 {
        let margin = IDEMPOTENCY_MARGIN.as_millis() as u64;
        tokio::time::advance(Duration::from_millis(rng.below(margin))).await;
    }
}

/// The client repeats the request it has no answer for, as `console-client` does: only while
/// it is younger than the window minus the margin (`Operation::claim`). A repeat that arrives
/// gets the first answer. An older request is given up, and so is its stream.
async fn repeat(
    daemon: &mut Daemon,
    rng: &mut Rng,
    conn: ConnId,
    stream: &mut ClientStream,
    seed: u64,
) {
    let Some((counter, kind, sent)) = stream.unanswered.take() else { return };
    if Instant::now().saturating_duration_since(sent) >= IDEMPOTENCY_WINDOW - IDEMPOTENCY_MARGIN {
        stream.abandoned = Some(counter);
        return;
    }
    travel(rng).await;
    let answer = daemon.handle(conn, seq(stream.id, counter), &request(kind));
    assert_eq!(answer, first_answer(counter), "seed {seed}");
}

/// Plan decision 1, spec §7.5, and review finding 2, under random interleavings: clients send
/// on several streams, lose requests and answers, repeat what was not answered (on the same
/// connection or after a reconnect, while it is young enough), requests travel for up to the
/// margin, time passes, the log forgets idle streams, and clients also send what the rules
/// forbid (an older counter, a skipped counter, another kind under the last counter). No
/// request is ever carried out twice; every request of a client that keeps the rules and does
/// not give it up is carried out exactly once, and a repeat gets the first answer; the log holds
/// at most one entry per stream, however many requests there were.
#[tokio::test(start_paused = true)]
async fn sequenced_ids_never_carry_a_request_out_twice_and_memory_follows_streams() {
    for seed in 1..=300u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let mut daemon = Daemon { log: OperationLog::default(), carried_out: HashSet::new() };
        let mut conn: ConnId = 1;
        let mut streams: Vec<ClientStream> =
            (0..1 + rng.below(4)).map(|_| ClientStream::new(1 + rng.below(3))).collect();
        let mut retired: Vec<ClientStream> = Vec::new();
        for _ in 0..300 {
            let s = rng.below(streams.len() as u64) as usize;
            match rng.below(12) {
                // The next request of a stream, or a repeat of its unanswered one.
                0..=5 => {
                    let stream = &mut streams[s];
                    if stream.unanswered.is_some() {
                        repeat(&mut daemon, &mut rng, conn, stream, seed).await;
                    } else {
                        let (counter, kind) = (stream.next, rng.below(KINDS) as usize);
                        stream.next += 1;
                        let sent = Instant::now();
                        match rng.below(10) {
                            // Lost on the way.
                            0 => stream.unanswered = Some((counter, kind, sent)),
                            // Carried out; the answer was lost.
                            1 => {
                                travel(&mut rng).await;
                                daemon.handle(conn, seq(stream.id, counter), &request(kind));
                                stream.unanswered = Some((counter, kind, sent));
                            }
                            _ => {
                                travel(&mut rng).await;
                                let key = seq(stream.id, counter);
                                let answer = daemon.handle(conn, key, &request(kind));
                                assert_eq!(answer, first_answer(counter), "seed {seed}");
                            }
                        }
                    }
                }
                // The connection is lost: the client reconnects and repeats what is unanswered.
                6 => {
                    conn += 1;
                    for stream in &mut streams {
                        repeat(&mut daemon, &mut rng, conn, stream, seed).await;
                    }
                }
                // What the rules forbid, on a stream the log holds: refused, nothing carried out.
                7 => {
                    let id = streams[s].id;
                    if let Some(highest) = daemon.highest(id) {
                        let mut forbidden = vec![seq(id, highest + 2 + rng.below(3))];
                        if highest > 1 {
                            forbidden.push(seq(id, 1 + rng.below(highest - 1)));
                        }
                        for key in forbidden {
                            let kind = rng.below(KINDS) as usize;
                            let answer = daemon.handle(conn, key, &request(kind));
                            assert!(matches!(answer, Answer::Error(_)), "seed {seed}: {key:?}");
                        }
                    }
                }
                // The last request carried out, again, perhaps as another kind of request.
                8 => {
                    let id = streams[s].id;
                    if let Some(highest) = daemon.highest(id) {
                        let kind = rng.below(KINDS) as usize;
                        let answer = daemon.handle(conn, seq(id, highest), &request(kind));
                        let again = daemon.handle(conn, seq(id, highest), &request(kind));
                        assert_eq!(answer, again, "seed {seed}");
                    }
                }
                // Time passes, up to two minutes; idle streams are forgotten after the window.
                9 | 10 => {
                    let ms = rng.below(120_000);
                    tokio::time::advance(Duration::from_millis(ms)).await;
                }
                // A client opens another stream.
                _ => streams.push(ClientStream::new(1 + rng.below(3))),
            }
            // A stream whose request was given up takes no further request: a new one does.
            for stream in &mut streams {
                if stream.abandoned.is_some() {
                    let fresh = ClientStream::new(1 + rng.below(3));
                    retired.push(std::mem::replace(stream, fresh));
                }
            }
            let count = streams.len() + retired.len();
            assert!(daemon.log.stream_count() <= count, "seed {seed}");
            assert_eq!(daemon.log.len(), 0, "seed {seed}: no operation ID was used");
            assert!(daemon.log.bytes() <= daemon.log.stream_count() * 128, "seed {seed}");
        }
        // What is still unanswered is repeated once more; then every request a stream sent was
        // carried out exactly once, apart from one it gave up, which was carried out at most once.
        conn += 1;
        for stream in &mut streams {
            repeat(&mut daemon, &mut rng, conn, stream, seed).await;
        }
        for stream in streams.iter().chain(&retired) {
            let carried: HashSet<u64> = daemon
                .carried_out
                .iter()
                .filter(|(id, _)| *id == stream.id)
                .map(|(_, counter)| *counter)
                .collect();
            let mut sent: HashSet<u64> = (stream.first..stream.next).collect();
            if let Some(given_up) = stream.abandoned {
                assert!(carried.is_subset(&sent), "seed {seed}");
                sent.remove(&given_up);
                assert!(carried.is_superset(&sent), "seed {seed}");
            } else {
                assert_eq!(carried, sent, "seed {seed}");
            }
        }
    }
}
