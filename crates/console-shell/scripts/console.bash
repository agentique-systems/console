# Console shell integration for bash 3.2 and later (spec 5.4, ADR-008).
# Written for Console. Licence: MIT OR Apache-2.0.
#
# Local sessions: Console starts bash with --init-file pointing at a wrapper that says hello,
# loads the user's own startup files and then this text. The wrapper makes the session nonce
# and leaves it in the shell variable __console_nonce; markers then go out on the verified
# channel (OSC 7711). Without that variable (the file is sourced from ~/.bashrc on a remote
# host, or in a shell Console did not start) they go out on the open channel (OSC 133 with
# aid, OSC 7). This file never reads Console's bootstrap token and never says the first hello:
# a shell that merely inherited a token gets nothing from it (ADR-008 Amendment B).
#
# Hooks: PROMPT_COMMAND (first and last entry), a PS1 suffix, and PS0 (bash 4.4+) or, on older
# versions, a DEBUG trap when the user has none. Everything it defines starts with __console_.
#
# The user's own PROMPT_COMMAND entries keep seeing $? and PIPESTATUS of the user's command.
# bash 5.1 and later does that by itself for every entry of an array, so a string
# PROMPT_COMMAND becomes an array with the user's text as one entry. Older versions get the
# statuses rebuilt by a pipeline of the same shape, placed between the hook and the user's
# text (for pipelines of up to eight commands).

case $- in
  *i*) ;;
  *)
    # Not interactive: nothing to report.
    \builtin unset CONSOLE_BASH_HOOK
    \builtin return 0
    ;;
esac

# Aliases are expanded when a function is defined. Switch that off while this file is read, so
# that a user's alias cannot change the functions below; the setting is restored at the end.
if \builtin shopt -q expand_aliases; then __console_aliases=1; else __console_aliases=; fi
\builtin shopt -u expand_aliases

# Prints one marker. $1: verified-channel arguments (verb and what follows it); $2: body of the
# open-channel OSC, empty when the verb has no open-channel counterpart.
__console_mark() {
  if [[ -n $__console_nonce ]]; then
    builtin printf '\033]7711;%s;%s\033\\' "$__console_nonce" "$1"
  elif [[ -n ${2-} ]]; then
    builtin printf '\033]%s\033\\' "$2"
  fi
}

# Makes ${#s} and ${s:i:1} count bytes for text that is not plain ASCII, and undoes it.
__console_bytes_on() {
  __console_lc=
  case $1 in
    *[![:ascii:]]*)
      if [[ -n ${LC_ALL+x} ]]; then __console_lc=s$LC_ALL; else __console_lc=u; fi
      LC_ALL=C
      ;;
  esac
}
__console_bytes_off() {
  case $__console_lc in
    s*) LC_ALL=${__console_lc#s} ;;
    u) builtin unset LC_ALL ;;
  esac 2>/dev/null
  __console_lc=
}

# Sets __console_b64 to the unpadded base64url form of the first 3000 bytes of $1, and
# __console_cut to ";t" when bytes were dropped (ADR-008: the sequence stays under 4 KiB).
__console_encode() {
  builtin local s="$1" out= n i=0 a b c t
  builtin local abc=ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_
  __console_bytes_on "$s"
  n=${#s}
  __console_cut=
  if (( n > 3000 )); then
    n=3000
    __console_cut=';t'
  fi
  while (( i + 2 < n )); do
    builtin printf -v a %d "'${s:i:1}"
    builtin printf -v b %d "'${s:i+1:1}"
    builtin printf -v c %d "'${s:i+2:1}"
    t=$(( (a & 255) << 16 | (b & 255) << 8 | (c & 255) ))
    out+=${abc:$(( t >> 18 )):1}${abc:$(( t >> 12 & 63 )):1}${abc:$(( t >> 6 & 63 )):1}${abc:$(( t & 63 )):1}
    i=$(( i + 3 ))
  done
  if (( n - i == 2 )); then
    builtin printf -v a %d "'${s:i:1}"
    builtin printf -v b %d "'${s:i+1:1}"
    t=$(( (a & 255) << 16 | (b & 255) << 8 ))
    out+=${abc:$(( t >> 18 )):1}${abc:$(( t >> 12 & 63 )):1}${abc:$(( t >> 6 & 63 )):1}
  elif (( n - i == 1 )); then
    builtin printf -v a %d "'${s:i:1}"
    t=$(( (a & 255) << 16 ))
    out+=${abc:$(( t >> 18 )):1}${abc:$(( t >> 12 & 63 )):1}
  fi
  __console_bytes_off
  __console_b64=$out
}

# Sets __console_url to $1 with every byte outside the unreserved set percent-encoded.
__console_urlencode() {
  builtin local s="$1" out= n i=0 ch code
  __console_bytes_on "$s"
  n=${#s}
  while (( i < n )); do
    ch=${s:i:1}
    case $ch in
      [a-zA-Z0-9/._~-]) out+=$ch ;;
      *)
        builtin printf -v code %d "'$ch"
        builtin printf -v code '%%%02X' $(( code & 255 ))
        out+=$code
        ;;
    esac
    i=$(( i + 1 ))
  done
  __console_bytes_off
  __console_url=$out
}

# Sets __console_cmd to the command line bash has just accepted and returns 0, or returns 1
# when it cannot be known for certain. The source is the history list. A line that history
# did not record (ignorespace, HISTIGNORE, history off) is never guessed: the entry on top
# would be an older command.
__console_command_line() {
  builtin local h= num
  __console_cmd=
  [[ -o history ]] || builtin return 1
  IFS= builtin read -r -d '' h < <(HISTTIMEFORMAT='' builtin history 1)
  h=${h%$'\n'}
  h=${h#"${h%%[! ]*}"}
  num=${h%%[!0-9]*}
  [[ -n $num ]] || builtin return 1
  # After the number: a modification flag (* or a blank), then one blank.
  h=${h#"$num"}
  h=${h#?}
  h=${h# }
  if [[ $num == "$__console_histlast" ]]; then
    # Nothing was added. With ignoredups alone the line equals the entry on top; any rule
    # that drops other lines makes that uncertain.
    case ${HISTCONTROL-} in
      *ignorespace*|*ignoreboth*) builtin return 1 ;;
    esac
    [[ -z ${HISTIGNORE-} ]] || builtin return 1
  fi
  __console_cmd=$h
}

# Output start. With PS0 this runs in a command substitution and its output becomes part of
# PS0; with the DEBUG trap it runs in the shell itself.
__console_preexec() {
  if [[ -z $__console_nonce ]]; then
    builtin printf '\033]133;C;aid=%s\033\\' "$$"
  elif __console_command_line; then
    __console_encode "$__console_cmd"
    __console_mark "X;$__console_b64$__console_cut"
  else
    __console_mark X
  fi
}

# DEBUG trap for bash older than 4.4: the first command after a prompt starts the output.
__console_debug() {
  [[ -n $__console_at_prompt ]] || builtin return 0
  [[ -z ${COMP_LINE-} && -z ${READLINE_LINE+x} ]] || builtin return 0
  case $BASH_COMMAND in
    __console_*) builtin return 0 ;;
  esac
  __console_at_prompt=
  __console_running=1
  __console_preexec
}

# First entry of PROMPT_COMMAND: command end, working directory, prompt start.
__console_precmd() {
  # One statement, and the first: any command, even `local`, replaces both values.
  __console_ret=$? __console_ps=("${PIPESTATUS[@]}")
  builtin local ret=$__console_ret
  __console_at_prompt=
  if [[ -n $__console_running ]]; then
    __console_running=
    __console_mark "E;$ret" "133;D;$ret;aid=$$"
  fi
  if [[ $PWD != "$__console_pwd" || -z $__console_pwd_mark ]]; then
    # Encoded once per directory, not once per prompt. "-" stands for "cannot be reported".
    __console_pwd=$PWD
    if [[ -n $__console_nonce ]]; then
      __console_encode "$PWD"
      __console_pwd_mark="W;$__console_b64"
      [[ -z $__console_cut ]] || __console_pwd_mark=-
    else
      __console_urlencode "$PWD"
      __console_pwd_mark="7;file://${HOSTNAME-}$__console_url"
    fi
  fi
  if [[ $__console_pwd_mark != - ]]; then
    __console_mark "$__console_pwd_mark" "$__console_pwd_mark"
  fi
  __console_mark P "133;A;aid=$$"
  if [[ -n $__console_rebuild ]]; then
    # Tells the rebuilding text which pipeline to run: the number of commands, and "n" when
    # the user's pipeline was negated with `!` (statuses of its commands, opposite result).
    builtin local natural=${__console_ps[${#__console_ps[@]}-1]} status
    if [[ -o pipefail ]]; then
      natural=0
      for status in "${__console_ps[@]}"; do
        if (( status != 0 )); then natural=$status; fi
      done
    fi
    __console_pipe=${#__console_ps[@]}
    if (( __console_pipe > 1 && (ret == 0) != (natural == 0) )); then __console_pipe+=n; fi
  fi
  # Later PROMPT_COMMAND entries see the exit status of the user's command, as without us.
  builtin return "$ret"
}

# Returns its argument: sets $? (and with it a one-entry PIPESTATUS) without a fork.
__console_status() {
  builtin return "$1"
}

# Sets __console_rebuild to the text that gives PIPESTATUS back to the user's PROMPT_COMMAND
# on bash older than 5.1. Only a pipeline at the top level of PROMPT_COMMAND sets PIPESTATUS
# for the commands after it (a function or eval leaves one entry), so the text holds one
# pipeline of subshells for each length from two to eight, plain and negated.
__console_rebuild_text() {
  builtin local n i line text='case $__console_pipe in'
  for (( n = 2; n <= 8; n++ )); do
    line='(exit ${__console_ps[0]})'
    for (( i = 1; i < n; i++ )); do
      line+=" | (exit \${__console_ps[$i]})"
    done
    text+=$'\n'"$n) $line ;;"$'\n'"${n}n) ! $line ;;"
  done
  text+=$'\n''*) __console_status "$__console_ret" ;;'$'\n''esac'
  __console_rebuild=$text
}

# Last entry of PROMPT_COMMAND: keeps the input-start marker at the end of PS1 (prompt themes
# rebuild PS1 on every prompt) and remembers the newest history number.
__console_ps1() {
  if builtin shopt -q promptvars; then
    case ${PS1-} in
      *'\[${__console_input}\]') ;;
      *) PS1=${PS1-}'\[${__console_input}\]' ;;
    esac
  fi
  if [[ -n $__console_nonce && $__console_level == full ]]; then
    # One fork per prompt. HISTCMD and the \! prompt escape would avoid it, but what they
    # count at this point depends on the context and on the bash version, and a number that
    # is off by one would let an older command line pass for the current one.
    builtin local h
    h=$(HISTTIMEFORMAT='' builtin history 1)
    h=${h#"${h%%[! ]*}"}
    __console_histlast=${h%%[!0-9]*}
  fi
  __console_at_prompt=1
}

# Looks at the session nonce and sets the input-start marker for the channel in use. The
# nonce is the shell variable the launch wrapper set after its hello. It is never taken from
# the environment: a variable of that name that is exported came from a parent process and is
# dropped, so a nested shell cannot speak with an inherited nonce. PS1 and PS0 may be
# exported (MSYS2 and Git for Windows export PS1), so they only ever name these variables
# and never contain the nonce.
__console_adopt_nonce() {
  if [[ -n ${__console_nonce-} ]]; then
    case $(builtin declare -p __console_nonce 2>/dev/null) in
      'declare -'*x*' __console_nonce='*) builtin unset __console_nonce ;;
    esac
  fi
  # Assigned only when it has no value: under `set -a` an assignment would export it.
  case ${__console_nonce-} in
    ''|*[!0-9a-f]*) __console_nonce= ;;
  esac
  if [[ -n $__console_nonce ]]; then
    __console_input=$'\033]7711;'$__console_nonce$';I\033\\'
  else
    __console_input=$'\033]133;B;aid='"$$"$'\033\\'
  fi
  builtin export -n __console_nonce __console_input
  # The directory is reported again, in the form of the channel now in use.
  __console_pwd_mark=
}

__console_install() {
  __console_running=
  __console_at_prompt=
  __console_histlast=
  __console_level=partial
  __console_rebuild=
  __console_pipe=1
  __console_ret=0
  __console_ps=(0)

  # CONSOLE_BASH_HOOK=debug makes a newer bash take the paths of an older one (for tests).
  builtin local old=
  if [[ ${CONSOLE_BASH_HOOK-} == debug ]]; then old=1; fi
  if [[ $(builtin declare -p PROMPT_COMMAND 2>/dev/null) == 'declare -a'* ]]; then
    PROMPT_COMMAND=(__console_precmd ${PROMPT_COMMAND[@]+"${PROMPT_COMMAND[@]}"} __console_ps1)
  elif [[ -z $old ]] && (( BASH_VERSINFO[0] > 5 || (BASH_VERSINFO[0] == 5 && BASH_VERSINFO[1] >= 1) )); then
    # bash runs every entry of an array with the user's $? and PIPESTATUS.
    if [[ -n ${PROMPT_COMMAND-} ]]; then
      PROMPT_COMMAND=(__console_precmd "$PROMPT_COMMAND" __console_ps1)
    else
      PROMPT_COMMAND=(__console_precmd __console_ps1)
    fi
  elif [[ -n ${PROMPT_COMMAND-} ]]; then
    __console_rebuild_text
    PROMPT_COMMAND='__console_precmd'$'\n'$__console_rebuild$'\n'$PROMPT_COMMAND$'\n''__console_ps1'
  else
    PROMPT_COMMAND=$'__console_precmd\n__console_ps1'
  fi

  if [[ -z $old ]] &&
    (( BASH_VERSINFO[0] > 4 || (BASH_VERSINFO[0] == 4 && BASH_VERSINFO[1] >= 4) )); then
    # PS0 is expanded once for every command line that is about to run, and never for an
    # empty line. The subscript sets the flag in this shell; the substitution prints the marker.
    PS0='${__console_ps0[__console_running=1]-}$(__console_preexec 2>/dev/null)'${PS0-}
    __console_level=full
  elif [[ -z $__console_debug_taken ]]; then
    builtin trap '__console_debug' DEBUG
    __console_level=full
  fi
  builtin unset CONSOLE_BASH_HOOK
}

__console_pwd=${__console_pwd-}
__console_adopt_nonce
if [[ -z ${__console_loaded-} ]]; then
  __console_loaded=1
  # Whether the user has a DEBUG trap already. Asked here and not in the function that
  # installs the hooks: a function does not see the trap (bash shows none there unless
  # functrace is on) and would replace it. Only the hook for bash older than 4.4 needs it.
  __console_debug_taken=
  if [[ ${CONSOLE_BASH_HOOK-} == debug ]] ||
    (( BASH_VERSINFO[0] < 4 || (BASH_VERSINFO[0] == 4 && BASH_VERSINFO[1] < 4) )); then
    if [[ -n $(builtin trap -p DEBUG) ]]; then __console_debug_taken=1; fi
  fi
  __console_install
  \builtin unset __console_debug_taken
fi
# The wrapper's hello said "full" before the hooks were installed. If command lines cannot be
# reported after all (bash older than 4.4 whose DEBUG trap a user file has taken), the hello
# is restated with the level that was reached, authenticated by the nonce like every marker.
if [[ -n $__console_nonce && -n ${__console_hello-} && $__console_level != "$__console_hello" ]]; then
  __console_mark "H;bash;$$;__CONSOLE_INTEGRATION_VERSION__;$__console_level" ''
fi
\builtin unset __console_hello

if [[ -n $__console_aliases ]]; then \builtin shopt -s expand_aliases; fi
\builtin unset __console_aliases
