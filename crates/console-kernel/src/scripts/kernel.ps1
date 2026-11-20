# Console kernel for PowerShell 7 and Windows PowerShell 5.1 (spec 4.3, 4.4).
# Written for Console. Licence: MIT OR Apache-2.0.
#
# Console starts PowerShell with -NoExit -Command and this text. PowerShell loads the profiles
# first, as it always does, and then runs the text. The text opens the kernel channel (two
# inherited anonymous pipe handles whose numbers CONSOLE_KERNEL_CHANNEL names), takes the
# variable out of the environment, reads the init message, and replaces the read step of
# PowerShell's own input loop: that loop calls the function PSConsoleHostReadLine for every
# command line, and the one defined here returns the text of the next Run from the channel
# instead of reading the terminal. PowerShell executes that text exactly as a typed line
# (global scope, engine history, $? and $LASTEXITCODE, Ctrl-C ends that line only) and then
# calls prompt, which returns the end marker as the prompt text: the console host writes it
# right after the run's output, and the shell's own prompt is never drawn.
#
# Text the input loop would not run at once is never handed to it: empty text, and text the
# parser finds incomplete (an open block or string), which would put the console host into its
# continuation mode and append the next run to it. The kernel ends such a run itself: the parse
# error as its output, exit status 1.
#
# The loop protects itself: prompt and PSConsoleHostReadLine are closures over the kernel's
# state, and each puts the other (and the state variable) back if a run removed or replaced it.
# Cmdlets are called by their module-qualified names, so that a user's function or alias of
# the same name is not called.
#
# History: the input loop adds every run to PowerShell's own history (Get-History). PSReadLine,
# when it is loaded, keeps the history file that other terminals read (spec 3.3). It builds its
# history only inside its own ReadLine, which the kernel replaces, and until that has run once
# its AddToHistory fails. So the kernel adds each run through AddToHistory once that works, and
# otherwise appends it to PSReadLine's history file as PSReadLine would: its file format, its
# file lock (a named mutex), and its settings (save style, the handler that keeps sensitive
# lines in memory only, no duplicates). The append is only for the PSReadLine versions whose
# lock name and format the contract tests compare with PSReadLine's own (2.0, 2.4); with
# another version the line stays in the session history. A session from which the user removed
# PSReadLine is left without it.
#
# When the channel ends (the host gave up waiting for the kernel and the session runs at
# another level, spec 4.2), the kernel gives the terminal back to PowerShell: its own read step
# (PSReadLine's, if it was loaded) and the user's prompt, marked for Prompt level (below).
#
# Prompt level (spec 4.2): when the kernel cannot run (no channel: a Prompt-level launch; a
# language mode that forbids it; a channel that cannot be opened or that ended), the user's
# prompt is wrapped in Console's prompt markers instead, and PowerShell reads the terminal
# itself; Console types each run into it. The prompt text is made first (a slow prompt is
# before the markers); then the prompt marker A with the status of the line before (as for an
# end marker), the directory as OSC 9;9, the prompt text, and the input marker B. Each carries
# the session's nonce, a random value kept in the global state (no program PowerShell starts
# sees it): a marker without it is no boundary for Console. Terminal input nobody read is
# dropped before A and counted in it (spec 4.4 item 4), except after the kernel let go of a
# channel that ended: the host had given up on the kernel, and the session may run at Raw
# level, where what the user typed ahead is meant for the shell. A run that replaces the
# prompt function ends the marking. The state is the global variable __ConsolePrompt.
#
# Rules for this file (checked by tests): ASCII only, no double-quote character, comments only
# on lines of their own (they are removed before the text goes on the command line), and none
# of the words PowerShell's script-block logging reports as suspicious. Lines after a comment
# line `# [windows]` or `# [posix]` go only into that platform's text, up to the next `# [...]`
# line; `# [all]` ends such a section. It
# defines one global variable (__ConsoleKernel, or __ConsolePrompt at Prompt level) and two
# global functions (prompt and PSConsoleHostReadLine; only prompt at Prompt level). It never
# changes the execution policy, reads no file, and does not load profiles. If anything is
# missing it marks the prompt and returns, and PowerShell goes on as an ordinary interactive
# shell: Console then runs the session at Prompt level, or Raw (spec 4.2).
& {
    $names = [string]$env:CONSOLE_KERNEL_CHANNEL
    $env:CONSOLE_KERNEL_CHANNEL = $null

    # Prompt level (see the top): wraps the prompt function of the moment in the markers;
    # Drain says whether the prompt drops type-ahead.
    $toPrompt = {
        param([bool]$Drain)
        try {
            $variable = $ExecutionContext.SessionState.PSVariable.Get('global:LASTEXITCODE')
            $before = $null
            if ($variable) { $before = $variable.Value }
            $nonce = [guid]::NewGuid().ToString('N')
            $global:__ConsolePrompt = @{ UserPrompt = $function:prompt; ExitBefore = $before; Nonce = $nonce; Drain = $Drain }
            Microsoft.PowerShell.Management\Set-Item -Path function:global:prompt -Value {
                $ok = $?
                $st = $global:__ConsolePrompt
                $esc = [string][char]27
                $code = '0'
                $variable = $ExecutionContext.SessionState.PSVariable.Get('global:LASTEXITCODE')
                $lastExit = $null
                if ($variable) { $lastExit = $variable.Value }
                if (-not $ok) {
                    $code = '1'
                    # A changed reference means that a native program ran in the line (as for
                    # the end marker).
                    if ($lastExit -is [int] -and $lastExit -ne 0 -and -not [object]::ReferenceEquals($lastExit, $st.ExitBefore)) {
                        $code = [string]$lastExit
                    }
                }
                $st.ExitBefore = $lastExit
                $dir = ''
                try { $dir = $ExecutionContext.SessionState.Path.CurrentFileSystemLocation.ProviderPath } catch { }
                $text = ''
                try { if ($st.UserPrompt) { $text = (@(& $st.UserPrompt) | ForEach-Object { [string]$_ }) -join '' } } catch { }
                if (-not $text) { $text = 'PS ' + $dir + '> ' }
                $discarded = 0
                if ($st.Drain) {
                    try {
                        while ([Console]::KeyAvailable) {
                            $key = [Console]::ReadKey($true)
                            if ($key.KeyChar -ne [char]0 -and $key.KeyChar -ne [char]3) { $discarded += [System.Text.Encoding]::UTF8.GetByteCount([string]$key.KeyChar) }
                        }
                    } catch { }
                }
                $utf8 = [System.Text.UTF8Encoding]::new($false)
                try {
                    [Console]::InputEncoding = $utf8
                    [Console]::OutputEncoding = $utf8
                } catch { }
                [Console]::Write($esc + ']7711;A;' + $code + ';' + $discarded + ';' + $st.Nonce + $esc + '\' + $esc + ']9;9;' + $dir + $esc + '\')
                $text + $esc + ']7711;B;' + $st.Nonce + $esc + '\'
            }
        } catch { }
    }
    if ([string]$ExecutionContext.SessionState.LanguageMode -ne 'FullLanguage') { & $toPrompt $true; return }
    if ($names -notmatch '^[0-9]+,[0-9]+$') { & $toPrompt $true; return }
    $parts = $names.Split(',')
    $utf8 = [System.Text.UTF8Encoding]::new($false)
    try {
        # [posix]
        # POSIX: the inherited descriptors are not close-on-exec, so every program PowerShell
        # starts would inherit them (there is no rebind on POSIX). .NET opens files
        # close-on-exec: the pipes are opened again through /dev/fd, and the inherited
        # descriptors are closed by disposing streams over them. (Programs a profile started
        # still hold them: K.md.)
        $in = [System.IO.FileStream]::new('/dev/fd/' + $parts[0], [System.IO.FileMode]::Open, [System.IO.FileAccess]::Read, [System.IO.FileShare]::ReadWrite, 1)
        $out = [System.IO.FileStream]::new('/dev/fd/' + $parts[1], [System.IO.FileMode]::Open, [System.IO.FileAccess]::Write, [System.IO.FileShare]::ReadWrite, 1)
        [System.IO.Pipes.AnonymousPipeClientStream]::new([System.IO.Pipes.PipeDirection]::In, $parts[0]).Dispose()
        [System.IO.Pipes.AnonymousPipeClientStream]::new([System.IO.Pipes.PipeDirection]::Out, $parts[1]).Dispose()
        # [windows]
        $in = [System.IO.Pipes.AnonymousPipeClientStream]::new([System.IO.Pipes.PipeDirection]::In, $parts[0])
        $out = [System.IO.Pipes.AnonymousPipeClientStream]::new([System.IO.Pipes.PipeDirection]::Out, $parts[1])
        # [all]
    } catch { & $toPrompt $true; return }
    $reader = [System.IO.StreamReader]::new($in, $utf8)
    $writer = [System.IO.StreamWriter]::new($out, $utf8)
    $writer.AutoFlush = $true
    $writer.NewLine = [string][char]10
    $init = $null
    try { $init = $reader.ReadLine() } catch { }
    if ($init -cnotmatch '^init [0-9a-f]{32}$') {
        try { $reader.Dispose() } catch { }
        try { $writer.Dispose() } catch { }
        & $toPrompt $true
        return
    }

    $shell = 'powershell'
    if ($PSVersionTable.PSVersion.Major -ge 6) { $shell = 'pwsh' }
    $k = @{
        Reader      = $reader
        Writer      = $writer
        Pending     = $null
        Esc         = [string][char]27
        Utf8        = $utf8
        HelloToken  = $init.Substring(5)
        Hello       = $false
        Run         = $null
        Shell       = $shell
        Version     = $PSVersionTable.PSVersion.ToString()
        UserPrompt  = $function:prompt
        UserRead    = $function:PSConsoleHostReadLine
        OurPrompt   = $null
        OurReadLine = $null
        MaxLine     = 1048576
        LastSaved   = $null
        ToPrompt    = $toPrompt
        EndedAt     = $null
        SettleMs    = 100
    }

    # Spec 5.8 item 4: the console's input and output code pages are UTF-8. The page belongs to
    # the console, only a process attached to it can set it, and a program that switches it
    # leaves it switched, so this runs now and again before every run. Setting the encodings
    # also tells .NET, through which PowerShell reads and writes.
    $k.Utf8Pages = {
        $st = $global:__ConsoleKernel
        try {
            [Console]::InputEncoding = $st.Utf8
            [Console]::OutputEncoding = $st.Utf8
        } catch { }
    }

    # One line to the host. A channel the host has closed takes nothing; the read that follows
    # finds its end.
    $k.Send = {
        param([string]$Line)
        try { $global:__ConsoleKernel.Writer.WriteLine($Line) } catch { }
    }

    # The name of PSReadLine's lock of the history file at Path: a mutex named after the
    # FNV-1a hash of the path (lower case on Windows), each character hashed as its low byte,
    # then its high byte (GetHistorySaveFileMutexName of PSReadLine 2.0 and 2.4, the versions
    # the contract tests compare it with).
    $k.HistoryMutexName = {
        param([string]$Path)
        $key = $Path
        if ([System.IO.Path]::DirectorySeparatorChar -eq [char]92) { $key = $Path.ToLower() }
        $prime = [uint64]16777619
        $span = [uint64]4294967296
        $hash = [uint64]2166136261
        foreach ($c in $key.ToCharArray()) {
            $hash = (($hash -bxor [uint64]([int]$c -band 255)) * $prime) % $span
            $hash = (($hash -bxor [uint64]([int]$c -shr 8)) * $prime) % $span
        }
        'PSReadLineHistoryFile_' + [string]$hash
    }

    # Adds a line to PSReadLine's history (see History at the top), if the session has
    # PSReadLine loaded; a module the user removed is never loaded again.
    $k.ReadLineHistory = {
        param([string]$Text)
        $st = $global:__ConsoleKernel
        $module = @(Microsoft.PowerShell.Core\Get-Module -Name PSReadLine)
        if ($module.Count -eq 0) { return }
        $lf = [string][char]10
        $line = $Text.Replace([string][char]13 + $lf, $lf)
        try {
            [void][Microsoft.PowerShell.PSConsoleReadLine]::GetHistoryItems()
            [Microsoft.PowerShell.PSConsoleReadLine]::AddToHistory($line)
            return
        } catch { }
        # Only versions whose lock and file format were checked against PSReadLine itself;
        # otherwise the line stays in the session history.
        $v = $module[0].Version
        if (-not ($v.Major -eq 2 -and (@(0, 4) -contains $v.Minor))) { return }
        try {
            $o = [Microsoft.PowerShell.PSConsoleReadLine]::GetOptions()
            if ([string]$o.HistorySaveStyle -cne 'SaveIncrementally') { return }
            if ([string]::IsNullOrWhiteSpace($line)) { return }
            if ($o.HistoryNoDuplicates -and $line -ceq $st.LastSaved) { return }
            $option = 'MemoryAndFile'
            if ($o.AddToHistoryHandler) {
                $answer = $o.AddToHistoryHandler.Invoke($line)
                if ($answer -is [bool]) {
                    if (-not $answer) { $option = 'SkipAdding' }
                } else {
                    $option = [string]$answer
                }
            }
            if ($option -cne 'MemoryAndFile') { return }
            $path = [string]$o.HistorySavePath
            # PSReadLine's own lock; while another process holds it, the line is skipped.
            $mutex = [System.Threading.Mutex]::new($false, (& $st.HistoryMutexName $path))
            try {
                $owned = $false
                try { $owned = $mutex.WaitOne(100) } catch [System.Threading.AbandonedMutexException] { $owned = $true }
                if ($owned) {
                    try {
                        $dir = [System.IO.Path]::GetDirectoryName($path)
                        if ($dir) { [void][System.IO.Directory]::CreateDirectory($dir) }
                        $entry = $line.Replace($lf, [string][char]96 + $lf) + [System.Environment]::NewLine
                        [System.IO.File]::AppendAllText($path, $entry)
                        $st.LastSaved = $line
                    } finally { $mutex.ReleaseMutex() }
                }
            } finally { $mutex.Dispose() }
        } catch { }
    }

    # Gives the terminal back to PowerShell when the channel has ended, with the user's prompt
    # marked for Prompt level (see the top).
    $k.Release = {
        $st = $global:__ConsoleKernel
        try { [Console]::TreatControlCAsInput = $false } catch { }
        if ($st.UserRead) {
            Microsoft.PowerShell.Management\Set-Item -Path function:global:PSConsoleHostReadLine -Value $st.UserRead
        } else {
            Microsoft.PowerShell.Management\Remove-Item -Path function:global:PSConsoleHostReadLine
        }
        Microsoft.PowerShell.Management\Set-Item -Path function:global:prompt -Value $st.UserPrompt
        try { $st.Reader.Dispose() } catch { }
        try { $st.Writer.Dispose() } catch { }
        Microsoft.PowerShell.Management\Remove-Item -Path variable:global:__ConsoleKernel
        & $st.ToPrompt $false
    }

    # A text field: '=' and the percent-encoded text, in pieces (Windows PowerShell's
    # EscapeDataString refuses long strings); a piece never ends between two surrogates.
    $k.Enc = {
        param([string]$Text)
        $sb = [System.Text.StringBuilder]::new('=')
        $i = 0
        while ($i -lt $Text.Length) {
            $n = [Math]::Min(8192, $Text.Length - $i)
            if ($n -lt $Text.Length - $i -and [char]::IsHighSurrogate($Text[$i + $n - 1])) { $n-- }
            [void]$sb.Append([Uri]::EscapeDataString($Text.Substring($i, $n)))
            $i += $n
        }
        $sb.ToString()
    }

    # The text of a text field, decoded in pieces; a piece never ends inside an escape or
    # between the escaped bytes of one character (the host escapes every byte that is not
    # ASCII, and every percent sign).
    $k.Dec = {
        param([string]$Field)
        $s = $Field.Substring(1)
        if ($s.Length -le 30000) { return [Uri]::UnescapeDataString($s) }
        $sb = [System.Text.StringBuilder]::new()
        $i = 0
        while ($i -lt $s.Length) {
            $end = [Math]::Min($s.Length, $i + 30000)
            while ($end -lt $s.Length -and $end -gt $i) {
                $inEscape = ($s[$end - 1] -eq '%') -or ($end - $i -ge 2 -and $s[$end - 2] -eq '%')
                $continuation = ($s[$end] -eq '%') -and ($end + 1 -lt $s.Length) -and ('89ABab'.IndexOf($s[$end + 1]) -ge 0)
                if (-not $inEscape -and -not $continuation) { break }
                $end--
            }
            [void]$sb.Append([Uri]::UnescapeDataString($s.Substring($i, $end - $i)))
            $i = $end
        }
        $sb.ToString()
    }

    $k.Cwd = {
        $ExecutionContext.SessionState.Path.CurrentFileSystemLocation.ProviderPath
    }

    # The next line from the host, or null when the channel has ended. The read stays pending
    # across a stopped call (Ctrl-C), so that no message is lost.
    $k.Next = {
        $st = $global:__ConsoleKernel
        if ($null -eq $st.Pending) { $st.Pending = $st.Reader.ReadLineAsync() }
        try {
            while (-not $st.Pending.Wait(250)) { }
        } catch {
            $st.Pending = $null
            return $null
        }
        $task = $st.Pending
        $st.Pending = $null
        $task.Result
    }

    # Ends the run in progress, if any, and returns the marker to write: the end marker, the
    # hello marker the first time, else a marker that is no boundary (the console host
    # replaces an empty prompt with its own text, so the prompt is never empty). The marker is
    # built first and the run forgotten last, so that a call stopped half-way (Ctrl-C) leaves
    # the run to the next caller, which ends it with the same status, once.
    $k.Finish = {
        param($Ok, $Code)
        $st = $global:__ConsoleKernel
        $run = $st.Run
        if ($run) {
            if ($null -eq $run.Code) {
                $status = ''
                if ($null -ne $Code) {
                    $status = [string]$Code
                } elseif ($null -ne $Ok) {
                    $status = '0'
                    if (-not $Ok) {
                        $status = '1'
                        $variable = $ExecutionContext.SessionState.PSVariable.Get('global:LASTEXITCODE')
                        $lastExit = $null
                        if ($variable) { $lastExit = $variable.Value }
                        # PowerShell stores a new object each time a native program exits, so a
                        # changed reference means that a native program ran in this line.
                        if ($lastExit -is [int] -and $lastExit -ne 0 -and -not [object]::ReferenceEquals($lastExit, $run.ExitBefore)) {
                            $status = [string]$lastExit
                        }
                    }
                }
                $run.Code = $status
            }
            $marker = $st.Esc + ']7711;E;' + $run.Id + ';' + $run.Token + ';' + $run.Code + $st.Esc + '\'
            if (-not $run.Reported) {
                $run.Reported = $true
                $exit = '-'
                if ($run.Code) { $exit = $run.Code }
                & $st.Send ('finished ' + $run.Id + ' ' + $exit + ' ' + (& $st.Enc (& $st.Cwd)))
            }
            $st.Run = $null
            return $marker
        }
        if (-not $st.Hello) {
            $st.Hello = $true
            & $st.Send ('hello k0 ' + $st.Shell + ' ' + (& $st.Enc $st.Version) + ' full complete,is-complete,add-history,render-prompt ' + $PID)
            return ($st.Esc + ']7711;H;' + $st.HelloToken + $st.Esc + '\')
        }
        return ($st.Esc + ']7711;I' + $st.Esc + '\')
    }

    # The first parse error that says the text is incomplete, or null.
    $k.Incomplete = {
        param([string]$Text)
        $tokens = $null
        $errors = $null
        [void][System.Management.Automation.Language.Parser]::ParseInput($Text, [ref]$tokens, [ref]$errors)
        foreach ($e in $errors) { if ($e.IncompleteInput) { return $e } }
        return $null
    }

    # Answers the requests that come while the kernel is idle. Returns the text of a Run.
    $k.Serve = {
        $st = $global:__ConsoleKernel
        & $st.Send ('ready ' + (& $st.Enc (& $st.Cwd)))
        while ($true) {
            $line = & $st.Next
            if ($null -eq $line) { return $null }
            # The host never sends a longer line (k0); a longer one is not a message.
            if ($line.Length -gt $st.MaxLine) { continue }
            $f = $line.Split(' ')
            if ($f[0] -ceq 'run' -and $f.Count -ge 4 -and $f[1] -cmatch '^[0-9a-f-]{36}$' -and $f[2] -cmatch '^[0-9a-f]{32}$') {
                $text = & $st.Dec $f[3]
                # Spec 4.4 item 4: terminal input nobody read since the last run is discarded,
                # and counted (as the UTF-8 length of the characters the console delivers). A
                # Ctrl-C there is an interrupt that reached the idle kernel as a key (the host's
                # way out of a completion, or the user's), not typed text: it is not counted.
                $discarded = 0
                try {
                    while ([Console]::KeyAvailable) {
                        $key = [Console]::ReadKey($true)
                        if ($key.KeyChar -ne [char]0 -and $key.KeyChar -ne [char]3) { $discarded += $st.Utf8.GetByteCount([string]$key.KeyChar) }
                    }
                } catch { }
                try { [Console]::TreatControlCAsInput = $false } catch { }
                # A run may have switched the console code page and left it so (chcp).
                & $st.Utf8Pages
                $variable = $ExecutionContext.SessionState.PSVariable.Get('global:LASTEXITCODE')
                $before = $null
                if ($variable) { $before = $variable.Value }
                $st.Run = @{ Id = $f[1]; Token = $f[2]; ExitBefore = $before; Code = $null; Reported = $false }
                [Console]::Write($st.Esc + ']7711;S;' + $f[1] + ';' + $f[2] + ';' + $discarded + $st.Esc + '\')
                # Empty text runs nothing; incomplete text would put the console host into its
                # continuation mode. Both end here, and the loop goes on.
                $selfCode = $null
                if ([string]::IsNullOrWhiteSpace($text)) {
                    $selfCode = 0
                } else {
                    $problem = $null
                    try { $problem = & $st.Incomplete $text } catch { }
                    if ($problem) {
                        [Console]::WriteLine('ParserError: ' + $problem.Message)
                        $selfCode = 1
                    }
                }
                if ($null -eq $selfCode) {
                    & $st.ReadLineHistory $text
                    return $text
                }
                [Console]::Write([string](& $st.Finish $null $selfCode))
                try { [Console]::TreatControlCAsInput = $true } catch { }
                & $st.Send ('ready ' + (& $st.Enc (& $st.Cwd)))
            } elseif ($f[0] -ceq 'rebind' -and $f.Count -ge 3 -and $f[1] -cmatch '^[0-9]+$' -and $f[2] -cmatch '^[0-9]+$') {
                # The host has placed the ends of two new pipes into this process, not
                # inheritable. Move to them, say so on the new channel, and close the inherited
                # handles: the old streams own them, so disposing them closes them. From now on
                # no program this shell starts can inherit the channel.
                try {
                    $newIn = [System.IO.Pipes.AnonymousPipeClientStream]::new([System.IO.Pipes.PipeDirection]::In, $f[1])
                    $newOut = [System.IO.Pipes.AnonymousPipeClientStream]::new([System.IO.Pipes.PipeDirection]::Out, $f[2])
                } catch { continue }
                $oldReader = $st.Reader
                $oldWriter = $st.Writer
                $st.Reader = [System.IO.StreamReader]::new($newIn, $st.Utf8)
                $st.Writer = [System.IO.StreamWriter]::new($newOut, $st.Utf8)
                $st.Writer.AutoFlush = $true
                $st.Writer.NewLine = [string][char]10
                & $st.Send 'rebound'
                $oldReader.Dispose()
                $oldWriter.Dispose()
            } elseif ($f[0] -ceq 'complete' -and $f.Count -ge 4) {
                $reply = 'completions ' + $f[1] + ' ='
                try {
                    $before = & $st.Dec $f[2]
                    $all = $before + (& $st.Dec $f[3])
                    $result = TabExpansion2 -inputScript $all -cursorColumn $before.Length
                    $start = [Math]::Max(0, [Math]::Min($result.ReplacementIndex, $before.Length))
                    $reply = 'completions ' + $f[1] + ' ' + (& $st.Enc $before.Substring($start))
                    foreach ($match in $result.CompletionMatches) { $reply += ' ' + (& $st.Enc $match.CompletionText) }
                } catch { }
                & $st.Send $reply
            } elseif ($f[0] -ceq 'is-complete' -and $f.Count -ge 3) {
                $state = 'unknown'
                try {
                    $text = & $st.Dec $f[2]
                    $tokens = $null
                    $errors = $null
                    [void][System.Management.Automation.Language.Parser]::ParseInput($text, [ref]$tokens, [ref]$errors)
                    if ($errors.Count -eq 0) {
                        $state = 'complete'
                    } elseif (& $st.Incomplete $text) {
                        $state = 'incomplete'
                    } else {
                        $state = 'invalid'
                    }
                } catch { }
                & $st.Send ('completeness ' + $f[1] + ' ' + $state)
            } elseif ($f[0] -ceq 'add-history' -and $f.Count -ge 2) {
                $text = & $st.Dec $f[1]
                try {
                    $now = [DateTime]::Now
                    Microsoft.PowerShell.Core\Add-History -InputObject ([pscustomobject]@{ CommandLine = $text; ExecutionStatus = 'Completed'; StartExecutionTime = $now; EndExecutionTime = $now })
                } catch { }
                & $st.ReadLineHistory $text
            } elseif ($f[0] -ceq 'render-prompt' -and $f.Count -ge 2) {
                $text = ''
                try {
                    if ($st.UserPrompt) { $text = [string](@(& $st.UserPrompt)[0]) }
                } catch { }
                & $st.Send ('prompt ' + $f[1] + ' ' + (& $st.Enc $text))
            }
        }
    }

    $global:__ConsoleKernel = $k
    & $k.Utf8Pages

    # The end of a run, as the prompt text. Puts the kernel's state and its read step back if a
    # run removed or replaced them (a module that defines PSConsoleHostReadLine, a reset).
    $k.OurPrompt = {
        $ok = $?
        # Ctrl-C is a key again from here. A run that failed may have been stopped by a Ctrl-C,
        # whose signal can still be on its way (see the read step).
        try { [Console]::TreatControlCAsInput = $true } catch { }
        $k.EndedAt = $null
        if (-not $ok) { $k.EndedAt = [DateTime]::UtcNow }
        $global:__ConsoleKernel = $k
        if ([string]$function:PSConsoleHostReadLine -cne [string]$k.OurReadLine) {
            Microsoft.PowerShell.Management\Set-Item -Path function:global:PSConsoleHostReadLine -Value $k.OurReadLine
        }
        [string](& $k.Finish $ok $null)
    }.GetNewClosure()

    # The read step. Ends a run that no prompt of the kernel's ended (a run replaced the
    # prompt, or Ctrl-C stopped it), and takes the prompt back.
    $k.OurReadLine = {
        $global:__ConsoleKernel = $k
        if ($k.Run) {
            try { [Console]::TreatControlCAsInput = $true } catch { }
            $k.EndedAt = [DateTime]::UtcNow
            [Console]::Write([string](& $k.Finish $null $null))
        }
        # A Ctrl-C that the console host made a signal just before the run ended can reach
        # PowerShell's break handler later, and that stops whatever pipeline runs then: the next
        # run would end at once with no output. So after a run that failed or that a stop ended
        # (no prompt of the kernel's ended it), the kernel says ready only a moment after the
        # end; a late stop lands in this wait, where it only starts the read step again. After
        # a run that succeeded it says ready at once.
        if ($k.EndedAt) {
            while (([DateTime]::UtcNow - $k.EndedAt).TotalMilliseconds -lt $k.SettleMs) {
                [System.Threading.Thread]::Sleep(5)
            }
        }
        if ([string]$function:prompt -cne [string]$k.OurPrompt) {
            $k.UserPrompt = $function:prompt
            Microsoft.PowerShell.Management\Set-Item -Path function:global:prompt -Value $k.OurPrompt
        }
        # As at a PSReadLine prompt: Ctrl-C is a key, not a signal, while the kernel is idle.
        try { [Console]::TreatControlCAsInput = $true } catch { }
        $text = & $k.Serve
        # The channel has ended: PowerShell reads the terminal itself from now on (an empty
        # line runs nothing; then the user's prompt and PowerShell's own read step follow).
        if ($null -eq $text) {
            & $k.Release
            return ''
        }
        $text
    }.GetNewClosure()

    Microsoft.PowerShell.Management\Set-Item -Path function:global:prompt -Value $k.OurPrompt
    Microsoft.PowerShell.Management\Set-Item -Path function:global:PSConsoleHostReadLine -Value $k.OurReadLine
}
