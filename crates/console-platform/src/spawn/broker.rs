//! Windows: starting a process from outside the launcher's job (spec §6.7: "If breakaway is not
//! permitted, the GUI starts the daemon through a broker that is not in the job").
//!
//! The broker is WMI: "Child processes created using `Win32_Process.Create` are not associated
//! with the job" (Microsoft Learn, "Job Objects"). WMI needs no Administrator rights, but it can
//! only pass a command line and a working directory: no handles, so no redirected standard I/O.
//! Therefore the broker starts a short-lived **helper** (an executable that calls
//! [`super::broker_helper_main`]), and the helper, which is outside the job, starts the real
//! process with [`super::win::start`], exactly as the launcher would have.
//!
//! Launcher and helper talk through a named shared-memory block in the session namespace:
//!
//! 1. the launcher writes the [`Plan`] into the block and asks WMI to start
//!    `<helper> <args> console-detach-helper:<pid>-<nonce>-<SHA-256 of the plan>`;
//! 2. the helper opens the block named by the token, checks that the block belongs to its own
//!    user and that the plan has the digest in the token, *claims* the block, and creates the
//!    process suspended;
//! 3. the helper *commits*: only if the launcher has not cancelled in the meantime does it let
//!    the process run, and it then reports the process ID;
//! 4. the launcher waits for the result. When it gives up, it cancels first.
//!
//! Trust: the block is owned by and readable only by the user, and carries a mandatory label at
//! the launcher's integrity level with no-write-up and no-read-up, so a process of the same
//! user at a lower integrity level can neither read the environment in it nor change the plan.
//! The digest travels on the helper's command line, which comes from the launcher through WMI,
//! not through the block. Nothing is written to disk.
//!
//! Exactly-once: the state word moves forward only, by compare-and-swap:
//!
//! ```text
//! PENDING --helper--> CLAIMED --helper--> COMMITTED --helper--> DONE
//!    |                   |                    |
//!    +--launcher--> CANCELLED <--launcher-----+ (not from COMMITTED)
//! ```
//!
//! The launcher can cancel until the helper commits, and the helper lets the process run only
//! after it has committed, so a cancelled start never runs. If the helper disappears between
//! commit and report, the launcher knows the process ID from the block and terminates that
//! process before it falls back. What remains: if that termination fails, or if the launcher
//! itself dies while it waits, a process may run that no launcher knows about. For the daemon
//! the instance lock then decides which one stays.

use std::ffi::OsStr;
use std::fmt::Write as _;
use std::io;
use std::mem::size_of;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use windows::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, ERROR_INVALID_PARAMETER, ERROR_SUCCESS, GetLastError, HANDLE,
    INVALID_HANDLE_VALUE, SetLastError, WAIT_OBJECT_0,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
    CoSetProxyBlanket, CoUninitialize, EOAC_NONE, RPC_C_AUTHN_LEVEL_CALL,
    RPC_C_IMP_LEVEL_IMPERSONATE,
};
use windows::Win32::System::Console::GetConsoleCP;
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_READ, FILE_MAP_WRITE, MEMORY_BASIC_INFORMATION,
    MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, OpenFileMappingW, PAGE_READWRITE, UnmapViewOfFile,
    VirtualQuery,
};
use windows::Win32::System::Threading::{
    CREATE_NEW_PROCESS_GROUP, DETACHED_PROCESS, OpenProcess, PROCESS_SYNCHRONIZE,
    PROCESS_TERMINATE, TerminateProcess, WaitForSingleObject,
};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::System::Wmi::{
    IWbemClassObject, IWbemLocator, WBEM_FLAG_RETURN_WBEM_COMPLETE, WbemLocator,
};
use windows::core::{BSTR, HSTRING, IUnknown, Interface, PCWSTR, w};

use super::win::{self, Outcome, Plan, StartFailure};
use super::{BrokerHelper, SpawnError, SpawnMethod};
use crate::dirs::win::{SecurityDescriptor, UserSid, io_error, kernel_object_owned_by};

/// Marks the helper token in the helper's arguments.
const HELPER_ARG_PREFIX: &str = "console-detach-helper:";

/// How long the launcher waits for WMI to start the helper. A cold WMI service start can take
/// several seconds.
const WMI_TIMEOUT: Duration = Duration::from_secs(20);
/// How long the launcher waits for the helper's result once the helper process exists.
const HELPER_TIMEOUT: Duration = Duration::from_secs(20);

/// `RPC_C_AUTHN_WINNT` and `RPC_C_AUTHZ_NONE` from `rpcdce.h`.
const RPC_C_AUTHN_WINNT: u32 = 10;
const RPC_C_AUTHZ_NONE: u32 = 0;
/// `READ_CONTROL` from `winnt.h`: the right to read an object's owner.
const READ_CONTROL: u32 = 0x0002_0000;
/// `CreateProcessW` accepts at most 32,767 characters, including the terminator.
const MAX_COMMAND_LINE: usize = 32_767;

// --- shared block layout: a header of u32 fields, a message area, then the encoded plan -----

const MAGIC: u32 = 0x4344_4232; // "CDB2"
const OFFSET_MAGIC: usize = 0;
const OFFSET_STATE: usize = 4;
const OFFSET_PID: usize = 8;
const OFFSET_METHOD: usize = 12;
const OFFSET_IN_JOB: usize = 16;
const OFFSET_ERROR_CODE: usize = 20;
const OFFSET_MESSAGE_LEN: usize = 24;
const OFFSET_PLAN_LEN: usize = 28;
const OFFSET_HELPER_FLAGS: usize = 32;
const OFFSET_MESSAGE: usize = 36;
const MESSAGE_CAPACITY: usize = 476;
const OFFSET_PLAN: usize = OFFSET_MESSAGE + MESSAGE_CAPACITY;

/// Bits of the helper-flags field: facts about the helper process, for diagnostics.
const HELPER_IN_JOB: u32 = 1;
const HELPER_HAS_CONSOLE: u32 = 2;

/// The launcher has written the plan; no helper has taken it yet.
const STATE_PENDING: u32 = 0;
/// A helper has taken the plan and is creating the process, suspended.
const STATE_CLAIMED: u32 = 1;
/// The helper is letting the process run; PID, method, and job membership are valid. The
/// launcher can no longer cancel.
const STATE_COMMITTED: u32 = 2;
/// The process is running.
const STATE_DONE: u32 = 3;
/// The helper failed and nothing is running; error code and message are valid.
const STATE_FAILED: u32 = 4;
/// The launcher gave up before the helper committed. Nothing was, or will be, started.
const STATE_CANCELLED: u32 = 5;

/// Why the broker could not start the process. Never returned to callers of
/// [`super::spawn_detached`]: the launcher logs it and falls back to its own job.
#[derive(Debug, thiserror::Error)]
pub(super) enum BrokerError {
    #[error("cannot set up the shared block: {0}")]
    Block(#[source] io::Error),
    #[error("the broker helper's command line is longer than 32,767 characters")]
    CommandLineTooLong,
    #[error("WMI call failed: {0}")]
    Wmi(#[source] windows::core::Error),
    #[error("Win32_Process.Create returned {0}")]
    WmiReturn(i32),
    #[error("timed out waiting for {0}")]
    Timeout(&'static str),
    #[error("the broker helper exited without a result (state {0})")]
    HelperGone(u32),
    #[error("the broker helper could not start the process: {message} (os error {code})")]
    Helper { code: u32, message: String },
}

/// What the broker helper did.
#[derive(Debug, Clone, Copy)]
pub(super) struct BrokerReport {
    /// The process the helper started, with the method the helper used.
    pub(super) outcome: Outcome,
    /// Whether WMI started the helper inside a job.
    pub(super) helper_in_job: bool,
    /// Whether WMI gave the helper a console.
    pub(super) helper_has_console: bool,
}

/// A named file-mapping object backed by the paging file, mapped into this process.
struct SharedBlock {
    view: NonNull<u8>,
    len: usize,
    _mapping: OwnedHandle,
}

impl SharedBlock {
    /// Creates a new block of at least `len` bytes. Only the current user can open it, and
    /// only at this process's integrity level or above.
    fn create(name: &str, len: usize) -> io::Result<Self> {
        let sid = UserSid::current()?.to_string_sid()?;
        let level = UserSid::integrity_level()?.to_string_sid()?;
        let descriptor = SecurityDescriptor::user_only_labelled(&sid, &level)?;
        let attributes = descriptor.attributes();
        let wide_name = HSTRING::from(name);
        let size = u32::try_from(len)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "plan is too large"))?;
        // SAFETY: clearing the calling thread's last-error value has no preconditions.
        unsafe { SetLastError(ERROR_SUCCESS) };
        // SAFETY: INVALID_HANDLE_VALUE selects the paging file; `attributes` points at
        // `descriptor`, which is alive; `wide_name` is NUL-terminated.
        let mapping = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                Some(&attributes),
                PAGE_READWRITE,
                0,
                size,
                &wide_name,
            )
        }
        .map_err(io_error)?;
        // SAFETY: reads the last-error value that `CreateFileMappingW` just set.
        let already_exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
        // SAFETY: `mapping` is an open handle owned by this function.
        let mapping = unsafe { OwnedHandle::from_raw_handle(mapping.0) };
        if already_exists {
            // Somebody else created an object with our (random) name: do not trust it.
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, "shared block name is taken"));
        }
        Self::map(mapping, len)
    }

    /// Opens a block created by another process, and refuses it unless it is owned by the
    /// current user: an object that somebody else planted under the expected name is not a
    /// plan from our launcher.
    fn open(name: &str) -> io::Result<Self> {
        let wide_name = HSTRING::from(name);
        let access = (FILE_MAP_READ | FILE_MAP_WRITE).0 | READ_CONTROL;
        // SAFETY: `wide_name` is NUL-terminated.
        let mapping = unsafe { OpenFileMappingW(access, false, &wide_name) }.map_err(io_error)?;
        // SAFETY: `mapping` is an open handle owned by this function.
        let mapping = unsafe { OwnedHandle::from_raw_handle(mapping.0) };
        if !kernel_object_owned_by(HANDLE(mapping.as_raw_handle()), &UserSid::current()?)? {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the shared block is not owned by the current user",
            ));
        }
        Self::map(mapping, 0)
    }

    /// Maps the whole object. `len` is the known size, or 0 to ask the system.
    fn map(mapping: OwnedHandle, len: usize) -> io::Result<Self> {
        // SAFETY: `mapping` is an open file-mapping handle; 0 bytes maps the whole object.
        let address = unsafe {
            MapViewOfFile(HANDLE(mapping.as_raw_handle()), FILE_MAP_READ | FILE_MAP_WRITE, 0, 0, 0)
        };
        let view = NonNull::new(address.Value.cast::<u8>()).ok_or_else(io::Error::last_os_error)?;
        let mut block = Self { view, len, _mapping: mapping };
        if len == 0 {
            let mut info = MEMORY_BASIC_INFORMATION::default();
            // SAFETY: `info` is writable for the size passed; the address is our mapped view.
            let written = unsafe {
                VirtualQuery(
                    Some(view.as_ptr().cast_const().cast()),
                    &mut info,
                    size_of::<MEMORY_BASIC_INFORMATION>(),
                )
            };
            if written == 0 {
                return Err(io::Error::last_os_error());
            }
            block.len = info.RegionSize;
        }
        if block.len < OFFSET_PLAN {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "shared block is too small"));
        }
        Ok(block)
    }

    /// The `u32` field at `offset`, as an atomic: the other process may write it at any time.
    fn field(&self, offset: usize) -> &AtomicU32 {
        // Proven invariant: every caller passes one of the `OFFSET_*` header constants.
        assert!(offset.is_multiple_of(4) && offset + 4 <= OFFSET_MESSAGE);
        // SAFETY: the view is page-aligned and at least OFFSET_PLAN bytes long (checked in
        // `map`), so the field is in bounds and aligned; it stays mapped while `self` lives.
        // Shared memory is only ever accessed through atomics or raw copies, never through
        // `&mut` references.
        unsafe { AtomicU32::from_ptr(self.view.as_ptr().add(offset).cast()) }
    }

    fn state(&self) -> &AtomicU32 {
        self.field(OFFSET_STATE)
    }

    /// Moves the state from `from` to `to` if it is still `from`.
    fn advance(&self, from: u32, to: u32) -> bool {
        self.state().compare_exchange(from, to, Ordering::AcqRel, Ordering::Acquire).is_ok()
    }

    /// Copies `bytes` into the block at `offset`. Returns `false` when they do not fit.
    fn write_bytes(&self, offset: usize, bytes: &[u8]) -> bool {
        if offset.checked_add(bytes.len()).is_none_or(|end| end > self.len) {
            return false;
        }
        // SAFETY: the destination range is inside the mapped view (checked above) and cannot
        // overlap `bytes`, which is ordinary memory of this process.
        unsafe {
            ptr::copy_nonoverlapping(bytes.as_ptr(), self.view.as_ptr().add(offset), bytes.len())
        };
        true
    }

    /// Copies `len` bytes out of the block. `None` when the range is out of bounds.
    fn read_bytes(&self, offset: usize, len: usize) -> Option<Vec<u8>> {
        if offset.checked_add(len).is_none_or(|end| end > self.len) {
            return None;
        }
        let mut bytes = vec![0u8; len];
        // SAFETY: the source range is inside the mapped view (checked above); the destination
        // is a fresh vector of the same length.
        unsafe {
            ptr::copy_nonoverlapping(self.view.as_ptr().add(offset), bytes.as_mut_ptr(), len)
        };
        Some(bytes)
    }

    /// Helper side: records a failure and publishes it, unless the launcher has cancelled.
    fn fail(&self, error: &io::Error) {
        let message = error.to_string();
        let mut end = message.len().min(MESSAGE_CAPACITY);
        while !message.is_char_boundary(end) {
            end -= 1;
        }
        self.write_bytes(OFFSET_MESSAGE, &message.as_bytes()[..end]);
        self.field(OFFSET_MESSAGE_LEN).store(end as u32, Ordering::Relaxed);
        let code = error.raw_os_error().unwrap_or(0).cast_unsigned();
        self.field(OFFSET_ERROR_CODE).store(code, Ordering::Relaxed);
        if !self.advance(STATE_CLAIMED, STATE_FAILED) {
            self.advance(STATE_COMMITTED, STATE_FAILED);
        }
    }

    /// Launcher side: gives up. Cancels the plan if the helper has not committed yet, and
    /// returns the state after that: `STATE_CANCELLED` means nothing was, or will be, started.
    fn abandon(&self) -> u32 {
        // The state only moves forward, so trying the two cancellable states in order is
        // enough: if both exchanges fail, the helper has committed, finished, or failed.
        if self.advance(STATE_PENDING, STATE_CANCELLED)
            || self.advance(STATE_CLAIMED, STATE_CANCELLED)
        {
            return STATE_CANCELLED;
        }
        self.state().load(Ordering::Acquire)
    }
}

impl Drop for SharedBlock {
    fn drop(&mut self) {
        // SAFETY: `view` is the base address returned by `MapViewOfFile`, and no reference
        // into the view outlives `self`.
        let _ = unsafe {
            UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: self.view.as_ptr().cast() })
        };
    }
}

// --- plan encoding and token -----------------------------------------------------------------

/// Serialises the plan as five length-prefixed UTF-16 arrays (little endian).
fn encode_plan(plan: &Plan) -> Vec<u8> {
    let fields = [&plan.program, &plan.command_line, &plan.env_block, &plan.cwd, &plan.log_file];
    let mut bytes = Vec::new();
    for field in fields {
        bytes.extend((field.len() as u32).to_le_bytes());
        bytes.extend(field.iter().flat_map(|unit| unit.to_le_bytes()));
    }
    bytes
}

/// The inverse of [`encode_plan`]. `None` for anything malformed.
fn decode_plan(mut bytes: &[u8]) -> Option<Plan> {
    let mut next = || {
        let (len, rest) = bytes.split_first_chunk::<4>()?;
        let len = (u32::from_le_bytes(*len) as usize).checked_mul(2)?;
        let (field, rest) = rest.split_at_checked(len)?;
        bytes = rest;
        Some(field.chunks_exact(2).map(|pair| u16::from_le_bytes([pair[0], pair[1]])).collect())
    };
    let plan = Plan {
        program: next()?,
        command_line: next()?,
        env_block: next()?,
        cwd: next()?,
        log_file: next()?,
    };
    (bytes.is_empty() && plan.is_well_formed()).then_some(plan)
}

/// SHA-256 of an encoded plan, in lowercase hex.
fn plan_digest(encoded: &[u8]) -> String {
    let mut hex = String::with_capacity(64);
    for byte in Sha256::digest(encoded).iter() {
        // Writing to a `String` cannot fail.
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// The parts of a helper token `<block id>-<plan digest>`, where the block id is
/// `<launcher pid>-<nonce>`. `None` for anything else.
fn parse_token(token: &str) -> Option<(&str, &str)> {
    let hex = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_hexdigit());
    let (block_id, digest) = token.rsplit_once('-')?;
    let (pid, nonce) = block_id.split_once('-')?;
    (pid.bytes().all(|byte| byte.is_ascii_digit())
        && !pid.is_empty()
        && hex(nonce)
        && digest.len() == 64
        && hex(digest))
    .then_some((block_id, digest))
}

/// The object name of the shared block, in the session's namespace.
fn block_name(block_id: &str) -> String {
    format!(r"Local\console-detach-{block_id}")
}

/// A random number without a dependency: the standard library seeds each `RandomState` from
/// the system's random number generator.
fn random_u64() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    std::collections::hash_map::RandomState::new().build_hasher().finish()
}

/// A fresh block id: `<this process's id>-<nonce>`.
fn new_block_id() -> String {
    format!("{}-{:016x}", std::process::id(), random_u64())
}

fn method_code(method: SpawnMethod) -> u32 {
    match method {
        SpawnMethod::NotInJob => 1,
        SpawnMethod::Breakaway => 2,
        _ => 3,
    }
}

// --- launcher side ---------------------------------------------------------------------------

/// Starts `plan` through WMI and `helper`. On success the process is running; the returned
/// method is the one the helper used. On failure nothing that the broker started is running
/// (see the module documentation for the two residual cases).
pub(super) fn spawn_through_broker(
    plan: &Plan,
    helper: &BrokerHelper,
) -> Result<BrokerReport, BrokerError> {
    let encoded = encode_plan(plan);
    let block_id = new_block_id();
    let token = format!("{block_id}-{}", plan_digest(&encoded));
    let command_line = helper_command_line(helper, &token);
    if command_line.len() >= MAX_COMMAND_LINE {
        return Err(BrokerError::CommandLineTooLong);
    }

    let block = SharedBlock::create(&block_name(&block_id), OFFSET_PLAN + encoded.len())
        .map_err(BrokerError::Block)?;
    block.field(OFFSET_MAGIC).store(MAGIC, Ordering::Relaxed);
    block.field(OFFSET_PLAN_LEN).store(encoded.len() as u32, Ordering::Relaxed);
    if !block.write_bytes(OFFSET_PLAN, &encoded) {
        return Err(BrokerError::Block(io::Error::other("plan does not fit the shared block")));
    }
    block.state().store(STATE_PENDING, Ordering::Release);

    let helper_pid = match wmi_create_process(command_line, plan.cwd.clone()) {
        Ok(pid) => pid,
        Err(error) => {
            // The WMI thread may still be running. If a helper appears later it must not act.
            if block.abandon() == STATE_CANCELLED {
                return Err(error);
            }
            // A helper exists after all and has gone too far to be cancelled.
            return wait_for_helper(&block, None, false);
        }
    };
    tracing::debug!(helper_pid, "broker helper started through WMI");

    // SAFETY: no pointers are passed; failure (the helper may have exited already) is handled.
    let opened = unsafe { OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_TERMINATE, false, helper_pid) };
    let (helper_process, helper_exited) = match opened {
        // SAFETY: on success the handle is open and owned by this function.
        Ok(handle) => (Some(unsafe { OwnedHandle::from_raw_handle(handle.0) }), false),
        // No process has this ID any more: the helper has already finished.
        Err(error) if error.code() == ERROR_INVALID_PARAMETER.to_hresult() => (None, true),
        Err(_) => (None, false),
    };
    wait_for_helper(&block, helper_process.as_ref(), helper_exited)
}

/// The helper's command line: program, its arguments, then the token argument. No terminator.
fn helper_command_line(helper: &BrokerHelper, token: &str) -> Vec<u16> {
    let token_arg = format!("{HELPER_ARG_PREFIX}{token}");
    let mut line = Vec::new();
    win::append_argument(&mut line, helper.program.as_os_str(), true);
    for arg in helper.args.iter().map(|arg| arg.as_os_str()).chain([OsStr::new(&token_arg)]) {
        line.push(u16::from(b' '));
        win::append_argument(&mut line, arg, false);
    }
    line
}

/// Terminates the process that a vanished helper had committed to. It may never have been
/// resumed, and nobody would report it; the launcher is about to start its own.
fn terminate_committed(pid: u32) {
    // SAFETY: no pointers are passed; failure is handled.
    match unsafe { OpenProcess(PROCESS_TERMINATE, false, pid) } {
        Ok(handle) => {
            // SAFETY: on success the handle is open and owned by this function.
            let handle = unsafe { OwnedHandle::from_raw_handle(handle.0) };
            // SAFETY: `handle` is open with PROCESS_TERMINATE access.
            if let Err(error) = unsafe { TerminateProcess(HANDLE(handle.as_raw_handle()), 1) } {
                tracing::warn!(pid, %error, "cannot terminate the process of a vanished helper");
            }
        }
        // No such process: it never ran, or it has ended already.
        Err(error) if error.code() == ERROR_INVALID_PARAMETER.to_hresult() => {}
        Err(error) => {
            tracing::warn!(pid, %error, "cannot open the process of a vanished helper");
        }
    }
}

/// Waits until the helper publishes a result, exits, or runs out of time.
///
/// `helper_exited` says that the helper is known to have ended already; its result, if any,
/// is then in the block.
fn wait_for_helper(
    block: &SharedBlock,
    helper_process: Option<&OwnedHandle>,
    mut helper_exited: bool,
) -> Result<BrokerReport, BrokerError> {
    const POLL_MS: u32 = 10;
    let deadline = Instant::now() + HELPER_TIMEOUT;
    loop {
        let seen = block.state().load(Ordering::Acquire);
        match seen {
            STATE_DONE => {
                let method = match block.field(OFFSET_METHOD).load(Ordering::Relaxed) {
                    1 => SpawnMethod::NotInJob,
                    2 => SpawnMethod::Breakaway,
                    _ => SpawnMethod::InsideJob,
                };
                let flags = block.field(OFFSET_HELPER_FLAGS).load(Ordering::Relaxed);
                return Ok(BrokerReport {
                    outcome: Outcome {
                        pid: block.field(OFFSET_PID).load(Ordering::Relaxed),
                        method,
                        in_job: block.field(OFFSET_IN_JOB).load(Ordering::Relaxed) != 0,
                    },
                    helper_in_job: flags & HELPER_IN_JOB != 0,
                    helper_has_console: flags & HELPER_HAS_CONSOLE != 0,
                });
            }
            STATE_FAILED => {
                let len = block.field(OFFSET_MESSAGE_LEN).load(Ordering::Relaxed) as usize;
                let message = block.read_bytes(OFFSET_MESSAGE, len.min(MESSAGE_CAPACITY));
                return Err(BrokerError::Helper {
                    code: block.field(OFFSET_ERROR_CODE).load(Ordering::Relaxed),
                    message: String::from_utf8_lossy(&message.unwrap_or_default()).into_owned(),
                });
            }
            _ => {}
        }

        let timed_out = Instant::now() >= deadline;
        if helper_exited || timed_out {
            if timed_out
                && !helper_exited
                && let Some(process) = helper_process
            {
                // Stop the helper, so that the state cannot move any further under us.
                // SAFETY: `process` is an open handle with PROCESS_TERMINATE access.
                let _ = unsafe { TerminateProcess(HANDLE(process.as_raw_handle()), 1) };
                // SAFETY: `process` is an open handle with SYNCHRONIZE access.
                unsafe { WaitForSingleObject(HANDLE(process.as_raw_handle()), 5_000) };
            }
            // The error names the state the helper left the block in.
            let give_up = |state| {
                if helper_exited {
                    BrokerError::HelperGone(state)
                } else {
                    BrokerError::Timeout("the broker helper")
                }
            };
            return match block.abandon() {
                // It finished at the last moment: the next round returns the result.
                STATE_DONE | STATE_FAILED => continue,
                // The helper committed and then vanished (or hangs). The process exists, may
                // never have been resumed, and nobody will report it.
                STATE_COMMITTED => {
                    terminate_committed(block.field(OFFSET_PID).load(Ordering::Relaxed));
                    Err(give_up(STATE_COMMITTED))
                }
                // Cancelled: nothing was started and nothing will be.
                _ => Err(give_up(seen)),
            };
        }

        match helper_process {
            Some(process) => {
                // SAFETY: `process` is an open handle with SYNCHRONIZE access.
                let wait = unsafe { WaitForSingleObject(HANDLE(process.as_raw_handle()), POLL_MS) };
                // The state is read once more before anything is concluded from the exit.
                helper_exited = wait == WAIT_OBJECT_0;
            }
            None => std::thread::sleep(Duration::from_millis(u64::from(POLL_MS))),
        }
    }
}

/// Runs `Win32_Process.Create` on a thread of its own and returns the new process ID.
///
/// COM is initialised per thread, and the caller's thread may already live in an apartment of
/// a different kind, so the call gets a fresh thread. That also bounds the wait.
fn wmi_create_process(command_line: Vec<u16>, cwd: Vec<u16>) -> Result<u32, BrokerError> {
    let (sender, receiver) = mpsc::channel();
    std::thread::Builder::new()
        .name("console-detach-wmi".to_owned())
        .spawn(move || {
            let _ = sender.send(wmi_thread(&command_line, &cwd));
        })
        .map_err(BrokerError::Block)?;
    receiver.recv_timeout(WMI_TIMEOUT).map_err(|_| BrokerError::Timeout("WMI"))?
}

/// Balances a successful `CoInitializeEx` on drop.
struct ComGuard;

impl Drop for ComGuard {
    fn drop(&mut self) {
        // SAFETY: created only after `CoInitializeEx` succeeded on this thread, and dropped
        // after every COM object of the thread has been released.
        unsafe { CoUninitialize() };
    }
}

fn wmi_thread(command_line: &[u16], cwd: &[u16]) -> Result<u32, BrokerError> {
    // SAFETY: called on a fresh thread that has not initialised COM.
    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok().map_err(BrokerError::Wmi)?;
    let _com = ComGuard;
    // Every COM object is local to `wmi_create` and released before `_com` is dropped.
    let (return_value, pid) = wmi_create(command_line, cwd).map_err(BrokerError::Wmi)?;
    if return_value != 0 {
        return Err(BrokerError::WmiReturn(return_value));
    }
    Ok(pid)
}

/// Calls `Win32_Process.Create(CommandLine, CurrentDirectory, ProcessStartupInformation)` in
/// `ROOT\CIMV2`. Returns the method's return value and the process ID.
///
/// The helper is created without a console (`DETACHED_PROCESS`) and hidden, so nothing flashes
/// on the user's desktop.
fn wmi_create(command_line: &[u16], cwd: &[u16]) -> windows::core::Result<(i32, u32)> {
    let trim = |text: &[u16]| {
        let end = text.iter().position(|&unit| unit == 0).unwrap_or(text.len());
        BSTR::from_wide(&text[..end])
    };
    let missing = || windows::core::Error::from(windows::Win32::Foundation::E_POINTER);
    let create_flags = (DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP).0.cast_signed();

    // SAFETY: COM is initialised on this thread (see `wmi_thread`). Every call below is a COM
    // method call on an interface pointer that the previous call returned, with arguments
    // that live until the call returns: BSTR and VARIANT temporaries, string literals, and
    // out-pointers to local `Option`s.
    unsafe {
        let locator: IWbemLocator = CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER)?;
        let services = locator.ConnectServer(
            &BSTR::from(r"ROOT\CIMV2"),
            &BSTR::new(),
            &BSTR::new(),
            &BSTR::new(),
            0,
            &BSTR::new(),
            None,
        )?;
        // WMI must be allowed to impersonate the caller: the process is created as this user.
        CoSetProxyBlanket(
            &services,
            RPC_C_AUTHN_WINNT,
            RPC_C_AUTHZ_NONE,
            PCWSTR::null(),
            RPC_C_AUTHN_LEVEL_CALL,
            RPC_C_IMP_LEVEL_IMPERSONATE,
            None,
            EOAC_NONE,
        )?;

        let class = |name: &str| -> windows::core::Result<IWbemClassObject> {
            let mut object = None;
            services.GetObject(
                &BSTR::from(name),
                WBEM_FLAG_RETURN_WBEM_COMPLETE,
                None,
                Some(&mut object),
                None,
            )?;
            object.ok_or_else(missing)
        };

        let startup = class("Win32_ProcessStartup")?.SpawnInstance(0)?;
        startup.Put(w!("CreateFlags"), 0, &VARIANT::from(create_flags), 0)?;
        startup.Put(w!("ShowWindow"), 0, &VARIANT::from(0i32), 0)?; // SW_HIDE

        let mut in_signature = None;
        class("Win32_Process")?.GetMethod(w!("Create"), 0, &mut in_signature, ptr::null_mut())?;
        let arguments = in_signature.ok_or_else(missing)?.SpawnInstance(0)?;
        arguments.Put(w!("CommandLine"), 0, &VARIANT::from(trim(command_line)), 0)?;
        arguments.Put(w!("CurrentDirectory"), 0, &VARIANT::from(trim(cwd)), 0)?;
        let startup: IUnknown = startup.cast()?;
        arguments.Put(w!("ProcessStartupInformation"), 0, &VARIANT::from(startup), 0)?;

        let mut result = None;
        services.ExecMethod(
            &BSTR::from("Win32_Process"),
            &BSTR::from("Create"),
            WBEM_FLAG_RETURN_WBEM_COMPLETE,
            None,
            &arguments,
            Some(&mut result),
            None,
        )?;
        let result = result.ok_or_else(missing)?;

        let mut return_value = VARIANT::default();
        result.Get(w!("ReturnValue"), 0, &mut return_value, None, None)?;
        let return_value = i32::try_from(&return_value)?;
        if return_value != 0 {
            return Ok((return_value, 0));
        }
        let mut pid = VARIANT::default();
        result.Get(w!("ProcessId"), 0, &mut pid, None, None)?;
        Ok((0, u32::try_from(&pid)?))
    }
}

// --- helper side -----------------------------------------------------------------------------

/// The helper half of [`super::broker_helper_main`]: `None` when this process was not started
/// as a broker helper.
pub(super) fn helper_main() -> Option<i32> {
    let token = std::env::args_os()
        .skip(1)
        .find_map(|arg| arg.to_str()?.strip_prefix(HELPER_ARG_PREFIX).map(str::to_owned))?;
    Some(run_helper(&token))
}

/// Exit codes: 0 done (success or a failure reported through the block), 2 bad token,
/// 3 no block or not our user's block, 4 not a block of this protocol, 5 cancelled or taken.
fn run_helper(token: &str) -> i32 {
    let Some((block_id, digest)) = parse_token(token) else {
        return 2;
    };
    let Ok(block) = SharedBlock::open(&block_name(block_id)) else {
        return 3;
    };
    if block.field(OFFSET_MAGIC).load(Ordering::Relaxed) != MAGIC {
        return 4;
    }
    // From here on the launcher is waiting for us; before, it could still be anybody's block.
    if !block.advance(STATE_PENDING, STATE_CLAIMED) {
        return 5;
    }

    let mut flags = 0;
    if win::current_process_in_job().unwrap_or(false) {
        flags |= HELPER_IN_JOB;
    }
    // SAFETY: no arguments; returns 0 when the process has no console.
    if unsafe { GetConsoleCP() } != 0 {
        flags |= HELPER_HAS_CONSOLE;
    }
    block.field(OFFSET_HELPER_FLAGS).store(flags, Ordering::Relaxed);

    let plan_len = block.field(OFFSET_PLAN_LEN).load(Ordering::Relaxed) as usize;
    let Some(encoded) = block.read_bytes(OFFSET_PLAN, plan_len) else {
        block.fail(&io::Error::new(io::ErrorKind::InvalidData, "plan is out of bounds"));
        return 0;
    };
    // The digest came through WMI on our command line, not through the block: a plan that
    // was changed in the block after the launcher wrote it does not match.
    if plan_digest(&encoded) != digest.to_ascii_lowercase() {
        block.fail(&io::Error::new(io::ErrorKind::InvalidData, "plan does not match the token"));
        return 0;
    }
    let Some(plan) = decode_plan(&encoded) else {
        block.fail(&io::Error::new(io::ErrorKind::InvalidData, "malformed plan"));
        return 0;
    };

    // The process exists but is suspended when `commit` runs. It may run only if the launcher
    // has not cancelled; from then on the launcher can no longer cancel.
    let commit = |outcome: &Outcome| {
        block.field(OFFSET_PID).store(outcome.pid, Ordering::Relaxed);
        block.field(OFFSET_METHOD).store(method_code(outcome.method), Ordering::Relaxed);
        block.field(OFFSET_IN_JOB).store(u32::from(outcome.in_job), Ordering::Relaxed);
        block.advance(STATE_CLAIMED, STATE_COMMITTED)
    };
    // No broker from here: the helper is the broker's end of the line.
    match win::start(&plan, None, &commit) {
        Ok(_) => {
            block.advance(STATE_COMMITTED, STATE_DONE);
            0
        }
        // The launcher cancelled; the process was terminated before it ran.
        Err(StartFailure::NotCommitted) => 5,
        Err(StartFailure::Error(error)) => {
            let os_error = match &error {
                SpawnError::Start { source, .. }
                | SpawnError::LogFile { source, .. }
                | SpawnError::Stdio(source) => source.raw_os_error(),
                SpawnError::InvalidCommand(_) => None,
            };
            let text = error.to_string();
            block.fail(&match os_error {
                Some(code) => io::Error::from_raw_os_error(code),
                None => io::Error::other(text),
            });
            0
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::*;
    use crate::dirs::win::wide;

    fn plan() -> Plan {
        Plan {
            program: wide(OsStr::new(r"C:\Program Files\Console\consoled.exe")),
            command_line: wide(OsStr::new(r#""C:\Program Files\Console\consoled.exe" --x"#)),
            env_block: "A=1\0B=ü\0\0".encode_utf16().collect(),
            cwd: wide(OsStr::new(r"C:\Windows\System32")),
            log_file: wide(OsStr::new(r"C:\logs\daemon.log")),
        }
    }

    /// Entry point when the broker starts this unit-test binary as its helper. A normal test
    /// run passes straight through.
    #[test]
    fn helper_entry() {
        if let Some(code) = helper_main() {
            std::process::exit(code);
        }
    }

    fn this_binary_as_helper() -> BrokerHelper {
        BrokerHelper {
            program: std::env::current_exe().unwrap(),
            args: ["--exact", "spawn::broker::tests::helper_entry", "--nocapture"]
                .into_iter()
                .map(Into::into)
                .collect(),
        }
    }

    fn cmd_exe() -> PathBuf {
        let system = std::env::var_os("SystemRoot").expect("SystemRoot");
        Path::new(&system).join("System32").join("cmd.exe")
    }

    /// A plan that makes `cmd.exe` write `text` to `log`.
    fn echo_plan(text: &str, log: &Path) -> Plan {
        let cmd = super::super::DetachedCommand {
            program: cmd_exe(),
            args: vec!["/d".into(), "/c".into(), format!("echo {text}").into()],
            env: Vec::new(),
            cwd: None,
            log_file: log.to_owned(),
        };
        Plan::new(&cmd).unwrap()
    }

    fn wait_for_text(log: &Path, text: &str) -> bool {
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            if std::fs::read_to_string(log).unwrap_or_default().contains(text) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    /// A launcher-side block with `plan` in it, as `spawn_through_broker` sets it up, and the
    /// token a helper would get.
    fn published(plan: &Plan) -> (SharedBlock, String) {
        let encoded = encode_plan(plan);
        let block_id = new_block_id();
        let block = SharedBlock::create(&block_name(&block_id), OFFSET_PLAN + encoded.len())
            .expect("create block");
        block.field(OFFSET_MAGIC).store(MAGIC, Ordering::Relaxed);
        block.field(OFFSET_PLAN_LEN).store(encoded.len() as u32, Ordering::Relaxed);
        assert!(block.write_bytes(OFFSET_PLAN, &encoded));
        (block, format!("{block_id}-{}", plan_digest(&encoded)))
    }

    /// The broker on its own, whatever job this test process is in or not in: WMI starts the
    /// helper outside every job and without a console (nothing flashes on the desktop), and
    /// the helper starts the program with the plan's standard I/O.
    #[test]
    fn broker_starts_the_program_outside_every_job() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("out.log");
        let report =
            spawn_through_broker(&echo_plan("broker-ok", &log), &this_binary_as_helper()).unwrap();
        assert!(!report.helper_in_job, "WMI started the helper inside a job");
        assert!(!report.helper_has_console, "WMI gave the helper a console");
        assert_eq!(report.outcome.method, SpawnMethod::NotInJob);
        assert!(!report.outcome.in_job);
        assert_ne!(report.outcome.pid, 0);
        assert!(wait_for_text(&log, "broker-ok"), "the program wrote nothing to its log");
    }

    /// A helper executable that does not call the hook must not hang the launcher or start
    /// anything: the launcher sees it exit without a result, and cancels the plan.
    #[test]
    fn a_helper_that_ignores_the_token_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("out.log");
        let helper =
            BrokerHelper { program: cmd_exe(), args: vec!["/d".into(), "/c".into(), "rem".into()] };
        let error = spawn_through_broker(&echo_plan("never", &log), &helper).unwrap_err();
        assert!(matches!(error, BrokerError::HelperGone(STATE_PENDING)), "{error:?}");
        assert!(!log.exists());
    }

    #[test]
    fn plan_round_trips() {
        assert_eq!(decode_plan(&encode_plan(&plan())), Some(plan()));
    }

    #[test]
    fn malformed_plans_are_rejected() {
        let encoded = encode_plan(&plan());
        assert_eq!(decode_plan(&encoded[..encoded.len() - 1]), None);
        assert_eq!(decode_plan(&[]), None);
        let mut trailing = encoded.clone();
        trailing.push(0);
        assert_eq!(decode_plan(&trailing), None);
        let mut huge = encoded;
        huge[..4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(decode_plan(&huge), None);
        // A plan whose strings are not terminated must not reach CreateProcessW.
        let mut unterminated = plan();
        unterminated.program.pop();
        assert_eq!(decode_plan(&encode_plan(&unterminated)), None);
    }

    #[test]
    fn tokens_carry_block_id_and_digest() {
        let digest = plan_digest(b"abc");
        // The SHA-256 test vector for "abc".
        assert_eq!(digest, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        let token = format!("1234-00ff00ff00ff00ff-{digest}");
        assert_eq!(parse_token(&token), Some(("1234-00ff00ff00ff00ff", digest.as_str())));
        let bad = [
            String::new(),
            "1234".to_owned(),
            "1234-00ff".to_owned(),
            format!("1234-{digest}"),
            format!("x-00ff-{digest}"),
            format!("1234-zz-{digest}"),
            format!(r"..\x-00ff-{digest}"),
            format!("1234-00ff-{}", &digest[1..]),
        ];
        for token in &bad {
            assert_eq!(parse_token(token), None, "{token}");
        }
    }

    #[test]
    fn shared_block_carries_plan_and_result_between_two_mappings() {
        let (launcher, token) = published(&plan());
        let (block_id, _) = parse_token(&token).unwrap();

        let helper = SharedBlock::open(&block_name(block_id)).unwrap();
        let len = helper.field(OFFSET_PLAN_LEN).load(Ordering::Relaxed) as usize;
        let read = helper.read_bytes(OFFSET_PLAN, len);
        assert_eq!(read.as_deref().and_then(decode_plan), Some(plan()));
        assert!(helper.advance(STATE_PENDING, STATE_CLAIMED));
        helper.fail(&io::Error::from_raw_os_error(5));
        assert_eq!(launcher.state().load(Ordering::Acquire), STATE_FAILED);
        assert_eq!(launcher.field(OFFSET_ERROR_CODE).load(Ordering::Relaxed), 5);

        // Out-of-bounds access is refused, not undefined.
        assert!(helper.read_bytes(helper.len, 1).is_none());
        assert!(!helper.write_bytes(usize::MAX, &[1]));
        // A second create with the same name must not adopt the existing object.
        assert!(SharedBlock::create(&block_name(block_id), OFFSET_PLAN).is_err());
    }

    /// The block is owned by the user and labelled at this process's integrity level with
    /// no-write-up and no-read-up, read back from the object itself.
    #[test]
    fn shared_block_is_owned_by_the_user_and_labelled() {
        use windows::Win32::Foundation::{HLOCAL, LocalFree};
        use windows::Win32::Security::Authorization::{
            ConvertSecurityDescriptorToStringSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1,
            SE_KERNEL_OBJECT,
        };
        use windows::Win32::Security::{
            DACL_SECURITY_INFORMATION, LABEL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION,
            PSECURITY_DESCRIPTOR,
        };
        use windows::core::PWSTR;

        let (block, _) = published(&plan());
        let user = UserSid::current().unwrap();
        let handle = HANDLE(block._mapping.as_raw_handle());
        assert!(kernel_object_owned_by(handle, &user).unwrap());

        let information =
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION | LABEL_SECURITY_INFORMATION;
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: `handle` is an open handle with full access; `descriptor` is a valid
        // out-pointer.
        let status = unsafe {
            GetSecurityInfo(
                handle,
                SE_KERNEL_OBJECT,
                information,
                None,
                None,
                None,
                None,
                Some(&mut descriptor),
            )
        };
        assert_eq!(status, ERROR_SUCCESS);
        let mut text = PWSTR::null();
        // SAFETY: `descriptor` is the valid descriptor returned above; `text` is a valid
        // out-pointer.
        unsafe {
            ConvertSecurityDescriptorToStringSecurityDescriptorW(
                descriptor,
                SDDL_REVISION_1,
                information,
                &mut text,
                None,
            )
        }
        .unwrap();
        // SAFETY: on success `text` is a NUL-terminated string.
        let sddl = unsafe { text.to_string() }.unwrap();
        // SAFETY: both were allocated by the system with `LocalAlloc` and are not used again.
        unsafe {
            LocalFree(Some(HLOCAL(text.0.cast())));
            LocalFree(Some(HLOCAL(descriptor.0)));
        }

        let sid = user.to_string_sid().unwrap();
        assert!(sddl.starts_with(&format!("O:{sid}D:P")), "{sddl}");
        // Exactly one access entry, for the user.
        let dacl = sddl.split("S:").next().unwrap();
        assert_eq!(dacl.matches('(').count(), 1, "{sddl}");
        assert!(dacl.contains(&format!(";;;{sid})")), "{sddl}");
        // Exactly one label entry: no-write-up and no-read-up at this process's own integrity
        // level. The system prints well-known levels by alias and others as a SID.
        let label = sddl.split("S:").nth(1).unwrap_or_else(|| panic!("no label in {sddl}"));
        let level = UserSid::integrity_level().unwrap().to_string_sid().unwrap();
        let alias = match level.as_str() {
            "S-1-16-4096" => "LW",
            "S-1-16-8192" => "ME",
            "S-1-16-12288" => "HI",
            "S-1-16-16384" => "SI",
            other => other,
        };
        assert_eq!(label.matches('(').count(), 1, "{sddl}");
        assert!(label.ends_with(&format!("(ML;;NWNR;;;{alias})")), "level {level}: {sddl}");
    }

    /// A plan that was changed in the block after the launcher published it is not started:
    /// the digest in the token, which did not travel through the block, does not match.
    #[test]
    fn a_plan_that_does_not_match_the_token_is_not_started() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("out.log");
        let (block, token) = published(&echo_plan("original", &log));
        // Something rewrites the plan after the launcher has published it.
        let forged = encode_plan(&echo_plan("forged", &log));
        block.field(OFFSET_PLAN_LEN).store(forged.len() as u32, Ordering::Relaxed);
        assert!(block.write_bytes(OFFSET_PLAN, &forged));

        assert_eq!(run_helper(&token), 0);
        assert_eq!(block.state().load(Ordering::Acquire), STATE_FAILED);
        let error = wait_for_helper(&block, None, true).unwrap_err();
        assert!(
            matches!(&error, BrokerError::Helper { message, .. } if message.contains("token")),
            "{error:?}"
        );
        assert!(!log.exists() || std::fs::read_to_string(&log).unwrap().is_empty());
    }

    /// The untampered plan, through the same in-process helper call, does run.
    #[test]
    fn a_plan_that_matches_the_token_is_started() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("out.log");
        let (block, token) = published(&echo_plan("original", &log));
        assert_eq!(run_helper(&token), 0);
        let report = wait_for_helper(&block, None, true).unwrap();
        assert_ne!(report.outcome.pid, 0);
        assert!(wait_for_text(&log, "original"));
    }

    #[test]
    fn a_cancelled_block_cannot_be_claimed() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("out.log");
        let (block, token) = published(&echo_plan("never", &log));
        assert_eq!(block.abandon(), STATE_CANCELLED);
        // The helper finds the block cancelled and starts nothing.
        assert_eq!(run_helper(&token), 5);
        assert_eq!(block.state().load(Ordering::Acquire), STATE_CANCELLED);
        assert!(!log.exists());
    }

    /// The launcher gives up after the helper has claimed the plan but before it commits: the
    /// cancellation wins, and the helper's commit is refused.
    #[test]
    fn a_claimed_block_can_still_be_cancelled_and_then_refuses_to_commit() {
        let (block, _) = published(&plan());
        assert!(block.advance(STATE_PENDING, STATE_CLAIMED));
        assert_eq!(block.abandon(), STATE_CANCELLED);
        assert!(!block.advance(STATE_CLAIMED, STATE_COMMITTED));
        // A late failure report does not resurrect it either.
        block.fail(&io::Error::other("late"));
        assert_eq!(block.state().load(Ordering::Acquire), STATE_CANCELLED);
    }

    /// The launcher gives up after the helper has committed and vanished: it cannot cancel
    /// any more, so it terminates the process the helper had created.
    #[test]
    fn a_committed_process_of_a_vanished_helper_is_terminated() {
        use std::os::windows::process::CommandExt;

        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut child = std::process::Command::new(cmd_exe())
            .args(["/d", "/c", "pause"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .unwrap();

        let (block, _) = published(&plan());
        assert!(block.advance(STATE_PENDING, STATE_CLAIMED));
        block.field(OFFSET_PID).store(child.id(), Ordering::Relaxed);
        assert!(block.advance(STATE_CLAIMED, STATE_COMMITTED));
        assert_eq!(block.abandon(), STATE_COMMITTED);

        let error = wait_for_helper(&block, None, true).unwrap_err();
        assert!(matches!(error, BrokerError::HelperGone(STATE_COMMITTED)), "{error:?}");
        // `pause` never returns by itself: the process ended because it was terminated.
        let deadline = Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                child.kill().unwrap();
                panic!("the committed process was not terminated");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(status.code(), Some(1));
    }

    #[test]
    fn helper_rejects_bad_tokens_and_missing_blocks() {
        assert_eq!(run_helper(""), 2);
        assert_eq!(run_helper(r"..\x"), 2);
        assert_eq!(run_helper("0-0000000000000000"), 2);
        let digest = plan_digest(b"");
        assert_eq!(run_helper(&format!("0-0000000000000000-{digest}")), 3);
    }

    #[test]
    fn helper_command_line_ends_with_the_token() {
        let helper = BrokerHelper {
            program: r"C:\Program Files\Console\console.exe".into(),
            args: vec!["--exact".into(), "two words".into(), r#"say "hi""#.into()],
        };
        let line = String::from_utf16(&helper_command_line(&helper, "12-ab-cd")).unwrap();
        assert_eq!(
            line,
            r#""C:\Program Files\Console\console.exe" --exact "two words" "say \"hi\"" console-detach-helper:12-ab-cd"#
        );
    }
}
