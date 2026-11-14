# Console shell integration for fish 3.1 and later (spec 5.4, ADR-008).
# Written for Console. Licence: MIT OR Apache-2.0.
#
# Local sessions: Console adds a directory to XDG_DATA_DIRS so that fish reads this file as a
# vendor configuration snippet, with a one-time bootstrap token in CONSOLE_BOOTSTRAP_TOKEN. The
# snippet makes the session nonce here, inside the shell, announces it once in a hello that
# the token authenticates, and from then on reports on the verified channel (OSC 7711) with
# that nonce (ADR-008 Amendment B). As a file in ~/.config/fish/conf.d (a remote host, a manual
# install) it never looks at the token and reports on the open channel (OSC 133 with aid,
# OSC 7). The lines between the two marks "injected only" exist in the vendor snippet and not
# in the file for conf.d.
#
# fish 4 and later prints OSC 133 prompt marks by itself (feature flag mark-prompt). A session
# must not report on both channels, so Console starts fish with --features no-mark-prompt and
# this file reports every boundary on the verified channel. On a remote host the native marks
# stay on and this file adds nothing to them; it prints its own only where fish has none.
# Everything it defines starts with __console_.

# >>> injected only
# The bootstrap token and Console's other launch variables leave the environment first, in
# every kind of fish process. What ran before this file (snippets that fish reads earlier and
# the programs they started) had the token in its environment. That is why it is good for one
# hello and nothing else.
set -l __console_token ''
if set -q CONSOLE_BOOTSTRAP_TOKEN
    set __console_token $CONSOLE_BOOTSTRAP_TOKEN
    set -e CONSOLE_BOOTSTRAP_TOKEN
end
# A switch for tests: "none" stands for a system without a cryptographic random source.
set -l __console_source ''
if set -q CONSOLE_REKEY_SOURCE
    set __console_source $CONSOLE_REKEY_SOURCE
    set -e CONSOLE_REKEY_SOURCE
end
if set -q CONSOLE_FISH_INJECT
    # Put XDG_DATA_DIRS back to what it was before Console added its directory.
    if set -q CONSOLE_FISH_XDG_DATA_DIRS
        set -gx XDG_DATA_DIRS $CONSOLE_FISH_XDG_DATA_DIRS
    else
        set -e XDG_DATA_DIRS
    end
    set -e CONSOLE_FISH_XDG_DATA_DIRS
    set -e CONSOLE_FISH_INJECT
end
# <<< injected only

# The session nonce is a variable of this shell and never an environment variable. One of
# that name that is exported came from a parent process and is dropped, so a nested shell
# cannot speak with an inherited nonce.
if set -qx __console_nonce
    set -e __console_nonce
end

if status is-interactive
    set -l __console_n ''

    # >>> injected only
    # Rekey at hello, before any hook is installed. The nonce is 128 bits from /dev/urandom:
    # fish has no cryptographic generator of its own (its random builtin is not one) and
    # cannot read binary data by itself, and the clock and process ids are never used.
    if string match -qr '^[0-9a-f]{32}$' -- $__console_token
        set -l __console_hex ''
        if test "$__console_source" != none; and test -r /dev/urandom
            # od from its usual places first, then from PATH: PATH is whatever the snippets
            # that ran earlier left behind.
            set -l __console_od ''
            set -l __console_candidate ''
            for __console_candidate in /usr/bin/od /bin/od
                if test -x $__console_candidate
                    set __console_od $__console_candidate
                    break
                end
            end
            if test -z "$__console_od"; and command -q od
                set __console_od (command -s od)
            end
            if test -n "$__console_od"
                # One bounded read of sixteen bytes.
                set __console_hex ($__console_od -An -tx1 -N16 /dev/urandom 2>/dev/null | string replace -ra '[^0-9a-f]' '' | string join '')
            end
        end
        # 32 hex digits, not all of them zero, and not the token.
        if string match -qr '^[0-9a-f]{32}$' -- $__console_hex; and string match -qr '[1-9a-f]' -- $__console_hex; and test "$__console_hex" != "$__console_token"
            # "partial" when command lines cannot be encoded.
            set -l __console_l partial
            if command -q base64; and command -q tr
                set __console_l full
            end
            printf '\e]7711;%s;H;fish;%s;__CONSOLE_INTEGRATION_VERSION__;%s;n=%s\e\\' $__console_token $fish_pid $__console_l $__console_hex
            set __console_n $__console_hex
        else
            # No cryptographic source, so no nonce. The token is spent all the same, on a
            # hello without a nonce: Console then trusts nothing on this channel, and nobody
            # who inherited the token can use it. The session goes on reporting on the open
            # channel.
            printf '\e]7711;%s;H;fish;%s;__CONSOLE_INTEGRATION_VERSION__;none\e\\' $__console_token $fish_pid
        end
    end
    # <<< injected only

    if not set -q __console_loaded
        set -g __console_loaded 1
        if not set -q __console_nonce
            set -g __console_nonce ''
        end
        set -g __console_running ''
        # Whether fish prints prompt marks itself. An older fish does not know the feature.
        set -g __console_native 0
        if status test-feature mark-prompt 2>/dev/null
            set __console_native 1
        end
        set -g __console_base64 0
        if command -q base64; and command -q tr
            set __console_base64 1
        end

        # Prints one marker. First argument: verified-channel arguments (verb and what follows
        # it); second: body of the open-channel OSC, empty when there is no counterpart.
        function __console_mark
            if test -n "$__console_nonce"
                printf '\e]7711;%s;%s\e\\' $__console_nonce $argv[1]
            else if test -n "$argv[2]"
                printf '\e]%s\e\\' $argv[2]
            end
        end

        # Prints the unpadded base64url form of at most 750 characters (at most 3000 bytes) of
        # the argument, followed by ";t" when characters were dropped.
        function __console_encode
            set -l text $argv[1]
            set -l cut ''
            if test (string length -- $text | string collect) -gt 750 2>/dev/null
                set text (string sub -l 750 -- $text | string collect)
                set cut ';t'
            end
            printf '%s%s' (printf '%s' $text | command base64 | command tr -d '=\n' | command tr '+/' '-_') $cut
        end

        function __console_preexec --on-event fish_preexec
            set -g __console_running 1
            if test -z "$__console_nonce"
                if test $__console_native -eq 0
                    __console_mark '' "133;C;aid=$fish_pid"
                end
            else if test $__console_base64 -eq 1
                __console_mark "X;"(__console_encode $argv[1])
            else
                __console_mark X
            end
        end

        function __console_postexec --on-event fish_postexec
            set -l ret $status
            if test -n "$__console_running"
                set -g __console_running ''
                if test -n "$__console_nonce"
                    __console_mark "E;$ret"
                else if test $__console_native -eq 0
                    __console_mark '' "133;D;$ret;aid=$fish_pid"
                end
            end
        end

        function __console_prompt --on-event fish_prompt
            if test -n "$__console_nonce"
                if test $__console_base64 -eq 1
                    set -l dir (__console_encode $PWD)
                    if not string match -q '*;t' -- $dir
                        __console_mark "W;$dir"
                    end
                end
                __console_mark P
            else if test $__console_native -eq 0
                __console_mark '' "7;file://$hostname"(string escape --style=url -- $PWD)
                __console_mark '' "133;A;aid=$fish_pid"
            end
        end
    end

    if test -n "$__console_n"
        # Not exported, like every variable set here without -x.
        set -g __console_nonce $__console_n
    end
end
