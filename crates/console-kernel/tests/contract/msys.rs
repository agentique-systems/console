//! Evidence for bash on Windows (Git Bash, MSYS2): can an MSYS2 bash use the kernel channel's
//! inherited handles? Runs only on Windows with Git Bash installed; prints `SKIP` otherwise.
//!
//! MSYS2 (like Cygwin) gives a process started by a non-MSYS2 parent descriptors 0, 1 and 2
//! for its standard handles and nothing else. This test asks bash itself, without the kernel:
//! it lists its descriptors, tries to read the inherited handle's number as a descriptor, and
//! starts a native program (console-pty's `pty-fixture`, when it has been built into the same
//! target directory) that reports whether it received the two handles.

use std::ffi::OsString;
use std::io::{Read, Write};
use std::time::{Duration, Instant};

use console_pty::{InheritedPipe, Pty, PtySize, SpawnSpec, anonymous_pipe};

use crate::harness::{Shell, backend, printable, visible, windows};

#[test]
fn git_bash_and_inherited_handles() {
    if !windows() {
        eprintln!("SKIP: Windows only");
        return;
    }
    let Some(shell) = Shell::git_bash() else { return };
    let Some(backend) = backend() else { return };
    let fixture = std::env::current_exe()
        .ok()
        .and_then(|exe| Some(exe.parent()?.parent()?.join("pty-fixture.exe")))
        .filter(|path| path.is_file());

    let (from_host_read, mut to_shell) = anonymous_pipe().expect("pipe");
    let (_from_shell, to_host_write) = anonymous_pipe().expect("pipe");
    let inherited = vec![
        InheritedPipe::reader(from_host_read).expect("inheritable"),
        InheritedPipe::writer(to_host_write).expect("inheritable"),
    ];
    let (from, to) = (inherited[0].child_name(), inherited[1].child_name());
    let probe = match &fixture {
        Some(path) => {
            format!("'{}' inherited {from} {to}", path.display().to_string().replace('\\', "/"))
        }
        None => "echo no-fixture".to_owned(),
    };
    let script = format!(
        "echo \"fds:$(ls /proc/self/fd | tr '\\n' ' ')\"; \
         if IFS= read -r -t 2 line <&{from}; then echo \"fd-read:$line\"; else echo fd-read:failed; fi; \
         {probe}; echo \"probe-exit:$?\"; echo probe-done"
    );
    let env: Vec<(OsString, OsString)> = std::env::vars_os()
        .filter(|(name, _)| !name.eq_ignore_ascii_case("PSExecutionPolicyPreference"))
        .collect();
    let spec = SpawnSpec {
        program: shell.program.clone().into_os_string(),
        args: ["--norc", "--noprofile", "-c", &script].iter().map(OsString::from).collect(),
        cwd: None,
        env,
        size: PtySize::new(200, 40),
    };
    to_shell.write_all(b"hello-from-host\n").expect("write");
    let (pty, mut reader, _writer) =
        Pty::spawn_inheriting(&backend, &spec, inherited).expect("spawn");
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        while let Ok(n) = reader.read(&mut buf) {
            if n == 0 || done_tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    while !visible(&out).contains("probe-done") && Instant::now() < deadline {
        if let Ok(chunk) = done_rx.recv_timeout(Duration::from_millis(200)) {
            out.extend_from_slice(&chunk);
        }
    }
    let _ = pty.kill();
    let _ = pty.wait(Duration::from_secs(10));
    let _ = pty.terminate();
    let text = visible(&out);
    eprintln!("Git Bash with inherited handles {from},{to}:\n{text}");
    assert!(text.contains("probe-done"), "{}", printable(&out));
    // The observation this WP records (K.md): the handle is not a descriptor in bash.
    assert!(
        text.contains("fd-read:failed"),
        "bash read the inherited handle as a descriptor: {text}"
    );
    // A native program bash starts does inherit both handles (the fixture reports one byte
    // per handle, 01 for an open pipe). Only a current fixture knows `inherited`; one built
    // from another checkout exits with its usage code 64, and then there is nothing to check.
    if text.contains("INH:") {
        assert!(text.contains("INH:0101"), "{text}");
    } else if fixture.is_some() {
        eprintln!("NOTE: the pty-fixture.exe in this target directory predates `inherited`");
    }
    if fixture.is_none() {
        eprintln!(
            "NOTE: pty-fixture.exe is not built in this target directory: no native-child probe"
        );
    }
}
