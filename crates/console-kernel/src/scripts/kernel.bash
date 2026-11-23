# Console kernel for bash 4.4 and later (spec 4.3, 4.4).
# Written for Console. Licence: MIT OR Apache-2.0.
#
# Console starts bash as `bash --rcfile <this file> -i`. bash reads this file instead of
# ~/.bashrc; it opens the kernel channel, loads the user's own startup files the way bash
# would, and installs the kernel loop.
#
# The loop runs as PROMPT_COMMAND, which bash executes at the top level (not in a function)
# before it would draw each prompt. It never returns while the channel is open: it waits for
# the next Run and evaluates its text right there, so the text runs in the global scope with
# the shell's normal parsing, exactly as a typed line would. Ctrl-C during the user's code makes
# bash abandon the command and go back to its read loop, which runs PROMPT_COMMAND again: the
# loop is re-entered and ends the interrupted run first. Between runs SIGINT is ignored (see
# Traps). While the channel is open, readline is never used and PS1 is never drawn. When the
# channel ends (the host gave up on the kernel and runs the session at Raw level, spec 4.2),
# the loop puts the user's PROMPT_COMMAND, traps, and descriptors back and ends: from then on
# the shell is an ordinary interactive bash (__ck_release).
#
# The channel lives on descriptors 62 (from the host) and 63 (to the host). They are closed
# (`62<&- 63>&-`; bash saves them aside with close-on-exec and restores them afterwards) for
# every call into the user's code: the startup files, every run (a group, so that the user's
# DEBUG trap, set only during runs, sees them closed too), PROMPT_COMMAND entries, completion
# functions, and prompt expansion. So no program the shell starts inherits them. Startup files
# bash reads before this one (a system bashrc such as /etc/bash.bashrc, when bash was built to
# read one) run with the inherited descriptors open. Everything defined here starts with __ck_.
#
# Text that does not parse (an unfinished `if`, an open quote) is a syntax error for `eval`,
# which ends the run with status 2: bash never waits for a continuation line here.
#
# Two bash rules this file depends on: only a command named `exec` keeps its redirections
# (`builtin exec` does not), and `builtin local x=$y` splits $y into words (plain `local`
# would not), so every such assignment is quoted.

# Aliases are expanded when a function is defined: off while this file defines functions.
if \builtin shopt -q expand_aliases; then __ck_aliases=1; else __ck_aliases=; fi
\builtin shopt -u expand_aliases

__ck_channel=${CONSOLE_KERNEL_CHANNEL-}
__ck_login=${CONSOLE_KERNEL_LOGIN-}
\builtin unset CONSOLE_KERNEL_CHANNEL CONSOLE_KERNEL_LOGIN

__ck_hello_token=
if [[ $__ck_channel =~ ^([0-9]+),([0-9]+)$ ]]; then
  __ck_from=${BASH_REMATCH[1]} __ck_to=${BASH_REMATCH[2]}
  # Through two fresh descriptors: the inherited numbers may themselves be 62 or 63. The
  # command is `exec` itself, not `builtin exec`: only then do its redirections stay.
  if \exec {__ck_a}<&"$__ck_from" {__ck_b}>&"$__ck_to"; then
    \exec {__ck_from}<&- {__ck_to}>&-
    \exec 62<&"$__ck_a" 63>&"$__ck_b"
    \exec {__ck_a}<&- {__ck_b}>&-
    if IFS= \builtin read -r -u 62 __ck_line && [[ $__ck_line =~ ^init\ ([0-9a-f]{32})$ ]]; then
      __ck_hello_token=${BASH_REMATCH[1]}
    fi
  fi
fi
\builtin unset __ck_channel __ck_from __ck_to __ck_a __ck_b __ck_line

# Loads the user's startup files as bash would for this kind of shell, with the channel closed.
__ck_startup() {
  if [[ -n $__ck_login ]]; then
    if [[ -r /etc/profile ]]; then \builtin source /etc/profile; fi
    if [[ -r ~/.bash_profile ]]; then
      \builtin source ~/.bash_profile
    elif [[ -r ~/.bash_login ]]; then
      \builtin source ~/.bash_login
    elif [[ -r ~/.profile ]]; then
      \builtin source ~/.profile
    fi
  elif [[ -r ~/.bashrc ]]; then
    \builtin source ~/.bashrc
  fi
}

if [[ -z $__ck_hello_token ]]; then
  # No channel: an ordinary interactive bash. Console runs the session at another level.
  \exec 62<&- 63>&- 2>/dev/null
  \builtin unset __ck_hello_token
  if [[ -n $__ck_aliases ]]; then \builtin shopt -s expand_aliases; fi
  \builtin unset __ck_aliases
  __ck_startup
  \builtin unset -f __ck_startup
  \builtin return 0
fi

# One line to the host. A channel the host has closed takes nothing (SIGPIPE is ignored in the
# kernel's code); the read that follows finds its end.
__ck_send() {
  builtin printf '%s\n' "$1" >&63 2>/dev/null
}

# Sets __ck_e to $1 as a text field: '=' and $1 with the bytes percent-encoded that the
# channel's framing needs encoded (other bytes, also ones that are not UTF-8, go as they are;
# the host decodes bytes).
__ck_enc() {
  builtin local s="$1"
  s=${s//[%]/%25}
  s=${s// /%20}
  s=${s//$'\n'/%0A}
  s=${s//$'\r'/%0D}
  s=${s//$'\t'/%09}
  __ck_e="=$s"
}

# Sets __ck_d to the text of the text field $1. The host encodes every byte outside the
# unreserved set, so the field has no backslash of its own: each %XX becomes \xHH for printf.
__ck_dec() {
  builtin local s="${1#=}" x='\x'
  builtin printf -v __ck_d '%b' "${s//[%]/"$x"}"
}

# Returns its argument: sets $? without a fork.
__ck_status() {
  builtin return "$1"
}

# Spec 4.4 item 4: reads and drops the terminal input nobody read, and counts its bytes.
__ck_discard() {
  builtin local LC_ALL=C junk status
  __ck_discarded=0
  while :; do
    junk=
    IFS= builtin read -r -s -N 4096 -t 0.001 junk 2>/dev/null
    status=$?
    __ck_discarded=$(( __ck_discarded + ${#junk} ))
    (( status == 0 )) || builtin break
  done
}

# PROMPT_COMMAND is the loop first, then the user's entries. bash never reaches the entries
# (the loop does not return; it runs them itself, at the top level, see the loop), but user
# code sees them and may change them, as typed commands and prompt frameworks do
# (bash-preexec rebuilds PROMPT_COMMAND from its first prompt; starship keeps the old value
# and evaluates it from its own hook, where the loop's text does nothing: it runs only at the
# top level). This takes PROMPT_COMMAND as user code left it: its entries without the loop's
# text become __ck_user_pc, and PROMPT_COMMAND is put back in that form (an array stays an
# array). Called at the top level too, so with its own options (nothing exported, nounset off).
__ck_keep_loop() {
  builtin local -
  builtin set +a +u
  builtin local -a now kept
  builtin local entry
  now=() kept=()
  if [[ $(builtin declare -p PROMPT_COMMAND 2>/dev/null) == 'declare -a'* ]]; then
    now=("${PROMPT_COMMAND[@]}")
  elif [[ -n ${PROMPT_COMMAND+x} ]]; then
    now=("$PROMPT_COMMAND")
  fi
  for entry in "${now[@]}"; do
    entry=${entry//"$__ck_loop"/}
    # What was joined to the loop with a separator starts with it now.
    while [[ $entry == [[:space:]\;]* ]]; do entry=${entry:1}; done
    if [[ -n $entry ]]; then kept+=("$entry"); fi
  done
  __ck_user_pc=("${kept[@]}")
  builtin unset PROMPT_COMMAND
  if (( ${#now[@]} > 1 )); then
    PROMPT_COMMAND=("$__ck_loop" "${kept[@]}")
  elif (( ${#kept[@]} == 1 )); then
    PROMPT_COMMAND=$__ck_loop$'\n'${kept[0]}
  else
    PROMPT_COMMAND=$__ck_loop
  fi
}

# Traps. The kernel's own code runs with SIGINT ignored and without the user's DEBUG trap; the
# user's code runs with the user's own. So a Ctrl-C reaches only the user's code (a run, a
# hook, a completion function), and a late one that arrives between runs is dropped instead of
# cutting the kernel off between taking a Run and writing its start marker. The user's DEBUG
# trap (bash-preexec and the like) is set only for runs, so that it never fires for a command
# of the kernel while the channel is open.
#
# bash scopes the DEBUG trap to functions: a function entered while it is set does not see it,
# and what the function does to it is undone on return. So it is read and removed only at the
# top level (in the loop).
#
# Options. Inside __ck_next the kernel turns allexport and nounset off (`local -`); calls into
# user code from there (completion, prompt expansion) get the user's back (__ck_opts_user).
# At the top level (runs, hooks) the options are the user's own and are never changed.

# Gives the user's code the user's SIGINT and SIGPIPE dispositions.
__ck_int_user() {
  builtin trap - INT PIPE
  if [[ -n $__ck_user_int ]]; then builtin eval -- "$__ck_user_int"; fi
  __ck_in_user=1
}

# Back to the kernel's code: keeps the dispositions the user's code left as the user's, and
# ignores SIGINT and SIGPIPE (a channel the host has closed fails a write instead of ending
# the shell).
__ck_int_kernel() {
  builtin local -
  builtin set +a
  if [[ -n ${__ck_in_user-} ]]; then __ck_user_int=$(builtin trap -p INT PIPE); fi
  builtin trap '' INT PIPE
  __ck_in_user=
}

# Inside __ck_next only: the user's allexport and nounset for a call into user code, and back.
__ck_opts_user() {
  if [[ $__ck_user_flags == *a* ]]; then builtin set -a; fi
  if [[ $__ck_user_flags == *u* ]]; then builtin set -u; fi
}
__ck_opts_kernel() {
  builtin set +a +u
}

# Puts the user's DEBUG trap in place for a run (as the last thing before the run's text).
__ck_debug_on() {
  if [[ -n $__ck_user_debug ]]; then builtin eval -- "$__ck_user_debug"; fi
}

# The guard, first thing in the loop after a run (and after a `break` or Ctrl-C left it): the
# run's status, SIGINT ignored again (the user's disposition kept).
__ck_guard() {
  builtin local -
  builtin set +a +u
  __ck_last=$1
  __ck_int_kernel
}

# After the top level of the loop took the DEBUG trap into __ck_t and removed it: after a run,
# that trap is the user's (also when the run removed it); otherwise only a trap that user code
# set is (a hook: bash-preexec installs its own from its first prompt).
__ck_guard_debug() {
  builtin local -
  builtin set +a +u
  if [[ $__ck_running == 1 || -n $__ck_t ]]; then __ck_user_debug=$__ck_t; fi
  builtin unset __ck_t __ck_entry __bp_inside_preexec
}

# Whether the user's prompt hooks are due: after a run (once: a Ctrl-C in the hooks re-enters
# the loop, which then goes on to the end marker), and before hello. Takes PROMPT_COMMAND's
# entries as user code left them.
__ck_hooks_due() {
  builtin local -
  builtin set +a +u
  if [[ $__ck_running == 1 ]]; then
    __ck_running=2
    __ck_finish_status=$__ck_last
  elif [[ -n $__ck_running || -n $__ck_said_hello ]]; then
    builtin return 1
  fi
  __ck_hook_status=$__ck_last
  __ck_keep_loop
}

# Ends the run in progress (its prompt hooks have run, at the top level of the loop): the end
# marker, then `finished`, then the run state.
__ck_finish() {
  builtin printf '\033]7711;E;%s;%s;%s\033\\' "$__ck_run_id" "$__ck_run_token" "$__ck_finish_status"
  if [[ -z $__ck_reported ]]; then
    __ck_reported=1
    __ck_enc "$PWD"
    __ck_send "finished $__ck_run_id $__ck_finish_status $__ck_e"
  fi
  __ck_running=
}

# Sets COMPREPLY as readline would ask bash's completion system (spec 4.8), and __ck_names to 1
# when its items are file names, which readline would quote as it inserts them (no compspec, or
# one with `-o filenames`). Called with the channel closed: completion functions and the
# programs they start are the user's code.
__ck_completions() {
  builtin local before="$1" after="$2" words cword spec func i
  __ck_names=
  IFS=$' \t\n' builtin read -r -a words <<<"$before"
  if [[ -z $before || $before == *[[:space:]] ]]; then words+=(''); fi
  cword=$(( ${#words[@]} - 1 ))
  __ck_cur=${words[cword]}
  COMPREPLY=()
  if (( cword == 0 )); then
    builtin mapfile -t COMPREPLY < <(builtin compgen -A alias -A builtin -A function -A keyword -A command -- "$__ck_cur" 2>/dev/null | LC_ALL=C command sort -u)
  else
    spec=$(builtin complete -p -- "${words[0]}" 2>/dev/null)
    if [[ -z $spec ]]; then spec=$(builtin complete -p -D 2>/dev/null); fi
    if [[ $spec == *' -o filenames '* ]]; then __ck_names=1; fi
    if [[ $spec == *' -F '* ]]; then
      func=${spec##* -F }
      func=${func%% *}
      for i in 1 2; do
        COMP_WORDS=("${words[@]}") COMP_CWORD=$cword COMP_LINE=$before$after COMP_POINT=${#before}
        COMPREPLY=()
        # Through eval: an expansion error in the function (nounset) ends only the eval.
        builtin eval -- '"$func" "${words[0]}" "$__ck_cur" "${words[cword-1]}"' >/dev/null 2>&1
        # 124: a default completer has just loaded the real one; ask again.
        (( $? == 124 )) || builtin break
      done
    else
      builtin mapfile -t COMPREPLY < <(builtin compgen -f -- "$__ck_cur" 2>/dev/null)
      __ck_names=1
    fi
  fi
}

# Spec 4.8: answers `complete`.
__ck_complete() {
  builtin local req="$1" before after
  __ck_dec "$2"; before=$__ck_d
  __ck_dec "$3"; after=$__ck_d
  { __ck_int_user; __ck_opts_user; __ck_completions "$before" "$after"; __ck_opts_kernel; __ck_int_kernel; } 62<&- 63>&-
  __ck_enc "$__ck_cur"
  builtin local reply="completions $req $__ck_e" item
  for item in "${COMPREPLY[@]}"; do
    # A file name as readline inserts it: `ck-file\ one.txt` (spec 4.8: the item replaces the
    # word as it is).
    if [[ -n ${__ck_names-} ]]; then builtin printf -v item '%q' "$item"; fi
    __ck_enc "$item"
    reply+=" $__ck_e"
  done
  __ck_send "$reply"
}

# Sets __ck_rendered to the user's prompt (P1). Called with the channel closed: prompt
# expansion runs the user's command substitutions. Through eval: an expansion error (nounset)
# ends only the eval, where in the kernel's own code it would end the whole loop.
__ck_render() {
  __ck_rendered=
  builtin eval -- '__ck_rendered=${PS1@P}'
}

# Adds $1 to the history list as a typed line would be, honouring ignorespace.
__ck_history() {
  [[ -o history ]] || builtin return 0
  builtin local control=":${HISTCONTROL-}:"
  if [[ $1 == [[:space:]]* && ( $control == *:ignorespace:* || $control == *:ignoreboth:* ) ]]; then
    builtin return 0
  fi
  builtin history -s -- "$1"
}

# Prepares the run of $__ck_text: history expansion as for a typed line, history, type-ahead,
# start marker.
__ck_begin() {
  builtin local expanded hc=${histchars-'!^#'}
  __ck_echo=
  # history -p (a command substitution) only when the text has a history character.
  if [[ -o histexpand && -n $hc && ( $__ck_text == *"${hc:0:1}"* || ( -n ${hc:1:1} && $__ck_text == "${hc:1:1}"* ) ) ]]; then
    if expanded=$(builtin history -p -- "$__ck_text" 2>/dev/null); then
      if [[ $expanded != "$__ck_text" ]]; then __ck_echo=1; fi
      __ck_text=$expanded
    else
      # As at a prompt: the expansion's error, and nothing is run or recorded.
      __ck_failed=$__ck_text
      __ck_text='builtin history -p -- "$__ck_failed" >/dev/null'
      expanded=
    fi
  fi
  if [[ -z ${__ck_failed-} ]]; then __ck_history "$__ck_text"; fi
  __ck_discard
  __ck_running=1
  __ck_reported=
  builtin printf '\033]7711;S;%s;%s;%s\033\\' "$__ck_run_id" "$__ck_run_token" "$__ck_discarded"
  # bash shows a line it changed by history expansion before running it.
  if [[ -n $__ck_echo ]]; then builtin printf '%s\n' "$__ck_text"; fi
}

# The channel has ended: the host gave up on the kernel (spec 4.2 fallback; the session goes
# on at Raw level) or is gone. The shell becomes an ordinary interactive bash: the descriptors
# close, PROMPT_COMMAND gets the user's entries back, the user's SIGINT and SIGPIPE
# dispositions return; then the loop ends and puts the user's DEBUG trap back (at the top
# level, where it lasts), and bash runs the user's hooks, draws PS1, and reads the terminal.
__ck_release() {
  \exec 62<&- 63>&-
  builtin unset PROMPT_COMMAND
  if (( ${#__ck_user_pc[@]} > 1 )); then
    PROMPT_COMMAND=("${__ck_user_pc[@]}")
  elif (( ${#__ck_user_pc[@]} == 1 )); then
    PROMPT_COMMAND=${__ck_user_pc[0]}
  fi
  __ck_int_user
  __ck_in_user=
  __ck_released=1
}

# The condition of the loop. Ends the run that just ran (its status is in __ck_last), says
# hello the first time, then serves the host's requests until a Run comes, and returns 0 with
# its text in __ck_text. When the channel ends, it releases the shell (__ck_release) and
# returns 1.
#
# `set -a` (allexport) is off in here: a token assigned under it would be exported to every
# program the run starts (spec 4.4 item 8). The variables are also unexported explicitly, in
# case a run exported them. `set -u` (nounset) is off too: an expansion error in the kernel's
# own code would end the loop (bash would then read the terminal). Calls into user code get
# the user's options back (__ck_opts_user).
__ck_next() {
  __ck_user_flags=$-
  builtin local - line
  builtin local -a f
  builtin set +a +u
  builtin unset __ck_failed
  if [[ -n $__ck_running ]]; then
    __ck_finish
  elif [[ -z $__ck_said_hello ]]; then
    __ck_said_hello=1
    __ck_enc "$BASH_VERSION"
    __ck_send "hello k0 bash $__ck_e full complete,add-history,render-prompt $$"
    builtin printf '\033]7711;H;%s\033\\' "$__ck_hello_token"
  fi
  __ck_enc "$PWD"
  __ck_send "ready $__ck_e"
  # Lines are bounded: the host never sends more than 1 MiB (k0); a longer line is cut, and
  # its rest is no known message.
  while IFS= builtin read -r -n 1048577 -u 62 line; do
    IFS=' ' builtin read -r -a f <<<"$line"
    case ${f[0]-} in
      run)
        [[ ${f[1]-} =~ ^[0-9a-f-]{36}$ && ${f[2]-} =~ ^[0-9a-f]{32}$ && ${f[3]-} == =* ]] || builtin continue
        __ck_run_id=${f[1]} __ck_run_token=${f[2]}
        __ck_dec "${f[3]}"
        __ck_text=$__ck_d
        builtin export -n __ck_run_id __ck_run_token __ck_text __ck_d __ck_e __ck_hello_token
        __ck_begin
        # The previous run's status becomes the run's $?, as at a prompt; not under errexit
        # (`set -e`: a non-zero status would end the shell), and not for empty text, which
        # reports 0 as in the other kernels.
        if [[ $__ck_user_flags == *e* || $__ck_text != *[^[:space:]]* ]]; then
          __ck_pre=
        else
          __ck_pre="__ck_status $__ck_last; "
        fi
        # Under errexit the run's status is kept by a last line of the kernel's own, so that
        # the eval itself ends with 0: errexit judges the eval by its status and would end the
        # shell even when the failing command was one errexit ignores (`! true`), which typed
        # at a prompt does not. A real failure still ends the shell, as typed. Only under
        # errexit, and not after text that the line would complete or be swallowed by (a
        # trailing `&&`, `||`, `|`, `|&` or backslash, or a here-document): such text is left
        # to fail as incomplete, or to run as bash's eval runs it.
        __ck_post=
        if [[ $__ck_user_flags == *e* ]]; then
          builtin local tail="${__ck_text%"${__ck_text##*[![:space:]]}"}"
          if [[ $tail != *'&&' && $tail != *'|' && $tail != *'|&' && $tail != *\\ && $__ck_text != *'<<'* ]]; then
            __ck_post=$'\n''__ck_rc=$?'
          fi
        fi
        __ck_rc=
        builtin return 0
        ;;
      complete)
        __ck_complete "${f[1]-0}" "${f[2]-=}" "${f[3]-=}"
        ;;
      is-complete)
        __ck_send "completeness ${f[1]-0} unknown"
        ;;
      add-history)
        __ck_dec "${f[1]-=}"
        builtin history -s -- "$__ck_d"
        ;;
      render-prompt)
        { __ck_int_user; __ck_opts_user; __ck_render; __ck_opts_kernel; __ck_int_kernel; } 62<&- 63>&-
        __ck_enc "$__ck_rendered"
        __ck_send "prompt ${f[1]-0} $__ck_e"
        ;;
    esac
  done
  __ck_release
  builtin return 1
}

# The user's startup files, then their DEBUG trap and SIGINT disposition, if they set any: from
# now on those are in place only for the user's code (see Traps).
{
  __ck_startup
  __ck_user_debug=$(\builtin trap -p DEBUG)
  \builtin trap - DEBUG
  __ck_user_int=$(\builtin trap -p INT PIPE)
  \builtin trap '' INT PIPE
} 62<&- 63>&-
\builtin unset -f __ck_startup
\builtin unset __ck_login
\builtin export -n __ck_hello_token

__ck_running=
__ck_reported=
__ck_said_hello=
__ck_in_user=
__ck_last=0
__ck_hook_status=0
__ck_finish_status=0
__ck_pre=
__ck_post=
__ck_user_flags=$-
__ck_user_pc=()
# The loop, PROMPT_COMMAND's first entry. It runs only while descriptor 63 is open: so it does
# nothing when user code evaluates it (a framework that replays a saved PROMPT_COMMAND, from a
# function or a top-level hook), because the channel is closed for all user code, but it does
# run when bash re-enters it after a Ctrl-C (bash puts the descriptors back first). A flag
# could not tell the two apart: an abort leaves any flag set.
# 1. The guard, with the channel closed (the run's DEBUG trap still fires for its commands):
#    the run's status, SIGINT ignored, the DEBUG trap taken and removed (at the top level).
# 2. The user's prompt hooks when due, at the top level as bash runs them (bash-preexec, for
#    one, turns its interactive mode on only when called from the top level), channel closed,
#    the user's SIGINT disposition; a DEBUG trap a hook sets is taken and removed after them.
#    bash-preexec counts any command after its last hook as the user's next command, so its
#    own re-entry guard (__bp_inside_preexec) is set while the kernel takes the trap.
# 3. __ck_next: the end marker, hello, then the host's requests until a Run.
# 4. The run, channel closed: the user's SIGINT disposition and DEBUG trap, then the text with
#    the previous status as $? (__ck_pre) and a last line that keeps its status (__ck_post,
#    __ck_rc; see __ck_next). Its eval is a piece of PROMPT_COMMAND of its own (bash-preexec
#    ignores a command that equals a piece of PROMPT_COMMAND).
# The status a Ctrl-C left is taken first (__ck_s): the loop's own commands would reset $?.
# An outer loop restarts the inner one when a run's `break` leaves it, and ends once the
# channel has ended (__ck_release closed it); then the user's DEBUG trap is put back.
__ck_loop=$'__ck_s=$?; if { : >&63; } 2>/dev/null; then while :; do\nwhile { __ck_guard "${__ck_rc:-${__ck_s:-$?}}"; builtin unset __ck_s __ck_rc; __ck_t=$(builtin trap -p DEBUG); builtin trap - DEBUG; __ck_guard_debug; } 62<&- 63>&-\n{ if __ck_hooks_due; then __bp_inside_preexec=1; __ck_int_user; for __ck_entry in "${__ck_user_pc[@]}"; do __ck_status "$__ck_hook_status"; builtin eval -- "$__ck_entry"; done; __ck_int_kernel; __ck_t=$(builtin trap -p DEBUG); builtin trap - DEBUG; __ck_guard_debug; __ck_keep_loop; fi; } 62<&- 63>&-\n__ck_next; do\n{ __ck_int_user; __ck_debug_on && builtin eval -- "$__ck_pre$__ck_text$__ck_post"; } 62<&- 63>&-\ndone\n{ : >&63; } 2>/dev/null || builtin break\ndone; if [[ -n ${__ck_released-} ]]; then builtin unset __ck_released; __ck_debug_on; fi; fi'
__ck_keep_loop

if [[ -n $__ck_aliases ]]; then \builtin shopt -s expand_aliases; fi
\builtin unset __ck_aliases
