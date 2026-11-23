//! The kernel session's CROP endpoint (spec §9.1, §9.5, §12.1, §12.2; ADR-115).
//!
//! The session host serves one private endpoint per kernel session for producers (programs of
//! the session that attach typed results, `console show`), under a fresh random name
//! (`console_platform::ipc::CropEndpoint`), with the access control and peer check of every
//! Console endpoint (spec §7.1). Its name and the session's token reach the kernel through
//! `CONSOLE_CROP_ENDPOINT` and `CONSOLE_CROP_TOKEN` ([`CropVariables`]); nothing else ever sees
//! the token: it is not stored, sent to the daemon, or logged, and it is worthless once the
//! session ends and the host closes the endpoint.
//!
//! **Apart from the pseudoterminal.** The endpoint runs on a thread of its own with its own
//! runtime, so reading and validating what producers send never delays output. What it accepts
//! it hands the host's loop as [`Submission`]s, one at a time per connection, and waits for the
//! engine's answer (`console_session::Engine::crop`); while the engine takes none (the 8 MB
//! budget is full, `console_session::CropGate::Wait`) the loop takes none, the connections stop
//! reading, and producers block.
//!
//! **Untrusted producers** (spec §12.1). Per connection ([`serve_connection`], independent of
//! the transport so that a WSL agent's relayed connections take the same path):
//!
//! * the connection must begin with the session's token line (`console_crop::wire`), compared
//!   in constant time; a wrong one, or none within [`TOKEN_TIMEOUT`], closes the connection
//!   without an answer. Refusals are rate-limited ([`REFUSALS_PER_SECOND`] after a burst of
//!   [`REFUSAL_BURST`], a pause of at most [`MAX_REFUSAL_PAUSE`]): the refused connection is
//!   closed first, and its place among the connections still to present a token stays taken for
//!   the pause, so that no program can try tokens quickly. What follows the line is read by
//!   [`serve_submissions`], which a WSL agent's relayed connection (whose token line the agent
//!   checked and removed, ADR-115 item 5) reaches directly;
//! * at most [`MAX_UNAUTHENTICATED`] connections may be presenting their token at a time, and at
//!   most [`MAX_CONNECTIONS`] whose token was accepted (native or relayed) may be open; a further
//!   one is answered busy (`console_crop::wire::Answer::Busy`) and closed, so that silent
//!   connections never take the places of producers that hold the token. A connection that
//!   finds every place among those still to present a token taken closes the ones that have
//!   presented for [`CROWDED_AFTER`] (a producer sends its token at once) and waits briefly for
//!   their places ([`serve_when_crowded`]), so that eight silent connections do not keep every
//!   producer out for as long as they keep reconnecting;
//! * a connection that sends nothing for [`IDLE_TIMEOUT`] (between parts, inside a message) is
//!   closed;
//! * reads are bounded: a JSON message of at most 1 MB, data frames of at most 768 KiB, an asset
//!   of at most 100 MB in parts that add up to its declared size, at most
//!   [`MAX_ASSETS_PER_CONNECTION`] assets; a message over 1 MB is read only as far as 1 MB, made
//!   an error item with what fallback text that part holds, and the connection is closed;
//! * every item is validated (`console_crop::message::check`); an invalid, unknown, or oversized
//!   one becomes an error item that keeps the producer's fallback text, never a refused message;
//! * the producer's process ID comes from the endpoint's peer credentials, never from what it
//!   says.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use console_crop::message::{self, AssetInfo, ItemMessage, normalize_text};
use console_crop::wire::{
    Answer, AssetDeclaration, FrameKind, HEADER_LEN, Header, Invalid, MAX_DATA_BYTES,
    MAX_JSON_BYTES, MAX_TOKEN_LINE_BYTES, Request, frame,
};
use console_domain::ids::{AssetId, ItemId};
use console_domain::item::{
    AssetRef, ERROR_ITEM_KIND, ItemState, sanitize_error_reason, sanitize_fallback_text,
};
use console_domain::limits::MAX_CROP_MESSAGE_BYTES;
use console_domain::time::Timestamp;
use console_platform::ipc::{self, CropEndpoint, IpcError, Listener};
use console_protocol::host::{CropAssetPart, CropItem, CropMessage};
use console_session::CropTaken;
use subtle::ConstantTimeEq as _;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc, oneshot};
use tokio::task::JoinSet;

/// Most producer connections whose token was accepted, open at a time *(tunable)*: the
/// endpoint's own and those a WSL agent relays together. A further one is answered busy.
pub const MAX_CONNECTIONS: usize = 16;

/// Most connections still to present their token line, at a time *(tunable)*. A further one is
/// answered busy.
pub const MAX_UNAUTHENTICATED: usize = 8;

/// How long a connection has to present its token line *(tunable)*.
pub const TOKEN_TIMEOUT: Duration = Duration::from_secs(2);

/// How long a connection may send nothing before it is closed *(tunable)*.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(10);

/// Longest pause after a refused token *(tunable)*.
pub const MAX_REFUSAL_PAUSE: Duration = Duration::from_secs(1);

/// How long a connection may have been presenting its token before a new connection that finds
/// every place taken closes it (a producer that holds the token presents it at once).
const CROWDED_AFTER: Duration = Duration::from_secs(1);

/// How long a connection that finds every place taken waits for the places it freed by closing
/// the connections that were silent.
const CROWDED_WAIT: Duration = Duration::from_millis(100);

/// Connections being answered busy at a time; beyond them one is closed without an answer.
const MAX_TURNED_AWAY: usize = 8;

/// How long answering busy may take.
const TURN_AWAY_TIMEOUT: Duration = Duration::from_secs(1);

/// Most assets one connection uploads *(tunable)*: the host keeps their names for the items
/// that name them, nothing of their bytes.
pub const MAX_ASSETS_PER_CONNECTION: usize = 256;

/// Refusals answered at once before they are slowed down *(tunable)*.
pub const REFUSAL_BURST: u32 = 4;

/// Refusals answered per second once the burst is spent *(tunable)*.
pub const REFUSALS_PER_SECOND: u32 = 1;

/// Submissions that may wait for the host's loop *(tunable)*: beyond them the connections that
/// hold one wait, and with them their producers.
pub const QUEUED_SUBMISSIONS: usize = 1;

/// How long the endpoint waits after a failed accept before the next one.
const ACCEPT_PAUSE: Duration = Duration::from_millis(50);

/// What a kernel's environment holds of its session's CROP endpoint (spec §9.1). `Debug` does
/// not show the token.
#[derive(Clone, PartialEq, Eq)]
pub struct CropVariables {
    /// The endpoint's native name: the value of `CONSOLE_CROP_ENDPOINT`.
    pub endpoint: String,
    token: String,
}

impl CropVariables {
    /// The value of `CONSOLE_CROP_TOKEN`: for the kernel's environment only.
    #[must_use]
    pub fn token(&self) -> &str {
        &self.token
    }

    /// The variables of a WSL2 kernel whose agent relays this endpoint (ADR-115 item 5, ADR-116
    /// §7): the agent's `socket` inside the distribution as `CONSOLE_CROP_ENDPOINT`, and the
    /// same token, which the agent checks before it relays a connection.
    #[must_use]
    pub fn relayed_at(&self, socket: String) -> CropVariables {
        CropVariables { endpoint: socket, token: self.token.clone() }
    }
}

impl std::fmt::Debug for CropVariables {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CropVariables").field("endpoint", &self.endpoint).finish_non_exhaustive()
    }
}

/// A session's token: 32 random bytes as hex digits, kept in the host's memory only.
struct Token(String);

impl Token {
    fn generate() -> Result<Token, getrandom::Error> {
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes)?;
        Ok(Token(bytes.iter().map(|byte| format!("{byte:02x}")).collect()))
    }

    /// Whether `offered` is the token, compared in constant time (its length is no secret).
    fn matches(&self, offered: &str) -> bool {
        bool::from(self.0.as_bytes().ct_eq(offered.as_bytes()))
    }
}

/// A submission a connection hands the host's loop, with where its answer goes.
#[derive(Debug)]
pub struct Submission {
    /// An asset part or an item, validated.
    pub message: CropMessage,
    /// The engine's answer.
    pub reply: oneshot::Sender<CropTaken>,
}

/// Why the endpoint could not be started; the session then has no CROP endpoint.
#[derive(Debug, thiserror::Error)]
pub enum StartError {
    /// No random bytes for the name or the token.
    #[error("no random bytes: {0}")]
    Random(getrandom::Error),
    /// The endpoint could not be created.
    #[error("the endpoint could not be created: {0}")]
    Endpoint(#[source] IpcError),
    /// Its thread or runtime could not be started.
    #[error("the endpoint's thread could not be started: {0}")]
    Thread(#[source] std::io::Error),
}

/// Rate-limits refusals: a bucket of [`REFUSAL_BURST`] that fills at [`REFUSALS_PER_SECOND`], and
/// owes at most [`MAX_REFUSAL_PAUSE`].
#[derive(Debug)]
struct Refusals {
    tokens: f64,
    last: Instant,
}

impl Refusals {
    fn new() -> Refusals {
        Refusals { tokens: f64::from(REFUSAL_BURST), last: Instant::now() }
    }

    /// Takes one refusal at `now`: how long to wait before answering it.
    fn take(&mut self, now: Instant) -> Duration {
        let rate = f64::from(REFUSALS_PER_SECOND);
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        self.tokens = (self.tokens + elapsed * rate).min(f64::from(REFUSAL_BURST));
        self.last = now;
        self.tokens = (self.tokens - 1.0).max(-MAX_REFUSAL_PAUSE.as_secs_f64() * rate);
        if self.tokens >= 0.0 {
            Duration::ZERO
        } else {
            Duration::from_secs_f64(-self.tokens / rate).min(MAX_REFUSAL_PAUSE)
        }
    }
}

/// What every connection shares.
#[derive(Clone)]
pub struct Context {
    token: Arc<Token>,
    submissions: mpsc::Sender<Submission>,
    refusals: Arc<Mutex<Refusals>>,
    /// Places of connections whose token was accepted ([`MAX_CONNECTIONS`]).
    connections: Arc<Semaphore>,
    /// Places of connections still to present their token ([`MAX_UNAUTHENTICATED`]).
    unauthenticated: Arc<Semaphore>,
    /// Told when a connection found every one of those places taken: those that have been
    /// presenting for [`CROWDED_AFTER`] close.
    crowded: Arc<Notify>,
}

/// The running endpoint. Dropping it closes the endpoint and every connection (the session
/// ended), and waits for its thread.
pub struct Endpoint {
    variables: CropVariables,
    context: Context,
    shutdown: Option<oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl std::fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Endpoint").field("variables", &self.variables).finish_non_exhaustive()
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            tracing::warn!("the CROP endpoint's thread panicked");
        }
    }
}

impl Endpoint {
    /// Creates the endpoint under a fresh random name with a fresh token, and starts serving
    /// it on a thread of its own; what producers submit goes to `submissions`.
    pub fn start(submissions: mpsc::Sender<Submission>) -> Result<Endpoint, StartError> {
        let token = Token::generate().map_err(StartError::Random)?;
        let mut random = [0u8; 16];
        getrandom::fill(&mut random).map_err(StartError::Random)?;
        let endpoint = CropEndpoint::from_random(random);
        let variables = CropVariables {
            endpoint: ipc::crop_endpoint_name(&endpoint).map_err(StartError::Endpoint)?,
            token: token.0.clone(),
        };
        let context = Context {
            token: Arc::new(token),
            submissions,
            refusals: Arc::new(Mutex::new(Refusals::new())),
            connections: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
            unauthenticated: Arc::new(Semaphore::new(MAX_UNAUTHENTICATED)),
            crowded: Arc::new(Notify::new()),
        };
        let kept = context.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), StartError>>();
        let (shutdown, stop) = oneshot::channel::<()>();
        let thread = std::thread::Builder::new()
            .name("crop".into())
            .spawn(move || {
                let runtime =
                    match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                        Ok(runtime) => runtime,
                        Err(error) => {
                            let _ = ready_tx.send(Err(StartError::Thread(error)));
                            return;
                        }
                    };
                runtime.block_on(async move {
                    let listener = match Listener::bind_crop(&endpoint) {
                        Ok(listener) => listener,
                        Err(error) => {
                            let _ = ready_tx.send(Err(StartError::Endpoint(error)));
                            return;
                        }
                    };
                    let _ = ready_tx.send(Ok(()));
                    serve(listener, context, stop).await;
                });
            })
            .map_err(StartError::Thread)?;
        let mut endpoint =
            Endpoint { variables, context: kept, shutdown: Some(shutdown), thread: Some(thread) };
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(endpoint),
            Ok(Err(error)) => Err(error),
            Err(_) => {
                endpoint.shutdown = None;
                Err(StartError::Thread(std::io::Error::other("the endpoint's thread ended")))
            }
        }
    }

    /// What the kernel's environment holds of this endpoint.
    #[must_use]
    pub fn variables(&self) -> &CropVariables {
        &self.variables
    }

    /// What [`serve_connection`] and [`serve_submissions`] need for a connection that reaches
    /// the session another way (a WSL agent's relay, ADR-115 item 5): the same token, limits,
    /// and loop.
    #[must_use]
    pub fn context(&self) -> Context {
        self.context.clone()
    }
}

/// Accepts producers until `stop` (module documentation: the limits).
async fn serve(mut listener: Listener, context: Context, mut stop: oneshot::Receiver<()>) {
    let turned_away = Arc::new(Semaphore::new(MAX_TURNED_AWAY));
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            _ = &mut stop => break,
            accepted = listener.accept() => match accepted {
                Ok(connection) => {
                    let peer_pid = connection.peer_pid();
                    match Arc::clone(&context.unauthenticated).try_acquire_owned() {
                        Ok(slot) => {
                            let context = context.clone();
                            connections.spawn(serve_native(connection, peer_pid, context, slot));
                        }
                        Err(_) => match Arc::clone(&turned_away).try_acquire_owned() {
                            Ok(slot) => {
                                let context = context.clone();
                                connections.spawn(async move {
                                    serve_when_crowded(connection, peer_pid, context).await;
                                    drop(slot);
                                });
                            }
                            Err(_) => {
                                tracing::debug!("a CROP connection beyond every limit was closed");
                                drop(connection);
                            }
                        },
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, "accepting a CROP connection failed");
                    tokio::time::sleep(ACCEPT_PAUSE).await;
                }
            },
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }
    connections.abort_all();
}

/// Why a connection ended early (logged without content).
#[derive(Debug)]
enum End {
    /// The producer closed it, or sent nothing for [`IDLE_TIMEOUT`], or it failed.
    Gone(&'static str),
    /// A rule was broken; the producer was told.
    Broken(&'static str),
    /// The host's loop is gone (the host is exiting).
    HostGone,
}

impl End {
    /// Why, for the log.
    fn reason(&self) -> &'static str {
        match self {
            End::Gone(why) | End::Broken(why) => why,
            End::HostGone => "the host is exiting",
        }
    }
}

/// Serves one producer connection that begins with its token line, over any byte stream
/// (module documentation), within the limit of connections still to present their token: a
/// further one is answered busy. `peer_pid` is the producer's process ID as the transport tells
/// it. Returns when the connection ends.
pub async fn serve_connection<S>(stream: S, peer_pid: Option<u32>, context: Context)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    match Arc::clone(&context.unauthenticated).try_acquire_owned() {
        Ok(slot) => serve_native(stream, peer_pid, context, slot).await,
        Err(_) => serve_when_crowded(stream, peer_pid, context).await,
    }
}

/// A connection that found every place among those still to present a token taken: the
/// connections that have presented for [`CROWDED_AFTER`] without a token (a producer that holds
/// one sends it at once) are closed, and this one waits up to [`CROWDED_WAIT`] for a place they
/// free; otherwise it is answered busy. Silent connections so cannot keep real producers out.
async fn serve_when_crowded<S>(stream: S, peer_pid: Option<u32>, context: Context)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    context.crowded.notify_waiters();
    let freed =
        tokio::time::timeout(CROWDED_WAIT, Arc::clone(&context.unauthenticated).acquire_owned())
            .await;
    match freed {
        Ok(Ok(slot)) => serve_native(stream, peer_pid, context, slot).await,
        _ => turn_away(stream).await,
    }
}

/// Returns once a connection that began presenting its token at `started` has been told that
/// others found no place, and has presented for [`CROWDED_AFTER`].
async fn crowded_out(crowded: &Notify, started: Instant) {
    loop {
        crowded.notified().await;
        if started.elapsed() >= CROWDED_AFTER {
            return;
        }
    }
}

/// A connection holding `slot` among those still to present their token: its token line, then
/// its submissions; or, for a wrong token or none in time, closed without an answer (as the WSL
/// agent closes one, `console_crop::wire`) and then the rate limit's pause, during which `slot`
/// stays taken.
async fn serve_native<S>(
    mut stream: S,
    peer_pid: Option<u32>,
    context: Context,
    slot: OwnedSemaphorePermit,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let started = Instant::now();
    let token = tokio::select! {
        token = read_token_line(&mut stream) => token,
        () = crowded_out(&context.crowded, started) => {
            // Closed for room, not refused: no pause, the place is free at once.
            tracing::debug!(?peer_pid, "a CROP connection that sent no token made room");
            return;
        }
    };
    if token.as_deref().is_some_and(|token| context.token.matches(token)) {
        drop(slot);
        serve_submissions(stream, peer_pid, context).await;
        return;
    }
    drop(stream);
    let pause =
        context.refusals.lock().unwrap_or_else(PoisonError::into_inner).take(Instant::now());
    if pause.is_zero() {
        tracing::info!(?peer_pid, "a CROP producer without the session's token was refused");
    }
    tokio::time::sleep(pause).await;
    drop(slot);
}

/// Serves the submissions of a connection whose token was accepted: the endpoint's own after
/// [`serve_connection`] read its token line, or one a WSL agent relays after it checked the
/// token line itself (ADR-115 item 5; `peer_pid` is then what the agent reports). Within
/// [`MAX_CONNECTIONS`] (a further one is answered busy), answers `Ready`, then reads the
/// connection's frames until it ends.
pub async fn serve_submissions<S>(stream: S, peer_pid: Option<u32>, context: Context)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let Ok(_place) = Arc::clone(&context.connections).try_acquire_owned() else {
        tracing::debug!(?peer_pid, "a CROP connection beyond the limit was answered busy");
        turn_away(stream).await;
        return;
    };
    let mut connection = Connection { stream, peer_pid, context, assets: Vec::new() };
    if let Err(end) = connection.run().await {
        tracing::debug!(reason = end.reason(), ?peer_pid, "a CROP connection ended");
    }
}

/// Answers busy and closes the connection, within [`TURN_AWAY_TIMEOUT`].
async fn turn_away<S: AsyncWrite + Unpin>(mut stream: S) {
    let answer = frame(FrameKind::Json, &Answer::Busy.to_json());
    let answered = async {
        stream.write_all(&answer).await?;
        stream.flush().await?;
        stream.shutdown().await?;
        Ok::<(), std::io::Error>(())
    };
    let _ = tokio::time::timeout(TURN_AWAY_TIMEOUT, answered).await;
}

/// The token line a connection begins with (`console_crop::wire::token_line`), read a byte at a
/// time so that nothing after it is taken, within [`TOKEN_TIMEOUT`] in all; `None` when it does
/// not come whole in time, is longer than a token line, or is not text.
async fn read_token_line<S: AsyncRead + Unpin>(stream: &mut S) -> Option<String> {
    let read = async {
        let mut line = Vec::with_capacity(MAX_TOKEN_LINE_BYTES);
        loop {
            let byte = stream.read_u8().await.ok()?;
            if byte == b'\n' {
                return String::from_utf8(line).ok();
            }
            if line.len() + 1 >= MAX_TOKEN_LINE_BYTES {
                return None;
            }
            line.push(byte);
        }
    };
    tokio::time::timeout(TOKEN_TIMEOUT, read).await.ok().flatten()
}

/// An asset this connection uploaded.
struct Uploaded {
    name: String,
    id: AssetId,
    media_type: String,
    size: u64,
}

struct Connection<S> {
    stream: S,
    peer_pid: Option<u32>,
    context: Context,
    assets: Vec<Uploaded>,
}

/// What [`Connection::frame`] read.
enum Read {
    /// The producer closed the connection between frames.
    Closed,
    /// A whole JSON message.
    Json(Vec<u8>),
    /// A JSON message larger than [`MAX_JSON_BYTES`]: its first bytes.
    Oversized(Vec<u8>),
    /// A data frame's header.
    Data(Header),
}

impl<S: AsyncRead + AsyncWrite + Unpin> Connection<S> {
    async fn run(&mut self) -> Result<(), End> {
        self.answer(&Answer::Ready).await?;
        loop {
            match self.frame().await? {
                Read::Closed => return Ok(()),
                Read::Data(_) => return Err(self.fail("a data frame outside an asset").await),
                Read::Oversized(prefix) => {
                    self.invalid(Invalid::oversized(&prefix)).await?;
                    return Err(End::Broken("a message over the limit"));
                }
                Read::Json(bytes) => match Request::parse(&bytes) {
                    Ok(Request::Asset(declaration)) => self.upload(declaration).await?,
                    Ok(Request::Item(item)) => self.item(item).await?,
                    Err(invalid) => self.invalid(invalid).await?,
                },
            }
        }
    }

    /// Reads into `buf` whole, each read within [`IDLE_TIMEOUT`]. `Ok(false)` when the producer
    /// closed the connection before the first byte.
    async fn read_exact(&mut self, buf: &mut [u8]) -> Result<bool, End> {
        let mut filled = 0;
        while filled < buf.len() {
            let read = tokio::time::timeout(IDLE_TIMEOUT, self.stream.read(&mut buf[filled..]))
                .await
                .map_err(|_| End::Gone("idle"))?
                .map_err(|_| End::Gone("the connection failed"))?;
            if read == 0 {
                return if filled == 0 {
                    Ok(false)
                } else {
                    Err(End::Gone("closed inside a frame"))
                };
            }
            filled += read;
        }
        Ok(true)
    }

    /// Reads the next frame within its bounds.
    async fn frame(&mut self) -> Result<Read, End> {
        let mut header = [0u8; HEADER_LEN];
        if !self.read_exact(&mut header).await? {
            return Ok(Read::Closed);
        }
        let Ok(header) = Header::parse(header) else {
            return Err(self.fail("an unknown frame").await);
        };
        match header.kind {
            FrameKind::Data => Ok(Read::Data(header)),
            FrameKind::Json => {
                let len = header.payload_len();
                let mut bytes = vec![0u8; len.min(MAX_JSON_BYTES)];
                if !bytes.is_empty() && !self.read_exact(&mut bytes).await? {
                    return Err(End::Gone("closed inside a frame"));
                }
                Ok(if len > MAX_JSON_BYTES { Read::Oversized(bytes) } else { Read::Json(bytes) })
            }
        }
    }

    async fn answer(&mut self, answer: &Answer) -> Result<(), End> {
        let bytes = frame(FrameKind::Json, &answer.to_json());
        let written = async {
            self.stream.write_all(&bytes).await?;
            self.stream.flush().await
        };
        match tokio::time::timeout(IDLE_TIMEOUT, written).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => Err(End::Gone("the connection failed")),
            Err(_) => Err(End::Gone("the producer reads no answers")),
        }
    }

    /// Tells the producer which rule it broke; the connection then ends.
    async fn fail(&mut self, reason: &'static str) -> End {
        let _ = self.answer(&Answer::Failed { reason: reason.to_owned() }).await;
        End::Broken(reason)
    }

    /// Hands `message` to the host's loop and waits for the engine's answer.
    async fn submit(&mut self, message: CropMessage) -> Result<CropTaken, End> {
        let (reply, taken) = oneshot::channel();
        self.context
            .submissions
            .send(Submission { message, reply })
            .await
            .map_err(|_| End::HostGone)?;
        taken.await.map_err(|_| End::HostGone)
    }

    /// An asset: its parts, each handed on as it is read.
    async fn upload(&mut self, declaration: AssetDeclaration) -> Result<(), End> {
        if self.assets.len() >= MAX_ASSETS_PER_CONNECTION {
            return Err(self.fail("too many assets on one connection").await);
        }
        if self.assets.iter().any(|asset| asset.name == declaration.name) {
            return Err(self.fail("an asset of that name was uploaded before").await);
        }
        let id = AssetId::new();
        let mut offset = 0u64;
        while offset < declaration.size {
            let header = match self.frame().await? {
                Read::Data(header) => header,
                Read::Closed => return Err(End::Gone("closed inside an asset")),
                _ => return Err(self.fail("a message inside an asset").await),
            };
            let len = header.payload_len();
            let fits = (1..=MAX_DATA_BYTES).contains(&len)
                && offset.checked_add(len as u64).is_some_and(|end| end <= declaration.size);
            if !fits {
                return Err(self.fail("a data frame out of bounds").await);
            }
            let mut data = vec![0u8; len];
            if !self.read_exact(&mut data).await? {
                return Err(End::Gone("closed inside a frame"));
            }
            let part = CropAssetPart {
                asset: id,
                offset,
                data,
                size: declaration.size,
                media_type: declaration.media_type.clone(),
            };
            offset += len as u64;
            match self.submit(CropMessage::AssetPart(part)).await? {
                CropTaken::Unavailable => {
                    let _ = self.answer(&Answer::Unavailable).await;
                    return Err(End::Broken("unavailable inside an asset"));
                }
                CropTaken::Part | CropTaken::Item(_) => {}
            }
        }
        let AssetDeclaration { name, media_type, size } = declaration;
        self.answer(&Answer::Asset { name: name.clone() }).await?;
        self.assets.push(Uploaded { name, id, media_type, size });
        Ok(())
    }

    /// An item: validated, then handed on (an invalid one as an error item).
    async fn item(&mut self, item: ItemMessage) -> Result<(), End> {
        let named: Option<Vec<&Uploaded>> = item
            .assets
            .iter()
            .map(|name| self.assets.iter().find(|asset| asset.name == *name))
            .collect();
        let fallback_text = normalize_text(&item.fallback_text);
        let checked = match &named {
            None => Err("an asset of the item was not uploaded on its connection".to_owned()),
            Some(assets) => {
                let infos: Vec<AssetInfo<'_>> = assets
                    .iter()
                    .map(|asset| AssetInfo { media_type: &asset.media_type, size: asset.size })
                    .collect();
                message::check(&item, &infos).and_then(|payload| {
                    if payload.len().saturating_add(fallback_text.len()) > MAX_CROP_MESSAGE_BYTES {
                        Err(format!("the item is larger than {MAX_CROP_MESSAGE_BYTES} bytes"))
                    } else {
                        Ok(payload)
                    }
                })
            }
        };
        let crop = match checked {
            Ok(payload) => CropItem {
                id: ItemId::new(),
                run: None,
                kind: item.kind.clone(),
                schema_version: item.schema_version,
                fallback_text,
                payload,
                state: ItemState::Ok,
                assets: named
                    .unwrap_or_default()
                    .iter()
                    .map(|asset| AssetRef {
                        id: asset.id,
                        media_type: asset.media_type.clone(),
                        size: asset.size,
                    })
                    .collect(),
                producer_pid: self.peer_pid,
                at: now(),
            },
            Err(reason) => self.error_item(
                Some(item.kind.clone()),
                item.schema_version,
                &fallback_text,
                &reason,
            ),
        };
        self.hand_on(crop).await
    }

    /// A message that is no valid request: an error item with what fallback text it carried.
    async fn invalid(&mut self, invalid: Invalid) -> Result<(), End> {
        let Invalid { reason, kind, fallback_text } = invalid;
        let crop = self.error_item(kind, 0, &fallback_text, &reason);
        self.hand_on(crop).await
    }

    fn error_item(
        &self,
        kind: Option<String>,
        schema_version: u32,
        fallback_text: &str,
        reason: &str,
    ) -> CropItem {
        CropItem {
            id: ItemId::new(),
            run: None,
            kind: kind.unwrap_or_else(|| ERROR_ITEM_KIND.to_owned()),
            schema_version,
            fallback_text: sanitize_fallback_text(fallback_text),
            payload: String::new(),
            state: ItemState::Error(sanitize_error_reason(reason)),
            assets: Vec::new(),
            producer_pid: self.peer_pid,
            at: now(),
        }
    }

    /// Hands an item to the host's loop and answers the producer.
    async fn hand_on(&mut self, crop: CropItem) -> Result<(), End> {
        let id = crop.id;
        let answer = match self.submit(CropMessage::Item(crop)).await? {
            CropTaken::Item(ItemState::Ok) => Answer::Item { id: id.to_string(), error: None },
            CropTaken::Item(ItemState::Error(reason)) => {
                Answer::Item { id: id.to_string(), error: Some(reason) }
            }
            CropTaken::Part | CropTaken::Unavailable => Answer::Unavailable,
        };
        self.answer(&answer).await
    }
}

/// Wall-clock time for the item's timestamp.
fn now() -> Timestamp {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    Timestamp(u64::try_from(since.as_millis()).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_fresh_and_compared_whole() {
        let a = Token::generate().unwrap();
        let b = Token::generate().unwrap();
        assert_eq!(a.0.len(), console_crop::TOKEN_HEX_LEN);
        assert!(a.matches(&a.0.clone()));
        assert!(!a.matches(&b.0));
        assert!(!a.matches(&a.0[..63]), "a prefix is not the token");
        assert!(!a.matches(""));
        let variables = CropVariables { endpoint: "e".into(), token: a.0.clone() };
        assert!(!format!("{variables:?}").contains(&a.0), "Debug never shows the token");
    }

    /// ADR-115 item 3: connections that stay silent take all the places of those still to
    /// present a token, but only until a producer arrives that finds them taken after they
    /// have been silent for [`CROWDED_AFTER`]: they are closed, and it is served.
    #[tokio::test]
    async fn silent_connections_cannot_keep_producers_out() {
        use console_crop::wire::token_line;
        use tokio::io::duplex;

        let token = Token::generate().unwrap();
        let line = token_line(&token.0);
        let (submissions, _loop) = mpsc::channel(1);
        let context = Context {
            token: Arc::new(token),
            submissions,
            refusals: Arc::new(Mutex::new(Refusals::new())),
            connections: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
            unauthenticated: Arc::new(Semaphore::new(MAX_UNAUTHENTICATED)),
            crowded: Arc::new(Notify::new()),
        };
        let mut silent = Vec::new();
        for _ in 0..MAX_UNAUTHENTICATED {
            let (client, server) = duplex(1024);
            tokio::spawn(serve_connection(server, None, context.clone()));
            silent.push(client);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;

        // While they are young, a further connection is answered busy and none is closed.
        let busy = frame(FrameKind::Json, &Answer::Busy.to_json());
        let (mut ninth, server) = duplex(1024);
        tokio::spawn(serve_connection(server, None, context.clone()));
        let mut answer = vec![0u8; busy.len()];
        let read = tokio::io::AsyncReadExt::read_exact(&mut ninth, &mut answer);
        tokio::time::timeout(Duration::from_secs(5), read).await.unwrap().unwrap();
        assert_eq!(answer, busy);

        // Silent for over a second: a producer that finds the places taken closes them and is
        // served, well before their own two seconds are over.
        tokio::time::sleep(CROWDED_AFTER + Duration::from_millis(100)).await;
        let started = Instant::now();
        let (mut producer, server) = duplex(1024);
        tokio::spawn(serve_connection(server, None, context.clone()));
        tokio::io::AsyncWriteExt::write_all(&mut producer, &line).await.unwrap();
        let ready = frame(FrameKind::Json, &Answer::Ready.to_json());
        let mut answer = vec![0u8; ready.len()];
        let read = tokio::io::AsyncReadExt::read_exact(&mut producer, &mut answer);
        tokio::time::timeout(Duration::from_secs(5), read).await.unwrap().unwrap();
        assert_eq!(answer, ready);
        assert!(started.elapsed() < TOKEN_TIMEOUT / 2, "{:?}", started.elapsed());
        // The silent ones were closed without an answer and without a pause.
        for client in &mut silent {
            let mut byte = [0u8; 1];
            let read = tokio::io::AsyncReadExt::read(client, &mut byte);
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(5), read).await.unwrap().unwrap(),
                0
            );
        }
        assert_eq!(context.unauthenticated.available_permits(), MAX_UNAUTHENTICATED);
    }

    #[test]
    fn refusals_beyond_the_burst_wait_their_turn() {
        let mut refusals = Refusals::new();
        let start = refusals.last;
        for _ in 0..REFUSAL_BURST {
            assert_eq!(refusals.take(start), Duration::ZERO);
        }
        let wait = refusals.take(start);
        assert!(wait >= Duration::from_millis(900) && wait <= Duration::from_secs(1), "{wait:?}");
        // However many come at once, none waits longer than the longest pause.
        for _ in 0..100 {
            assert!(refusals.take(start) <= MAX_REFUSAL_PAUSE);
        }
        // A second later one more is free again.
        let later = refusals.take(start + Duration::from_secs(3));
        assert_eq!(later, Duration::ZERO);
    }
}
