# Console kernel for fish 3.3 and later (spec 4.3, 4.4).
# Written for Console. Licence: MIT OR Apache-2.0.
#
# Console starts fish with its own directory first on XDG_DATA_DIRS, so that fish loads this
# file from vendor_conf.d, before the user's configuration; the original XDG_DATA_DIRS is put
# back here. The loop drives fish's own reader: before each prompt the fish_prompt event
# ends the run that ran, waits for the next Run on the channel, puts its text on the command
# line and executes it, so fish runs it exactly as a typed line. fish_preexec writes the start
# marker; fish_postexec keeps $status for the end marker, which the next fish_prompt event
# writes. The prompt functions print nothing (the user's prompt is kept for render-prompt).
# Everything defined here starts with __ck_.

status is-interactive; or exit 0

set -l __ck_channel $CONSOLE_KERNEL_CHANNEL
set -e CONSOLE_KERNEL_CHANNEL
if set -q CONSOLE_KERNEL_XDG_DATA_DIRS
    set -gx XDG_DATA_DIRS $CONSOLE_KERNEL_XDG_DATA_DIRS
    set -e CONSOLE_KERNEL_XDG_DATA_DIRS
else
    set -e XDG_DATA_DIRS
end

string match -qr '^[0-9]+,[0-9]+$' -- "$__ck_channel"; or exit 0
set -l __ck_parts (string split , -- $__ck_channel)
set -g __ck_in /dev/fd/$__ck_parts[1]
set -g __ck_out /dev/fd/$__ck_parts[2]
read -l __ck_line <$__ck_in; or exit 0
string match -qr '^init [0-9a-f]{32}$' -- "$__ck_line"; or exit 0
set -g __ck_hello_token (string sub -s 6 -- $__ck_line)
set -g __ck_running
set -g __ck_said_hello
set -g __ck_last_status 0
set -g __ck_discarded 0
set -g __ck_quiet_src

function __ck_send
    printf '%s\n' $argv[1] >$__ck_out
end

function __ck_enc
    printf '=%s' (string escape --style=url -- $argv[1])
end

function __ck_dec
    string unescape --style=url -- (string sub -s 2 -- $argv[1])
end

# Keeps the user's prompt for render-prompt and an empty one in its place. Called at every
# prompt event, before fish draws anything: the first time the user's prompt comes from
# config.fish, or is autoloaded from functions/fish_prompt.fish or fish's default (`functions
# -q` loads it; this file defines no prompt of its own earlier, which would stop the autoload);
# later a run may have defined its own (starship's init does).
function __ck_quiet_prompt
    if functions -q fish_prompt
        set -l src (functions fish_prompt | string collect)
        if test "$src" != "$__ck_quiet_src"
            functions -e __ck_user_fish_prompt
            functions -c fish_prompt __ck_user_fish_prompt
        end
    end
    function fish_prompt
    end
    set -g __ck_quiet_src (functions fish_prompt | string collect)
    function fish_right_prompt
    end
    function fish_mode_prompt
    end
end

# The kernel loop's read step, before each prompt: ends the run that ran (here, after every
# fish_postexec handler, so that their output belongs to the run), says hello the first time,
# then serves the host until a Run comes, puts its text on the command line and executes it.
function __ck_prompt --on-event fish_prompt
    set -l s $status
    # Ctrl-C while the kernel waits and works here must not cancel this handler (fish would
    # then read the terminal): a handler that observes SIGINT keeps fish from cancelling. It
    # is removed before the run.
    function __ck_sigint --on-signal SIGINT
    end
    if test -n "$__ck_running"
        # A run that fish never started (Ctrl-C before it, or a line fish would not run) ends
        # with the status fish left; one that ran, with the status fish_postexec kept. One
        # whose hand-over never happened (no answer from the terminal) gets its start marker
        # now.
        if test "$__ck_running" = a
            printf '\e]7711;S;%s;%s;%s\e\\' $__ck_run_id $__ck_run_token $__ck_discarded
        end
        test "$__ck_running" = 2; or set -g __ck_last_status $s
        # The end marker first, the state last.
        printf '\e]7711;E;%s;%s;%s\e\\' $__ck_run_id $__ck_run_token $__ck_last_status
        __ck_send "finished $__ck_run_id $__ck_last_status "(__ck_enc $PWD)
        set -g __ck_running
        set -e __ck_text
    end
    __ck_quiet_prompt
    if test -z "$__ck_said_hello"
        set -g __ck_said_hello 1
        # fish 3 has no way to add an entry to its history without running it.
        set -l caps complete,render-prompt
        string match -qr '^[4-9]' -- $version; and set caps complete,add-history,render-prompt
        __ck_send "hello k0 fish "(__ck_enc $version)" full $caps $fish_pid"
        printf '\e]7711;H;%s\e\\' $__ck_hello_token
    end
    __ck_send "ready "(__ck_enc $PWD)
    # Lines are bounded: the host never sends more than 1 MiB (k0).
    while read -l --nchars 1048577 line <$__ck_in
        set -l f (string split ' ' -- $line)
        switch $f[1]
            case run
                string match -qr '^[0-9a-f-]{36}$' -- "$f[2]"; or continue
                string match -qr '^[0-9a-f]{32}$' -- "$f[3]"; or continue
                set -g __ck_run_id $f[2]
                set -g __ck_run_token $f[3]
                set -l text (__ck_dec $f[4] | string collect --allow-empty)
                # Empty text runs nothing and fires no event; incomplete text (an open block or
                # quote) would make fish wait for more lines. Both end here: status 0 or 1.
                set -l own
                if string match -qr '^\s*$' -- "$text"
                    set own 0
                else
                    commandline -r -- $text
                    commandline --is-valid
                    if test $status -eq 2
                        set own 1
                        commandline -r ''
                    end
                end
                if test -n "$own"
                    printf '\e]7711;S;%s;%s;0\e\\' $__ck_run_id $__ck_run_token
                    test "$own" = 1; and echo 'fish: incomplete input'
                    printf '\e]7711;E;%s;%s;%s\e\\' $__ck_run_id $__ck_run_token $own
                    __ck_send "finished $__ck_run_id $own "(__ck_enc $PWD)
                    __ck_send "ready "(__ck_enc $PWD)
                    continue
                end
                # fish takes a change of the command line made by `commandline` in an event
                # handler only for checks like the one above: it applies such changes to its
                # line reader only around key bindings. So the text is handed over through one:
                # the kernel asks the terminal for its status (CSI 5 n, a standard query every
                # terminal answers); the fixed answer (CSI 0 n) arrives as input, and its
                # binding (__ck_inject) puts the text on the command line and executes it.
                commandline -r ''
                # Type-ahead (spec 4.4 item 4) must go first: fish would read it before the
                # answer, and run a typed line. fish's read has no timeout; GNU dd reads what
                # the terminal holds without waiting (where it is missing, nothing is dropped).
                set -g __ck_discarded 0
                if command dd --version >/dev/null 2>&1
                    set -g __ck_discarded (command dd bs=65536 count=1 iflag=nonblock </dev/tty 2>/dev/null | command wc -c | string trim)
                end
                set -g __ck_text $text
                # Accepted; __ck_inject writes the start marker once fish has read the answer,
                # so that the host forwards no live input before it.
                set -g __ck_running a
                __ck_bind
                functions -e __ck_sigint
                printf '\e[5n'
                return
            case complete
                set -l before (__ck_dec $f[3] | string collect --allow-empty)
                set -l token (string replace -r '^.*\s' '' -- $before | string collect --allow-empty)
                set -l reply "completions $f[2] "(__ck_enc "$token")
                for item in (complete -C -- $before)
                    set reply "$reply "(__ck_enc (string split -m 1 \t -- $item)[1])
                end
                __ck_send $reply
            case add-history
                # Only announced from fish 4 on (see hello).
                builtin history append -- (__ck_dec $f[2] | string collect --allow-empty) 2>/dev/null
            case is-complete
                __ck_send "completeness $f[2] unknown"
            case render-prompt
                set -l text
                functions -q __ck_user_fish_prompt; and set text (__ck_user_fish_prompt | string collect --allow-empty)
                __ck_send "prompt $f[2] "(__ck_enc "$text")
        end
    end
    exit 0
end

# The binding for the terminal's status answer: the waiting Run's text becomes the command
# line, which fish then executes as a typed line. An answer with no Run waiting does nothing.
# The run starts here for the host: fish draws the command line before it runs it, so that
# display belongs to the run; fish_preexec writes the output marker after it (k0, as for zsh).
function __ck_inject
    set -q __ck_text; or return 0
    set -g __ck_running 1
    printf '\e]7711;S;%s;%s;%s\e\\' $__ck_run_id $__ck_run_token $__ck_discarded
    commandline -r -- $__ck_text
    set -e __ck_text
    commandline -f execute
end

# Binds the status answer in every mode, before each Run (a run may switch to vi key bindings,
# which replaces the bindings).
function __ck_bind
    for mode in default insert visual replace replace_one
        bind -M $mode \e\[0n __ck_inject
    end
end

# The run's own output starts here, after fish's display of the command line (k0 output
# marker).
function __ck_preexec --on-event fish_preexec
    test "$__ck_running" = 1; or return 0
    set -g __ck_running 2
    printf '\e]7711;O;%s;%s\e\\' $__ck_run_id $__ck_run_token
end

# Only keeps the status: the run ends at the next prompt event (see __ck_prompt).
function __ck_postexec --on-event fish_postexec
    set -g __ck_last_status $status
end
