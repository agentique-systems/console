//! The CROP socket inside the distribution (spec §9.1: "a socket inside the distribution served
//! by the WSL agent for WSL2"; ADR-115 item 5).
//!
//! The socket is in the agent's private `0700` session directory (`runtime`). A connection is
//! relayed to the session host only when:
//!
//! 1. its peer runs as the agent's user (`SO_PEERCRED`), and
//! 2. it presents the kernel session's token first: the token, then a line feed, within
//!    [`TOKEN_TIMEOUT`], compared in constant time. What follows the line is relayed; the token
//!    is not (the host gave it to the agent in `Spawn` and checks nothing more for a relayed
//!    connection).
//!
//! At most [`MAX_CROP_CONNECTIONS`] connections exist at a time, counting those still
//! presenting their token and those the host has not yet released with `CropClose`; a further
//! one is closed at once. A refused token is answered by closing the connection after
//! [`REFUSAL_DELAY`], which bounds how fast a program can guess. The host may close any
//! connection at any time; the producer sees the end of its connection. Connection numbers are
//! never reused, so a `CropData` or `CropClose` that crosses a close is recognised and dropped by
//! either side.

use std::collections::HashMap;
use std::io::{self, Read};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use console_wsl::protocol::{A1Error, MAX_CROP_CONNECTIONS, Stream, TOKEN_LEN, ToHost};
use subtle::ConstantTimeEq;

use crate::serve::{Shared, Sink, relay_out};

/// How long a producer has to present its token.
pub const TOKEN_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a connection with a wrong token waits before it is closed.
pub const REFUSAL_DELAY: Duration = Duration::from_millis(250);

/// One relayed connection.
struct Conn {
    socket: UnixStream,
    sink: Sink,
}

/// The relay.
pub struct Crop {
    shared: Arc<Shared>,
    /// Relayed connections the host has not released.
    conns: Mutex<HashMap<u32, Conn>>,
    /// Connections that exist: relayed and not released, or still presenting their token.
    slots: Mutex<usize>,
    next: AtomicU32,
    token: Vec<u8>,
    uid: u32,
}

impl Crop {
    /// Serves `listener` for the session whose token is `token`.
    pub fn start(
        listener: UnixListener,
        token: Vec<u8>,
        uid: u32,
        shared: Arc<Shared>,
    ) -> io::Result<Arc<Crop>> {
        let crop = Arc::new(Crop {
            shared,
            conns: Mutex::new(HashMap::new()),
            slots: Mutex::new(0),
            next: AtomicU32::new(1),
            token,
            uid,
        });
        let serving = Arc::clone(&crop);
        std::thread::Builder::new().name("crop-accept".into()).spawn(move || {
            for socket in listener.incoming() {
                match socket {
                    Ok(socket) => serving.accepted(socket),
                    // Out of descriptors or similar: wait a moment instead of spinning.
                    Err(_) => std::thread::sleep(Duration::from_millis(100)),
                }
            }
        })?;
        Ok(crop)
    }

    fn lock_slots(&self) -> std::sync::MutexGuard<'_, usize> {
        self.slots.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn lock_conns(&self) -> std::sync::MutexGuard<'_, HashMap<u32, Conn>> {
        self.conns.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn release_slot(&self) {
        let mut slots = self.lock_slots();
        *slots = slots.saturating_sub(1);
    }

    fn accepted(self: &Arc<Self>, socket: UnixStream) {
        let peer = match rustix::net::sockopt::socket_peercred(&socket) {
            Ok(peer) if peer.uid.as_raw() == self.uid => peer,
            _ => return,
        };
        {
            let mut slots = self.lock_slots();
            if *slots >= MAX_CROP_CONNECTIONS {
                return;
            }
            *slots += 1;
        }
        let pid = u32::try_from(peer.pid.as_raw_pid()).ok();
        let crop = Arc::clone(self);
        let started = std::thread::Builder::new()
            .name("crop-conn".into())
            .spawn(move || crop.serve(socket, pid));
        if started.is_err() {
            self.release_slot();
        }
    }

    /// Reads the token line; on success relays the connection until the producer closes it.
    fn serve(self: Arc<Self>, mut socket: UnixStream, pid: Option<u32>) {
        let Some(rest) = self.read_token(&mut socket) else {
            std::thread::sleep(REFUSAL_DELAY);
            self.release_slot();
            return;
        };
        let _ = socket.set_read_timeout(None);
        let conn = self.next.fetch_add(1, Ordering::Relaxed);
        let stream = Stream::Crop(conn);
        let (Ok(reader), Ok(writer)) = (socket.try_clone(), socket.try_clone()) else {
            self.release_slot();
            return;
        };
        self.shared.open(stream);
        let Ok(sink) = Sink::start(Arc::clone(&self.shared), stream, writer, "crop-write") else {
            self.shared.forget(stream);
            self.release_slot();
            return;
        };
        self.lock_conns().insert(conn, Conn { socket, sink });
        if !self.shared.send(&ToHost::CropOpen { conn, pid }) {
            return;
        }
        relay_out(
            &self.shared,
            stream,
            reader,
            rest,
            |data| ToHost::CropData { conn, data },
            ToHost::CropClose { conn },
        );
    }

    /// The bytes after the token line, or `None` when the connection did not present the
    /// session's token within [`TOKEN_TIMEOUT`] of connecting (however it spreads its bytes).
    fn read_token(&self, socket: &mut UnixStream) -> Option<Vec<u8>> {
        let deadline = Instant::now() + TOKEN_TIMEOUT;
        let limit = *TOKEN_LEN.end() + 1;
        let mut received = Vec::with_capacity(256);
        let mut buffer = [0u8; 256];
        loop {
            let left =
                deadline.checked_duration_since(Instant::now()).filter(|left| !left.is_zero())?;
            socket.set_read_timeout(Some(left)).ok()?;
            let read = socket.read(&mut buffer).ok()?;
            if read == 0 {
                return None;
            }
            received.extend_from_slice(&buffer[..read]);
            if let Some(end) = received.iter().position(|byte| *byte == b'\n') {
                let presented = &received[..end];
                let matches = presented.len() == self.token.len()
                    && bool::from(presented.ct_eq(self.token.as_slice()));
                return matches.then(|| received[end + 1..].to_vec());
            }
            if received.len() > limit {
                return None;
            }
        }
    }

    /// Bytes from the host for connection `conn`. A connection that is gone drops them (the
    /// close crossed them); more than the window in flight is a protocol violation.
    pub fn data(&self, conn: u32, data: Vec<u8>) -> Result<(), A1Error> {
        match self.lock_conns().get(&conn) {
            Some(open) => open.sink.push(data),
            None => Ok(()),
        }
    }

    /// The host closed connection `conn`, or released it after the producer closed it.
    pub fn close(&self, conn: u32) {
        let Some(closed) = self.lock_conns().remove(&conn) else { return };
        closed.sink.close();
        let _ = closed.socket.shutdown(Shutdown::Both);
        self.shared.forget(Stream::Crop(conn));
        self.release_slot();
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        let _ = self.socket.shutdown(Shutdown::Both);
    }
}
