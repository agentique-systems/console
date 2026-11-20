//! Temporary probe (removed before the work package ends): what the library answers.

use console_terminal::{DefaultEmulator, DefaultScreen, ScreenOptions, VtScreen};

fn esc(bytes: &[u8]) -> String {
    bytes.escape_ascii().to_string()
}

#[test]
fn probe() {
    let queries: &[&[u8]] = &[
        b"\x1b[c",
        b"\x1b[0c",
        b"\x1b[>c",
        b"\x1b[>0c",
        b"\x1b[=c",
        b"\x1b[5n",
        b"\x1b[6n",
        b"\x1b[?6n",
        b"\x1b[?15n",
        b"\x1b[?25n",
        b"\x1b[?26n",
        b"\x1b[?53n",
        b"\x1b[?55n",
        b"\x1b[?56n",
        b"\x1b[?62n",
        b"\x1b[?63;1n",
        b"\x1b[?75n",
        b"\x1b[?85n",
        b"\x1b[?996n",
        b"\x1b[>q",
        b"\x1b[>0q",
        b"\x1b[4$p",
        b"\x1b[20$p",
        b"\x1b[?1$p",
        b"\x1b[?25$p",
        b"\x1b[?1049$p",
        b"\x1b[?2004$p",
        b"\x1b[?2026$p",
        b"\x1b[?2027$p",
        b"\x1b[?2048$p",
        b"\x1b[?9001$p",
        b"\x1b[?99999$p",
        b"\x1bP$qm\x1b\\",
        b"\x1bP$qr\x1b\\",
        b"\x1bP$q\"p\x1b\\",
        b"\x1bP$q q\x1b\\",
        b"\x1bP$q\"q\x1b\\",
        b"\x1bP+q544e\x1b\\",
        b"\x1b]4;1;?\x1b\\",
        b"\x1b]10;?\x07",
        b"\x1b]11;?\x07",
        b"\x1b]12;?\x07",
        b"\x1b]17;?\x07",
        b"\x1b]19;?\x07",
        b"\x1b]52;c;?\x07",
        b"\x1b]5522;type=read\x07",
        b"\x1b]1337;ReportCellSize\x07",
        b"\x1b]2;evil;id\x07\x1b[21t",
        b"\x1b]1;evil\x07\x1b[20t",
        b"\x1b[11t",
        b"\x1b[13t",
        b"\x1b[14t",
        b"\x1b[14;2t",
        b"\x1b[15t",
        b"\x1b[16t",
        b"\x1b[18t",
        b"\x1b[19t",
        b"\x1b[?u",
        b"\x1b[?4m",
        b"\x1b[x",
        b"\x1b[1x",
        b"\x1b[1$w",
        b"\x1b[2$w",
        b"\x1b[1$u",
        b"\x1b[&u",
        b"\x1b[1;1;1;1;2;2*y",
        b"\x05",
        b"\x1b[?1;1S",
        b"\x1b[?2048h",
        b"\x1b_Gi=1,a=q;AAAA\x1b\\",
        b"\x1b_Gi=1,a=q,t=f;L2V0Yy9wYXNzd2Q=\x1b\\",
        b"\x1b\x9fGi=2,a=q\x1b\\",
        b"\x1b G\x1b[6n",
        b"\x1b\x9b6n",
        b"\x9b6n",
        b"\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\",
        b"\x1b]7;file://host/tmp\x07",
        b"\x1b]9;4;1;50\x07",
        b"\x1b]777;notify;a;b\x07",
        b"\x1b]7501;state=busy\x07",
        b"\x1b]22;text\x07",
    ];
    for query in queries {
        let mut raw = DefaultScreen::new(80, 24, ScreenOptions::default()).unwrap();
        raw.feed_all(query);
        let library = raw.take_replies();
        let mut emulator = DefaultEmulator::new(80, 24, ScreenOptions::default()).unwrap();
        emulator.feed_all(query);
        let filtered = emulator.take_replies();
        println!(
            "PROBE {:<48} library={:<40} filtered={}",
            esc(query),
            esc(&library),
            esc(&filtered)
        );
    }
    // A resize with mode 2048 on.
    let mut emulator = DefaultEmulator::new(80, 24, ScreenOptions::default()).unwrap();
    emulator.feed_all(b"\x1b[?2048h");
    let _ = emulator.take_replies();
    emulator.resize(100, 30);
    println!("PROBE resize-2048 filtered={}", esc(&emulator.take_replies()));
    for path in [
        "/usr/sbin/sshd",
        "/usr/bin/ssh",
        "/usr/bin/ssh-keygen",
        "C:\\Windows\\System32\\OpenSSH\\sshd.exe",
        "C:\\Windows\\System32\\OpenSSH\\ssh.exe",
        "C:\\Windows\\System32\\OpenSSH\\ssh-keygen.exe",
        "C:\\Program Files\\OpenSSH\\sshd.exe",
    ] {
        println!("PROBE path {path} exists={}", std::path::Path::new(path).exists());
    }
    println!("PROBE os={} arch={}", std::env::consts::OS, std::env::consts::ARCH);
}
