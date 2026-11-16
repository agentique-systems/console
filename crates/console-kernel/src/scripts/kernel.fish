# Console kernel for fish 3.1 and later (spec 4.3, 4.4).
# Written for Console. Licence: MIT OR Apache-2.0.
#
# Console starts fish with its own directory first on XDG_DATA_DIRS, so that fish loads this
# file from vendor_conf.d, before the user's configuration; the original XDG_DATA_DIRS is put
# back here. The loop drives fish's own reader: before each prompt the fish_prompt event
# waits for the next Run on the channel, puts its text on the command line and executes it,
# so fish runs it exactly as a typed line. fish_preexec writes the start marker and
# fish_postexec the end marker with $status. From the first prompt on, the prompt functions
# print nothing (the user's prompt is kept for render-prompt).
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
set -g __ck_pending

function __ck_send
    printf '%s\n' $argv[1] >$__ck_out
end

function __ck_enc
    printf '=%s' (string escape --style=url -- $argv[1])
end

function __ck_dec
    string unescape --style=url -- (string sub -s 2 -- $argv[1])
end

function __ck_prompt --on-event fish_prompt
    set -l s $status
    if test -n "$__ck_pending"
        # A run fish accepted but never started (Ctrl-C between the two, or a line fish would
        # not run): its start marker now, then its end, with the status fish left.
        set -g __ck_pending
        printf '\e]7711;S;%s;%s;0\e\\' $__ck_run_id $__ck_run_token
        printf '\e]7711;E;%s;%s;%s\e\\' $__ck_run_id $__ck_run_token $s
        __ck_send "finished $__ck_run_id $s "(__ck_enc $PWD)
    end
    if test -z "$__ck_said_hello"
        set -g __ck_said_hello 1
        # The fish_prompt event comes before fish draws its first prompt. The user's prompt
        # (from config.fish, or autoloaded from functions/fish_prompt.fish or fish's default:
        # `functions -q` loads it) is kept for render-prompt; the prompt stays empty between
        # runs. This file defines no prompt of its own earlier: that would stop the autoload.
        functions -q fish_prompt; and functions -c fish_prompt __ck_user_fish_prompt 2>/dev/null
        function fish_prompt
        end
        function fish_right_prompt
        end
        function fish_mode_prompt
        end
        __ck_send "hello k0 fish "(__ck_enc $version)" full complete,add-history,render-prompt $fish_pid"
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
                set -l text (__ck_dec $f[4] | string collect)
                commandline -r -- $text
                # Empty text runs nothing and fires no event; incomplete text (an open block or
                # quote) would make fish wait for more lines. Both end here: status 0 or 1.
                set -l own
                if string match -qr '^\s*$' -- "$text"
                    set own 0
                else
                    commandline --is-valid
                    if test $status -eq 2
                        set own 1
                    end
                end
                if test -n "$own"
                    commandline -r ''
                    printf '\e]7711;S;%s;%s;0\e\\' $__ck_run_id $__ck_run_token
                    test "$own" = 1; and echo 'fish: incomplete input'
                    printf '\e]7711;E;%s;%s;%s\e\\' $__ck_run_id $__ck_run_token $own
                    __ck_send "finished $__ck_run_id $own "(__ck_enc $PWD)
                    __ck_send "ready "(__ck_enc $PWD)
                    continue
                end
                set -g __ck_pending 1
                commandline -f execute
                return
            case complete
                set -l before (__ck_dec $f[3] | string collect)
                set -l token (commandline -t -- $before 2>/dev/null; or string replace -r '.*\s' '' -- $before)
                set -l reply "completions $f[2] "(__ck_enc "$token")
                for item in (complete -C -- $before)
                    set reply "$reply "(__ck_enc (string split -m 1 \t -- $item)[1])
                end
                __ck_send $reply
            case add-history
                builtin history append -- (__ck_dec $f[2] | string collect) 2>/dev/null
            case is-complete
                __ck_send "completeness $f[2] unknown"
            case render-prompt
                set -l text
                functions -q __ck_user_fish_prompt; and set text (__ck_user_fish_prompt | string collect)
                __ck_send "prompt $f[2] "(__ck_enc "$text")
        end
    end
    exit 0
end

function __ck_preexec --on-event fish_preexec
    test -n "$__ck_pending"; or return 0
    set -g __ck_pending
    set -g __ck_running 1
    printf '\e]7711;S;%s;%s;0\e\\' $__ck_run_id $__ck_run_token
end

function __ck_postexec --on-event fish_postexec
    set -l s $status
    test -n "$__ck_running"; or return 0
    # The end marker first, the state last.
    printf '\e]7711;E;%s;%s;%s\e\\' $__ck_run_id $__ck_run_token $s
    __ck_send "finished $__ck_run_id $s "(__ck_enc $PWD)
    set -g __ck_running
end
