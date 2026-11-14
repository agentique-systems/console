#Requires -Version 7.0
# PreToolUse guard for both the Bash and PowerShell tools.
# Routes heavy cargo commands through scripts/cargo-slot(.ps1); protects shared caches.
# Exit 2 = block; stderr is fed back to Claude.
$raw = [Console]::In.ReadToEnd()
try { $cmd = ($raw | ConvertFrom-Json).tool_input.command } catch { exit 0 }
if ([string]::IsNullOrWhiteSpace($cmd)) { exit 0 }

# Remove sanctioned wrapper invocations, then look for any remaining heavy cargo call.
$stripped = [regex]::Replace($cmd, '[^\s;&|()]*scripts[\\/]cargo-slot(\.ps1)?[^;&|\r\n]*', '')
$heavy = '(^|[;&|(`\s{])cargo(\.exe)?(\s+\+\S+)?\s+(build|b|check|c|test|t|run|r|clippy|bench|doc|nextest|fuzz|install|miri|llvm-cov)(\s|$)'
if ($stripped -match $heavy) {
  [Console]::Error.WriteLine("BLOCKED by resource policy: run heavy cargo commands via 'pwsh scripts/cargo-slot.ps1 <args>' (or scripts/cargo-slot from Git Bash). It bounds RAM/disk with shared build slots. See CLAUDE.md 'Resource rules'.")
  exit 2
}
# Never delete shared caches / cargo home / user profile wholesale.
$del = '(Remove-Item|rm|rmdir|rd|del)\b[^;&|]*(console-dev|\.cargo([\\/\s]|$)|\$HOME([\\/\s]|$)|\$env:USERPROFILE([\\/\s]|$)|~([\\/\s]|$))'
if ($cmd -match $del) {
  [Console]::Error.WriteLine("BLOCKED: do not delete shared caches or home directories; use 'pwsh scripts/disk-gc.ps1'.")
  exit 2
}
exit 0
