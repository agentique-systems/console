# Console shell integration for PowerShell 7+ and Windows PowerShell 5.1 (spec 5.4, ADR-008).
# Written for Console. Licence: MIT OR Apache-2.0.
#
# Local sessions: Console passes this text inline (-NoExit -Command) and the session nonce in
# CONSOLE_NONCE; markers then go out on the verified channel (OSC 7711). Without a nonce (the
# file is dot-sourced from a profile on a remote host) they go out on the open channel
# (OSC 133 with aid, plus OSC 9;9 on Windows or OSC 7 elsewhere).
#
# Rules for this file (checked by tests): no double-quote character, no here-string, and
# comments only on lines of their own, because the text travels as one command-line argument
# with the comment lines removed. It must parse on Windows PowerShell 5.1.
#
# It defines one global variable (__ConsoleShell) and wraps two functions: prompt, and
# PSConsoleHostReadLine when PSReadLine is loaded. It never changes the execution policy, never
# reads or writes a file, and never loads the profile (PowerShell has already done that).
& {
    # The nonce must not reach child processes, whatever happens next.
    $nonce = $env:CONSOLE_NONCE
    $env:CONSOLE_NONCE = $null
    if ($nonce -notmatch '^[0-9a-f]{32}$') { $nonce = '' }

    # Constrained or restricted language mode: stay out of the way (no hello, no markers).
    if ([string]$ExecutionContext.SessionState.LanguageMode -ne 'FullLanguage') { return }

    try {
        if (Test-Path -LiteralPath variable:global:__ConsoleShell) {
            # Loaded before, for example from a profile that carries the manual install.
            # A nonce upgrades the session to the verified channel.
            $s = $global:__ConsoleShell
            if ($nonce) {
                $s.Text = & $s.NewText $nonce
                $s.Verified = $true
                & $s.Utf8
                & $s.Hello
            }
            return
        }

        $s = @{
            Version    = '__CONSOLE_INTEGRATION_VERSION__'
            Verified   = [bool]$nonce
            Shell      = 'powershell'
            Windows    = $true
            Prompt     = $function:prompt
            ReadLine   = $null
            Running    = $false
            HistoryId  = $null
            ExitBefore = $null
        }
        if ($PSVersionTable.PSVersion.Major -ge 6) {
            $s.Shell = 'pwsh'
            $s.Windows = [bool]$IsWindows
        }

        # Builds the scriptblock that gives the text of one marker: the verified form when the
        # session has a nonce, else the open form (which may be empty: some verbs have no
        # open-channel counterpart). The nonce lives only inside that closure. It is in no
        # variable and in no table, so that listing variables can never print it.
        $s.NewText = {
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
        $s.Text = & $s.NewText $nonce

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
        # output. Only for sessions Console started (a nonce is present).
        $s.Utf8 = {
            $st = $global:__ConsoleShell
            if ($st.Verified -and $st.Windows) {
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
        }

        # Hello: integration is active. The last argument says whether command lines are
        # reported (full) or only prompts, exit codes and the directory (partial).
        $s.Hello = {
            $st = $global:__ConsoleShell
            $level = 'partial'
            if ($st.ReadLine) { $level = 'full' }
            & $st.Mark ('H;' + $st.Shell + ';' + $PID + ';' + $st.Version + ';' + $level) ''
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
            if ($st.Running -or (-not $st.ReadLine -and $ran)) {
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

        & $s.Hello
    } catch { }
}
