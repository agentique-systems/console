//! Temporary diagnostic: cold-start timing of PowerShell completion.
#![cfg(windows)]
use std::process::Command;
use std::time::Instant;

const SCRIPT: &str = r#"
$sw = [Diagnostics.Stopwatch]::StartNew()
$p = Get-Process -Id $PID
"proc start-to-script: " + ((Get-Date) - $p.StartTime).TotalSeconds
"edition: " + $PSVersionTable.PSVersion + " modpath: " + $env:PSModulePath
"user: " + $env:USERNAME + " localappdata: " + $env:LOCALAPPDATA
$t1 = $sw.Elapsed.TotalSeconds
$r = TabExpansion2 -inputScript 'Get-Chi' -cursorColumn 7
"first TabExpansion2: " + ($sw.Elapsed.TotalSeconds - $t1) + " n=" + $r.CompletionMatches.Count
$t2 = $sw.Elapsed.TotalSeconds
$r = TabExpansion2 -inputScript 'Get-Chi' -cursorColumn 7
"second TabExpansion2: " + ($sw.Elapsed.TotalSeconds - $t2)
"cpu s: " + (Get-Process -Id $PID).CPU
Get-ChildItem -Recurse -Force -ErrorAction SilentlyContinue ($env:LOCALAPPDATA + '\Microsoft\Windows\PowerShell'), ($env:LOCALAPPDATA + '\Microsoft\PowerShell') -Filter 'ModuleAnalysisCache*' | ForEach-Object { "cache: " + $_.FullName + " " + $_.Length + " " + $_.LastWriteTime }
"#;

#[test]
fn diag_cold_completion() {
    let dir = std::env::temp_dir().join(format!("diag-cold-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("t.ps1");
    std::fs::write(&script, SCRIPT).unwrap();
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
    let exes = [
        format!("{root}\\System32\\WindowsPowerShell\\v1.0\\powershell.exe"),
        "C:\\Program Files\\PowerShell\\7\\pwsh.exe".to_string(),
    ];
    let dirs = [
        format!("{root}\\Microsoft.NET\\assembly\\GAC_MSIL\\System.Management.Automation"),
        format!("{root}\\System32\\WindowsPowerShell"),
        "C:\\Program Files\\PowerShell".to_string(),
    ];
    for d in &dirs {
        let t = Instant::now();
        let (mut n, mut bytes) = (0u64, 0u64);
        read_tree(std::path::Path::new(d), &mut n, &mut bytes);
        eprintln!("=== pre-read {d}: {n} files {} MiB in {:?}", bytes >> 20, t.elapsed());
    }
    for round in 1..=2 {
        for exe in &exes {
            let t = Instant::now();
            let out = Command::new(exe)
                .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-File"])
                .arg(&script)
                .output();
            match out {
                Ok(o) => eprintln!(
                    "=== round {round} {exe}: wall {:?}\n{}{}",
                    t.elapsed(),
                    String::from_utf8_lossy(&o.stdout),
                    String::from_utf8_lossy(&o.stderr)
                ),
                Err(e) => eprintln!("=== {exe}: {e}"),
            }
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

fn read_tree(dir: &std::path::Path, n: &mut u64, bytes: &mut u64) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            read_tree(&p, n, bytes);
        } else if let Ok(b) = std::fs::read(&p) {
            *n += 1;
            *bytes += b.len() as u64;
        }
    }
}
