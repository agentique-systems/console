# Console shell integration for fish 3.1 and later (spec 5.4, ADR-008).
# Written for Console. Licence: MIT OR Apache-2.0.
#
# Local sessions: Console adds a directory to XDG_DATA_DIRS so that fish reads this file as a
# vendor configuration snippet, with the session nonce in CONSOLE_NONCE; markers then go out on
# the verified channel (OSC 7711). Without a nonce (the file sits in ~/.config/fish/conf.d on a
# remote host) they go out on the open channel (OSC 133 with aid, OSC 7).
#
# fish 4 and later prints OSC 133 prompt marks by itself (feature flag mark-prompt). A session
# must not report on both channels, so Console starts fish with --features no-mark-prompt and
# this file reports every boundary on the verified channel. On a remote host the native marks
# stay on and this file adds nothing to them; it prints its own only where fish has none.
# Everything it defines starts with __console_.

# Console's launch variables leave the environment first, in every kind of fish process.
set -l __console_n ''
if set -q CONSOLE_NONCE
    set __console_n $CONSOLE_NONCE
    set -e CONSOLE_NONCE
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

if status is-interactive
    if not string match -qr '^[0-9a-f]+$' -- $__console_n
        set __console_n ''
    end

    if not set -q __console_loaded
        set -g __console_loaded 1
        set -g __console_nonce ''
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
        set -g __console_nonce $__console_n
        # Hello: integration is active. "partial" when command lines cannot be encoded.
        if test $__console_base64 -eq 1
            __console_mark "H;fish;$fish_pid;__CONSOLE_INTEGRATION_VERSION__;full"
        else
            __console_mark "H;fish;$fish_pid;__CONSOLE_INTEGRATION_VERSION__;partial"
        end
    end
end
