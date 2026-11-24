# Console's Prompt-level integration for fish (spec 4.2, 4.4, ADR-102). Written for Console.
# Licence: MIT OR Apache-2.0.
#
# fish runs at Prompt level: its Full-level kernel (kernel.fish) cannot keep the kernel
# channel from every program fish starts (command substitutions and the handlers fish calls
# itself get its inherited descriptors, K.md), so it is not adopted. Console types each run
# into fish's line reader (one bracketed paste, then Enter) and finds the run's boundaries from
# markers that fish's prompt writes into the terminal. They are Console-private OSC 7711
# sequences with no per-run token, so the boundaries they make are unverified (spec 4.9). Each
# carries NONCE, a random value made here for the session and kept in a global variable that
# is never exported: a program fish starts cannot know it, and a marker without it (printed by
# a program, or found in a file) is no boundary for Console:
#
#   A;STATUS;DISCARDED;NONCE  first in the prompt: the line before ended with STATUS
#                             ($status), and DISCARDED bytes of terminal input nobody read were
#                             dropped (spec 4.4 item 4), so that they never join the next run
#   B;NONCE                   last in the prompt: what follows is the echo of typed text
#   C;NONCE                   at fish_preexec, once fish has accepted a line: it executes
#                             from here
#
# and the directory as OSC 7 right after A. Console starts fish with its own directory first on
# XDG_DATA_DIRS, so that fish loads this file from vendor_conf.d before the user's
# configuration; the original XDG_DATA_DIRS is put back here.
#
# The prompt fish draws is the user's fish_prompt (from config.fish, the autoloaded
# functions/fish_prompt.fish, fish's default, or one a run defined) between the markers: at
# Prompt level Console drops what is drawn between A and B (its own editor shows no prompt of
# fish's), and a session that fell back to Raw level shows the prompt as fish draws it. After
# the prompt fish moves its cursor back over the row (a carriage return), which Console takes
# for no text. The user's prompt is called first, so that it sees the status of the line
# before. The right prompt and the mode prompt are emptied: fish draws them after B, where
# Console takes what the terminal shows for the echo of typed text. Everything defined here
# starts with __ck_.

status is-interactive; or exit 0

if set -q CONSOLE_KERNEL_XDG_DATA_DIRS
    set -gx XDG_DATA_DIRS $CONSOLE_KERNEL_XDG_DATA_DIRS
    set -e CONSOLE_KERNEL_XDG_DATA_DIRS
else
    set -e XDG_DATA_DIRS
end

# 128 bits from the system's random source; global, never exported.
set -g __ck_nonce (command od -An -N16 -tx1 /dev/urandom 2>/dev/null | string join '' | string replace -ra '[^0-9a-f]' '')
set -g __ck_status 0
set -g __ck_a
set -g __ck_wrapped

# Keeps the status of each command line for the next prompt marker.
function __ck_postexec --on-event fish_postexec
    set -g __ck_status $status
end

# The execute marker: fish has accepted the typed line and runs it from here.
function __ck_preexec --on-event fish_preexec
    printf '\e]7711;C;%s\e\\' $__ck_nonce
end

# Before each prompt (fish fires the event before it draws anything): drops terminal input
# nobody read, makes the prompt marker with the directory, and wraps the prompt again.
function __ck_prompt_event --on-event fish_prompt
    # fish's read has no timeout; GNU dd reads what the terminal holds without waiting (where
    # it is missing, nothing is dropped, and nothing is counted).
    set -l discarded 0
    if command dd --version >/dev/null 2>&1
        set discarded (command dd bs=65536 count=1 iflag=nonblock </dev/tty 2>/dev/null | command wc -c | string trim)
    end
    # OSC 7: file://, no host, the path percent-encoded segment by segment.
    set -l dir (string join / -- (string escape --style=url -- (string split / -- $PWD)))
    set -g __ck_a (printf '\e]7711;A;%s;%s;%s\e\\' $__ck_status $discarded $__ck_nonce; printf '\e]7;file://%s\e\\' $dir)
    __ck_wrap_prompt
end

# Keeps the user's prompt (when it changed since it was last wrapped) and makes the prompt the
# user's between the markers. Called at every prompt event: a run may define a prompt of its
# own (a theme's init does), which is then wrapped at the next prompt.
function __ck_wrap_prompt
    if functions -q fish_prompt
        set -l src (functions fish_prompt | string collect)
        if test "$src" != "$__ck_wrapped"
            functions -e __ck_user_fish_prompt
            functions -c fish_prompt __ck_user_fish_prompt
        end
    end
    if not functions -q __ck_user_fish_prompt
        function __ck_user_fish_prompt
        end
    end
    function fish_prompt
        # First, while $status and $pipestatus are still those of the line before.
        set -l shown (__ck_user_fish_prompt | string collect --no-trim-newlines)
        printf '%s' $__ck_a "$shown"
        printf '\e]7711;B;%s\e\\' $__ck_nonce
    end
    set -g __ck_wrapped (functions fish_prompt | string collect)
    function fish_right_prompt
    end
    function fish_mode_prompt
    end
end
