# Console kernel for fish 3.1 and later (spec 4.3, 4.4).
# Written for Console. Licence: MIT OR Apache-2.0.
#
# Console starts fish with its own directory first on XDG_DATA_DIRS, so that fish loads this
# file from vendor_conf.d, before the user's configuration; the original XDG_DATA_DIRS is put
# back here. The loop drives fish's own reader: before each prompt the fish_prompt event
# waits for the next Run on the channel, puts its text on the command line and executes it,
# so fish runs it exactly as a typed line. fish_preexec writes the start marker and
# fish_postexec the end marker with $status. The prompt functions print nothing.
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

function fish_prompt
end

function fish_right_prompt
end

function fish_mode_prompt
end

function __ck_prompt --on-event fish_prompt
    if test -z "$__ck_said_hello"
        set -g __ck_said_hello 1
        __ck_send "hello k0 fish "(__ck_enc $version)" full complete,add-history $fish_pid"
        printf '\e]7711;H;%s\e\\' $__ck_hello_token
    end
    __ck_send "ready "(__ck_enc $PWD)
    while read -l line <$__ck_in
        set -l f (string split ' ' -- $line)
        switch $f[1]
            case run
                string match -qr '^[0-9a-f-]{36}$' -- "$f[2]"; or continue
                string match -qr '^[0-9a-f]{32}$' -- "$f[3]"; or continue
                set -g __ck_run_id $f[2]
                set -g __ck_run_token $f[3]
                set -g __ck_pending 1
                commandline -r -- (__ck_dec $f[4] | string collect)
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
                __ck_send "prompt $f[2] ="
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
    set -g __ck_running
    printf '\e]7711;E;%s;%s;%s\e\\' $__ck_run_id $__ck_run_token $s
    __ck_send "finished $__ck_run_id $s "(__ck_enc $PWD)
end
