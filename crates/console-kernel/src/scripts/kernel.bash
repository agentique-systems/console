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
# the shell's normal parsing, exactly as a typed line would. Ctrl-C makes bash abandon the
# command and go back to its read loop, which runs PROMPT_COMMAND again: the loop is re-entered
# and ends the interrupted run first. Readline is never used and PS1 is never drawn.
#
# The channel lives on descriptors 62 (from the host) and 63 (to the host). They are closed
# while the user's startup files and every run execute (bash saves them aside with
# close-on-exec and restores them afterwards), so no program the shell starts inherits them.
# Everything defined here starts with __ck_.

# Aliases are expanded when a function is defined: off while this file defines functions.
if \builtin shopt -q expand_aliases; then __ck_aliases=1; else __ck_aliases=; fi
\builtin shopt -u expand_aliases

__ck_channel=${CONSOLE_KERNEL_CHANNEL-}
__ck_relay=${CONSOLE_KERNEL_RELAY-}
__ck_login=${CONSOLE_KERNEL_LOGIN-}
\builtin unset CONSOLE_KERNEL_CHANNEL CONSOLE_KERNEL_RELAY CONSOLE_KERNEL_LOGIN

__ck_hello_token=
if [[ $__ck_channel =~ ^([0-9]+),([0-9]+)$ ]]; then
  __ck_from=${BASH_REMATCH[1]} __ck_to=${BASH_REMATCH[2]}
  if [[ -n $__ck_relay ]]; then
    # Windows (MSYS2): the inherited handles are not descriptors here. A native helper
    # inherits them from this shell and relays them over its standard streams.
    \builtin coproc __CK_RELAY { \builtin exec "$__ck_relay" "$__ck_from" "$__ck_to"; }
    \builtin exec 62<&"${__CK_RELAY[0]}" 63>&"${__CK_RELAY[1]}"
    \builtin disown "$__CK_RELAY_PID" 2>/dev/null
  else
    # Through two fresh descriptors: the inherited numbers may themselves be 62 or 63.
    \builtin exec {__ck_a}<&"$__ck_from" {__ck_b}>&"$__ck_to"
    \builtin exec {__ck_from}<&- {__ck_to}>&-
    \builtin exec 62<&"$__ck_a" 63>&"$__ck_b"
    \builtin exec {__ck_a}<&- {__ck_b}>&-
    \builtin unset __ck_a __ck_b
  fi
  if IFS= \builtin read -r -u 62 __ck_line && [[ $__ck_line =~ ^init\ ([0-9a-f]{32})$ ]]; then
    __ck_hello_token=${BASH_REMATCH[1]}
  fi
fi
\builtin unset __ck_channel __ck_relay __ck_from __ck_to __ck_line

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
  \builtin exec 62<&- 63>&- 2>/dev/null
  \builtin unset __ck_hello_token
  if [[ -n $__ck_aliases ]]; then \builtin shopt -s expand_aliases; fi
  \builtin unset __ck_aliases
  __ck_startup
  \builtin unset -f __ck_startup
  \builtin return 0
fi

# One line to the host.
__ck_send() {
  builtin printf '%s\n' "$1" >&63
}

# Sets __ck_e to $1 as a text field: '=' and $1 with the bytes percent-encoded that the
# channel's framing needs encoded.
__ck_enc() {
  builtin local s=$1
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
  builtin local s=${1#=} x='\x'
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

# Runs the user's own PROMPT_COMMAND entries with $? set to the status of the run.
__ck_user_hooks() {
  builtin local __ck_entry
  for __ck_entry in "${__ck_user_pc[@]}"; do
    __ck_status "$1"
    builtin eval -- "$__ck_entry"
  done
}

# Keeps PROMPT_COMMAND the loop: a run that set it (a prompt theme's init) gave the user's
# hook, which is kept with the others.
__ck_keep_loop() {
  if [[ $(builtin declare -p PROMPT_COMMAND 2>/dev/null) == 'declare -a'* ]]; then
    if [[ ${PROMPT_COMMAND[0]-} != "$__ck_loop" || ${#PROMPT_COMMAND[@]} -ne 1 ]]; then
      __ck_user_pc=("${PROMPT_COMMAND[@]}")
      builtin unset PROMPT_COMMAND
      PROMPT_COMMAND=$__ck_loop
    fi
  elif [[ ${PROMPT_COMMAND-} != "$__ck_loop" ]]; then
    if [[ -n ${PROMPT_COMMAND-} ]]; then __ck_user_pc=("$PROMPT_COMMAND"); fi
    PROMPT_COMMAND=$__ck_loop
  fi
}

# Ends the run in progress with status $1: the user's prompt hooks (their output belongs to
# the run, as it would appear before the next prompt), then the end marker.
__ck_finish() {
  builtin local status=$1
  __ck_running=
  __ck_user_hooks "$status"
  __ck_keep_loop
  builtin printf '\033]7711;E;%s;%s;%s\033\\' "$__ck_run_id" "$__ck_run_token" "$status"
  __ck_enc "$PWD"
  __ck_send "finished $__ck_run_id $status $__ck_e"
}

# Spec 4.8: completion through bash's own completion system, as readline would ask it.
__ck_complete() {
  builtin local req=$1 before after words cword cur spec func i
  __ck_dec "$2"; before=$__ck_d
  __ck_dec "$3"; after=$__ck_d
  IFS=$' \t\n' builtin read -r -a words <<<"$before"
  if [[ -z $before || $before == *[[:space:]] ]]; then words+=(''); fi
  cword=$(( ${#words[@]} - 1 ))
  cur=${words[cword]}
  COMPREPLY=()
  if (( cword == 0 )); then
    builtin mapfile -t COMPREPLY < <(builtin compgen -A alias -A builtin -A function -A keyword -A command -- "$cur" 2>/dev/null | LC_ALL=C command sort -u)
  else
    spec=$(builtin complete -p -- "${words[0]}" 2>/dev/null)
    if [[ -z $spec ]]; then spec=$(builtin complete -p -D 2>/dev/null); fi
    if [[ $spec == *' -F '* ]]; then
      func=${spec##* -F }
      func=${func%% *}
      for i in 1 2; do
        COMP_WORDS=("${words[@]}") COMP_CWORD=$cword COMP_LINE=$before$after COMP_POINT=${#before}
        COMPREPLY=()
        "$func" "${words[0]}" "$cur" "${words[cword-1]}" >/dev/null 2>&1
        # 124: a default completer has just loaded the real one; ask again.
        (( $? == 124 )) || builtin break
      done
    else
      builtin mapfile -t COMPREPLY < <(builtin compgen -f -- "$cur" 2>/dev/null)
    fi
  fi
  __ck_enc "$cur"
  builtin local reply="completions $req $__ck_e" item
  for item in "${COMPREPLY[@]}"; do
    __ck_enc "$item"
    reply+=" $__ck_e"
  done
  __ck_send "$reply"
}

# Adds $1 to the history list as a typed line would be, honouring ignorespace.
__ck_history() {
  [[ -o history ]] || builtin return 0
  builtin local control=:${HISTCONTROL-}:
  if [[ $1 == [[:space:]]* && ( $control == *:ignorespace:* || $control == *:ignoreboth:* ) ]]; then
    builtin return 0
  fi
  builtin history -s -- "$1"
}

# Prepares the run of $__ck_text: history expansion as for a typed line, history, type-ahead,
# start marker.
__ck_begin() {
  builtin local expanded
  __ck_echo=
  if [[ -o histexpand && ( $__ck_text == *"${histchars:0:1}"* || $__ck_text == "${histchars:1:1}"* ) ]]; then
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
  builtin printf '\033]7711;S;%s;%s;%s\033\\' "$__ck_run_id" "$__ck_run_token" "$__ck_discarded"
  # bash shows a line it changed by history expansion before running it.
  if [[ -n $__ck_echo ]]; then builtin printf '%s\n' "$__ck_text"; fi
}

# The condition of the loop. Ends the run that just ran ($1 is its status), says hello the
# first time, then serves the host's requests until a Run comes, and returns 0 with its text
# in __ck_text. When the channel ends, the host is gone: the shell exits.
__ck_next() {
  builtin local status=$1 line
  builtin local -a f
  builtin unset __ck_failed
  if [[ -n $__ck_running ]]; then
    __ck_finish "$status"
  elif [[ -z $__ck_said_hello ]]; then
    __ck_user_hooks "$status"
    __ck_keep_loop
    __ck_said_hello=1
    __ck_enc "$BASH_VERSION"
    __ck_send "hello k0 bash $__ck_e full complete,add-history,render-prompt"
    builtin printf '\033]7711;H;%s\033\\' "$__ck_hello_token"
  fi
  __ck_enc "$PWD"
  __ck_send "ready $__ck_e"
  while IFS= builtin read -r -u 62 line; do
    IFS=' ' builtin read -r -a f <<<"$line"
    case ${f[0]-} in
      run)
        [[ ${f[1]-} =~ ^[0-9a-f-]{36}$ && ${f[2]-} =~ ^[0-9a-f]{32}$ && ${f[3]-} == =* ]] || builtin continue
        __ck_run_id=${f[1]} __ck_run_token=${f[2]}
        __ck_dec "${f[3]}"
        __ck_text=$__ck_d
        __ck_begin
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
        __ck_enc "${PS1@P}"
        __ck_send "prompt ${f[1]-0} $__ck_e"
        ;;
    esac
  done
  builtin exit 0
}

__ck_startup 62<&- 63>&-
\builtin unset -f __ck_startup
\builtin unset __ck_login

__ck_running=
__ck_said_hello=
__ck_user_pc=()
# The loop. An outer loop restarts the inner one when a run's `break` leaves it.
__ck_loop=$'while :; do\nwhile __ck_next "$?"; do\nbuiltin eval -- "$__ck_text" 62<&- 63>&-\ndone\ndone'
__ck_keep_loop

if [[ -n $__ck_aliases ]]; then \builtin shopt -s expand_aliases; fi
\builtin unset __ck_aliases
