# Console shell integration for PowerShell 7+ and Windows PowerShell 5.1 (spec 5.4, ADR-008).
# Written for Console. Licence: MIT OR Apache-2.0.
#
# Local sessions: Console passes this text inline (-NoExit -Command) and a one-time bootstrap
# token in CONSOLE_BOOTSTRAP_TOKEN. The text makes the session nonce here, inside the shell,
# announces it once in a hello that the token authenticates, and from then on reports on the
# verified channel (OSC 7711) with that nonce (ADR-008 Amendment B). As a file that a profile
# dot-sources (a remote host, a manual install) it never looks at the token and reports on
# the open channel (OSC 133 with aid, plus OSC 9;9 on Windows or OSC 7 elsewhere).
#
# Rules for this file (checked by tests): no double-quote character, no here-string, and
# comments only on lines of their own, because the text travels as one command-line argument
# with the comment lines removed. It must parse on Windows PowerShell 5.1. The lines between
# the two marks "injected only" exist in the inline text and not in the file for profiles.
#
# It defines one global variable (__ConsoleShell) and wraps three functions: prompt,
# Clear-Host, and PSConsoleHostReadLine when PSReadLine is loaded. It never changes the
# execution policy, never reads or writes a file, and never loads the profile (PowerShell has
# already done that).
& {
    # >>> injected only
    # The bootstrap token must not reach child processes, whatever happens next. What the
    # profiles started before this text has it already: that is why it is good for one hello
    # and nothing else.
    $token = $env:CONSOLE_BOOTSTRAP_TOKEN
    $env:CONSOLE_BOOTSTRAP_TOKEN = $null
    # A switch for tests: none stands for a system without a cryptographic random source.
    $source = $env:CONSOLE_REKEY_SOURCE
    $env:CONSOLE_REKEY_SOURCE = $null
    # <<< injected only
    $nonce = ''
    $level = ''
    $injected = $false

    # Constrained or restricted language mode: stay out of the way (no hello, no markers).
    if ([string]$ExecutionContext.SessionState.LanguageMode -ne 'FullLanguage') { return }

    try {
        $esc = [string][char]27
        $shell = 'powershell'
        $windows = $true
        if ($PSVersionTable.PSVersion.Major -ge 6) {
            $shell = 'pwsh'
            $windows = [bool]$IsWindows
        }

        # >>> injected only
        # Rekey at hello. The session nonce is made here from the system's cryptographic
        # generator and from nothing else. The hello goes out before any hook is installed.
        $injected = $true
        if ($token -cmatch '^[0-9a-f]{32}$') {
            $fresh = ''
            try {
                if ($source -ne 'none') {
                    $bytes = [byte[]]::new(16)
                    $generator = [System.Security.Cryptography.RandomNumberGenerator]::Create()
                    try { $generator.GetBytes($bytes) } finally { $generator.Dispose() }
                    $fresh = [System.BitConverter]::ToString($bytes).Replace('-', '').ToLowerInvariant()
                    if ($fresh -cnotmatch '^[0-9a-f]{32}$' -or $fresh -ceq $token -or $fresh -ceq ('0' * 32)) { $fresh = '' }
                }
            } catch { $fresh = '' }
            try {
                if ($fresh) {
                    # The last argument but one says whether command lines will be reported
                    # (full) or only prompts, exit codes and the directory (partial).
                    $level = 'partial'
                    if (Get-Item -LiteralPath function:PSConsoleHostReadLine -ErrorAction Ignore) { $level = 'full' }
                    [Console]::Write($esc + ']7711;' + $token + ';H;' + $shell + ';' + $PID + ';__CONSOLE_INTEGRATION_VERSION__;' + $level + ';n=' + $fresh + $esc + '\')
                    $nonce = $fresh
                } else {
                    # No cryptographic source, so no nonce. The token is spent all the same,
                    # on a hello without a nonce: Console then trusts nothing on this channel,
                    # and nobody who inherited the token can use it. The session goes on
                    # reporting on the open channel.
                    [Console]::Write($esc + ']7711;' + $token + ';H;' + $shell + ';' + $PID + ';__CONSOLE_INTEGRATION_VERSION__;none' + $esc + '\')
                }
            } catch { $nonce = '' }
        }
        $token = $null
        $fresh = $null
        # <<< injected only

        # Builds the scriptblock that gives the text of one marker: the verified form when the
        # session has a nonce, else the open form (which may be empty: some verbs have no
        # open-channel counterpart). The nonce lives only inside that closure. It is in no
        # variable and in no table, so that listing variables can never print it.
        $newText = {
            param([string]$Nonce)
            $esc = [string][char]27
            {
                param([string]$Verified, [string]$Open)
                if ($Nonce) {
                    $esc + ']7711;' + $Nonce + ';' + $Verified + $esc + '\'
                } elseif ($Open) {
                    $esc + ']' + $Open + $esc + '\'
                } else {
                    ''
                }
            }.GetNewClosure()
        }

        if (Test-Path -LiteralPath variable:global:__ConsoleShell) {
            # Loaded before in this shell: a profile carries the manual install. Its hooks stay.
            # >>> injected only
            # They report with the nonce of the hello above from now on.
            $s = $global:__ConsoleShell
            $s.Local = $true
            if ($nonce) {
                $s.Text = & $newText $nonce
                $s.Verified = $true
                $s.Level = $level
            }
            & $s.Utf8
            # <<< injected only
            return
        }

        $s = @{
            Version    = '__CONSOLE_INTEGRATION_VERSION__'
            Verified   = [bool]$nonce
            Level      = $level
            Local      = $injected
            Shell      = $shell
            Windows    = $windows
            Prompt     = $function:prompt
            ClearHost  = $null
            ReadLine   = $null
            Running    = $false
            HistoryId  = $null
            ExitBefore = $null
        }
        $s.Text = & $newText $nonce

        # Writes one marker.
        $s.Mark = {
            param([string]$Verified, [string]$Open)
            [Console]::Write([string](& $global:__ConsoleShell.Text $Verified $Open))
        }

        # base64url without padding of at most 3000 UTF-8 bytes of the text, cut on a character
        # boundary, followed by the flag argument ;t when something was cut (ADR-008: the whole
        # sequence stays under 4 KiB).
        $s.Encode = {
            param([string]$Text)
            $bytes = [System.Text.Encoding]::UTF8.GetBytes($Text)
            $count = $bytes.Length
            $flag = ''
            if ($count -gt 3000) {
                $count = 3000
                while ($count -gt 0 -and (($bytes[$count] -band 0xC0) -eq 0x80)) { $count-- }
                $flag = ';t'
            }
            [Convert]::ToBase64String($bytes, 0, $count).TrimEnd('=').Replace('+', '-').Replace('/', '_') + $flag
        }

        # Spec 6.6: Windows sessions run with the console code page set to UTF-8 for input and
        # output. Only for sessions Console started (the inline text ran).
        $s.Utf8 = {
            $st = $global:__ConsoleShell
            if ($st.Local -and $st.Windows) {
                try {
                    $utf8 = New-Object System.Text.UTF8Encoding $false
                    [Console]::InputEncoding = $utf8
                    [Console]::OutputEncoding = $utf8
                } catch { }
            }
        }

        $s.LastHistory = {
            Get-History -Count 1
        }

        # Wraps PSConsoleHostReadLine (defined by PSReadLine) so that the accepted command line
        # is known before it runs. Without PSReadLine the integration is prompt-only.
        $s.Hook = {
            $st = $global:__ConsoleShell
            if ($st.ReadLine) { return }
            $original = Get-Item -LiteralPath function:PSConsoleHostReadLine -ErrorAction Ignore
            if (-not $original) { return }
            $st.ReadLine = $original.ScriptBlock
            function global:PSConsoleHostReadLine {
                # First statement on purpose: PSReadLine reads $? on entry to colour the prompt.
                $line = & $global:__ConsoleShell.ReadLine
                try { & $global:__ConsoleShell.Accepted $line } catch { }
                $line
            }
            # The hello said partial because PSReadLine was not there yet. Command lines are
            # reported from now on: the hello is restated, under the session nonce.
            if ($st.Verified -and $st.Level -eq 'partial') {
                $st.Level = 'full'
                & $st.Mark ('H;' + $st.Shell + ';' + $PID + ';' + $st.Version + ';full') ''
            }
        }

        # Output start: a non-blank line was accepted and is about to run.
        $s.Accepted = {
            param($Line)
            $st = $global:__ConsoleShell
            if ($Line -is [string] -and $Line.Trim().Length -gt 0) {
                $st.Running = $true
                if ($st.Verified) {
                    & $st.Mark ('X;' + (& $st.Encode $Line)) ''
                } else {
                    & $st.Mark '' ('133;C;aid=' + $PID)
                }
            }
        }

        # Runs at the start of every prompt: command end, working directory, prompt start.
        $s.Before = {
            param([bool]$Ok)
            Set-StrictMode -Off
            $st = $global:__ConsoleShell
            # Whether the command that has just ended was read through the hook: one that
            # loaded PSReadLine itself was not, and still gets its command end below.
            $hooked = [bool]$st.ReadLine
            & $st.Hook
            $entry = & $st.LastHistory
            $id = [long]0
            if ($entry) { $id = [long]$entry.Id }
            # The stored value of $LASTEXITCODE, as an object: PowerShell stores a new object
            # every time a native program exits, so a changed reference means that a native
            # program ran in this command line, even when it left the same number as before.
            $lastExit = $null
            $variable = $ExecutionContext.SessionState.PSVariable.Get('global:LASTEXITCODE')
            if ($variable) { $lastExit = $variable.Value }

            # Nothing has run before the first prompt: the text that loaded this script becomes
            # a history entry of its own, and that is not a command of the user's.
            $ran = ($null -ne $st.HistoryId) -and ($id -ne $st.HistoryId)
            if ($st.Running -or (-not $hooked -and $ran)) {
                # No history entry means nothing was executed (a syntax error): the command
                # ends without an exit code, because none was produced.
                $code = ''
                if ($ran) {
                    $native = $lastExit -is [int] -and $lastExit -ne 0
                    if ($Ok) {
                        $code = '0'
                    } elseif ($native -and -not [object]::ReferenceEquals($lastExit, $st.ExitBefore)) {
                        # A native program ran in this command line and failed.
                        $code = [string]$lastExit
                    } else {
                        # A cmdlet or the pipeline failed: there is no exit code, only $?.
                        # $LASTEXITCODE still holds the code of some earlier program.
                        $code = '1'
                    }
                }
                $open = '133;D;aid=' + $PID
                if ($code) { $open = '133;D;' + $code + ';aid=' + $PID }
                & $st.Mark ('E;' + $code) $open
            }
            $st.Running = $false
            $st.HistoryId = $id
            $st.ExitBefore = $lastExit

            $location = $ExecutionContext.SessionState.Path.CurrentLocation
            if ($location.Provider.Name -eq 'FileSystem') {
                $path = $location.ProviderPath
                if ($st.Verified) {
                    $encoded = & $st.Encode $path
                    if (-not $encoded.EndsWith(';t')) { & $st.Mark ('W;' + $encoded) '' }
                } elseif ($st.Windows) {
                    & $st.Mark '' ('9;9;' + $path)
                } else {
                    $parts = foreach ($part in $path.Split('/')) { [Uri]::EscapeDataString($part) }
                    & $st.Mark '' ('7;file://' + [Environment]::MachineName + ($parts -join '/'))
                }
            }
            & $st.Mark 'P' ('133;A;aid=' + $PID)
        }

        $global:__ConsoleShell = $s
        & $s.Utf8
        & $s.Hook

        # Spec 5.5 item 4: Clear-Host (and cls, its alias) is a clear at the prompt. PowerShell
        # clears through the console API. A pseudoconsole turns that into a clear sequence only
        # for a client whose image is pwsh.exe or powershell.exe; PowerShell 7 started through
        # another image (a .NET tool runs as dotnet.exe) reaches the terminal as a repaint of
        # blank rows, which no terminal can tell from output. So after whatever Clear-Host was
        # defined before (PowerShell's own, or the user's from a profile, which keeps running)
        # the wrapper writes what a terminal recognises as a clear: cursor home, ED 2, ED 3.
        $clear = Get-Item -LiteralPath function:Clear-Host -ErrorAction Ignore
        if ($clear) { $s.ClearHost = $clear.ScriptBlock }
        function global:Clear-Host {
            $st = $global:__ConsoleShell
            if ($st.ClearHost) { & $st.ClearHost @args }
            $e = [string][char]27
            [Console]::Write($e + '[H' + $e + '[2J' + $e + '[3J')
        }

        function global:prompt {
            $ok = $?
            $st = $global:__ConsoleShell
            try { & $st.Before $ok } catch { }
            $text = $null
            try {
                if ($st.Prompt) {
                    # The original prompt may look at $?: make it see the user's value.
                    if (-not $ok) { Write-Error -Message 'failed' -ErrorAction Ignore }
                    $text = @(& $st.Prompt)[0]
                }
            } catch { }
            if ([string]::IsNullOrEmpty([string]$text)) { $text = 'PS>' }
            $mark = ''
            try { $mark = [string](& $st.Text 'I' ('133;B;aid=' + $PID)) } catch { }
            [string]$text + $mark
        }
    } catch { }
}
