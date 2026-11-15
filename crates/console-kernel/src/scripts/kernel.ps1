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
# History: the input loop adds every run to PowerShell's own history (Get-History). PSReadLine's
# history (its file, which other terminals read) is not updated: PSReadLine builds its history
# only inside its own ReadLine, which never runs here, and its AddToHistory then fails.
#
# Rules for this file (checked by tests): ASCII only, no double-quote character, comments only
# on lines of their own (they are removed before the text goes on the command line). It
# defines one global variable (__ConsoleKernel) and two global functions (prompt and
# PSConsoleHostReadLine). It never changes the execution policy, reads no file, and does not
# load profiles. If anything is missing it returns, and PowerShell goes on as an ordinary
# interactive shell: Console then runs the session at another level (spec 4.2).
& {
    $names = [string]$env:CONSOLE_KERNEL_CHANNEL
    $env:CONSOLE_KERNEL_CHANNEL = $null
    if ([string]$ExecutionContext.SessionState.LanguageMode -ne 'FullLanguage') { return }
    if ($names -notmatch '^[0-9]+,[0-9]+$') { return }
    $parts = $names.Split(',')
    $utf8 = [System.Text.UTF8Encoding]::new($false)
    try {
        $in = [System.IO.Pipes.AnonymousPipeClientStream]::new([System.IO.Pipes.PipeDirection]::In, $parts[0])
        $out = [System.IO.Pipes.AnonymousPipeClientStream]::new([System.IO.Pipes.PipeDirection]::Out, $parts[1])
    } catch { return }
    $reader = [System.IO.StreamReader]::new($in, $utf8)
    $writer = [System.IO.StreamWriter]::new($out, $utf8)
    $writer.AutoFlush = $true
    $writer.NewLine = [string][char]10
    $init = $reader.ReadLine()
    if ($init -cnotmatch '^init [0-9a-f]{32}$') { return }

    $shell = 'powershell'
    if ($PSVersionTable.PSVersion.Major -ge 6) { $shell = 'pwsh' }
    $k = @{
        Reader     = $reader
        Writer     = $writer
        Pending    = $null
        Esc        = [string][char]27
        Utf8       = $utf8
        HelloToken = $init.Substring(5)
        Hello      = $false
        Run        = $null
        Marked     = $false
        Shell      = $shell
        Version    = $PSVersionTable.PSVersion.ToString()
        UserPrompt = $function:prompt
        OurPrompt  = $null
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

    # One line to the host.
    $k.Send = {
        param([string]$Line)
        $global:__ConsoleKernel.Writer.WriteLine($Line)
    }

    # A text field: '=' and the percent-encoded text.
    $k.Enc = {
        param([string]$Text)
        '=' + [Uri]::EscapeDataString($Text)
    }

    # The text of a text field.
    $k.Dec = {
        param([string]$Field)
        [Uri]::UnescapeDataString($Field.Substring(1))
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
    # replaces an empty prompt with its own text, so the prompt is never empty).
    $k.Finish = {
        param($Ok)
        $st = $global:__ConsoleKernel
        $run = $st.Run
        if ($run) {
            $st.Run = $null
            $code = ''
            if ($null -ne $Ok) {
                $code = '0'
                if (-not $Ok) {
                    $code = '1'
                    $variable = $ExecutionContext.SessionState.PSVariable.Get('global:LASTEXITCODE')
                    $lastExit = $null
                    if ($variable) { $lastExit = $variable.Value }
                    # PowerShell stores a new object each time a native program exits, so a
                    # changed reference means that a native program ran in this line.
                    if ($lastExit -is [int] -and $lastExit -ne 0 -and -not [object]::ReferenceEquals($lastExit, $run.ExitBefore)) {
                        $code = [string]$lastExit
                    }
                }
            }
            $exit = '-'
            if ($code) { $exit = $code }
            & $st.Send ('finished ' + $run.Id + ' ' + $exit + ' ' + (& $st.Enc (& $st.Cwd)))
            return ($st.Esc + ']7711;E;' + $run.Id + ';' + $run.Token + ';' + $code + $st.Esc + '\')
        }
        if (-not $st.Hello) {
            $st.Hello = $true
            & $st.Send ('hello k0 ' + $st.Shell + ' ' + (& $st.Enc $st.Version) + ' full complete,is-complete,add-history,render-prompt ' + $PID)
            return ($st.Esc + ']7711;H;' + $st.HelloToken + $st.Esc + '\')
        }
        return ($st.Esc + ']7711;I' + $st.Esc + '\')
    }

    # Answers the requests that come while the kernel is idle. Returns the text of a Run.
    $k.Serve = {
        $st = $global:__ConsoleKernel
        & $st.Send ('ready ' + (& $st.Enc (& $st.Cwd)))
        while ($true) {
            $line = & $st.Next
            if ($null -eq $line) { return $null }
            $f = $line.Split(' ')
            if ($f[0] -ceq 'run' -and $f.Count -ge 4 -and $f[1] -cmatch '^[0-9a-f-]{36}$' -and $f[2] -cmatch '^[0-9a-f]{32}$') {
                $text = & $st.Dec $f[3]
                # Spec 4.4 item 4: terminal input nobody read since the last run is discarded,
                # and counted (as the UTF-8 length of the characters the console delivers).
                $discarded = 0
                try {
                    while ([Console]::KeyAvailable) {
                        $key = [Console]::ReadKey($true)
                        if ($key.KeyChar -ne [char]0) { $discarded += $st.Utf8.GetByteCount([string]$key.KeyChar) }
                    }
                } catch { }
                try { [Console]::TreatControlCAsInput = $false } catch { }
                # A run may have switched the console code page and left it so (chcp).
                & $st.Utf8Pages
                $variable = $ExecutionContext.SessionState.PSVariable.Get('global:LASTEXITCODE')
                $before = $null
                if ($variable) { $before = $variable.Value }
                $st.Run = @{ Id = $f[1]; Token = $f[2]; ExitBefore = $before }
                [Console]::Write($st.Esc + ']7711;S;' + $f[1] + ';' + $f[2] + ';' + $discarded + $st.Esc + '\')
                return $text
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
                    $tokens = $null
                    $errors = $null
                    [void][System.Management.Automation.Language.Parser]::ParseInput((& $st.Dec $f[2]), [ref]$tokens, [ref]$errors)
                    if ($errors.Count -eq 0) {
                        $state = 'complete'
                    } elseif (@($errors | Where-Object { $_.IncompleteInput }).Count -gt 0) {
                        $state = 'incomplete'
                    } else {
                        $state = 'invalid'
                    }
                } catch { }
                & $st.Send ('completeness ' + $f[1] + ' ' + $state)
            } elseif ($f[0] -ceq 'add-history' -and $f.Count -ge 2) {
                $text = & $st.Dec $f[1]
                try {
                    $now = Get-Date
                    Add-History -InputObject ([pscustomobject]@{ CommandLine = $text; ExecutionStatus = 'Completed'; StartExecutionTime = $now; EndExecutionTime = $now })
                } catch { }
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

    function global:prompt {
        $ok = $?
        $st = $global:__ConsoleKernel
        $st.Marked = $true
        [string](& $st.Finish $ok)
    }

    function global:PSConsoleHostReadLine {
        $st = $global:__ConsoleKernel
        if (-not $st.Marked) {
            # A command replaced the prompt function: its text has been written already; the
            # run ends here, without an exit status, and the kernel's prompt comes back.
            [Console]::Write([string](& $st.Finish $null))
        }
        $st.Marked = $false
        if ([string]$function:prompt -cne [string]$st.OurPrompt) {
            $st.UserPrompt = $function:prompt
            Set-Item -Path function:global:prompt -Value $st.OurPrompt
        }
        # As at a PSReadLine prompt: Ctrl-C is a key, not a signal, while the kernel is idle.
        try { [Console]::TreatControlCAsInput = $true } catch { }
        $text = & $st.Serve
        # The channel has ended: the host is gone.
        if ($null -eq $text) { return 'exit' }
        $text
    }

    $k.OurPrompt = $function:prompt
}
