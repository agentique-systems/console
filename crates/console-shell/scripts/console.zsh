# Console shell integration for zsh (spec 5.4, ADR-008).
# Written for Console. Licence: MIT OR Apache-2.0.
#
# Local sessions: Console starts zsh with a wrapper ZDOTDIR whose .zshenv shim says hello and
# leaves the session nonce in the shell variable __console_nonce, and whose .zshrc shim sources
# the user's .zshrc and then this file; markers then go out on the verified channel
# (OSC 7711). Without that variable (the file is sourced from ~/.zshrc on a remote host, or in
# a shell Console did not start) they go out on the open channel (OSC 133 with aid, OSC 7).
# This file never reads Console's bootstrap token and never says hello: a shell that merely
# inherited a token gets nothing from it (ADR-008 Amendment B).
#
# Hooks: precmd_functions (first entry), preexec_functions, and the line-init hook of the line
# editor. PS1 is not touched.
# Everything it defines starts with __console_.

if [[ ! -o interactive ]]; then
  # Nothing to report.
  return 0
fi

# Prints one marker. $1: verified-channel arguments (verb and what follows it); $2: body of the
# open-channel OSC, empty when the verb has no open-channel counterpart.
__console_mark() {
  emulate -L zsh
  if [[ -n $__console_nonce ]]; then
    builtin print -rn -- $'\e]7711;'"$__console_nonce;$1"$'\e\\'
  elif [[ -n ${2-} ]]; then
    builtin print -rn -- $'\e]'"$2"$'\e\\'
  fi
}

# Sets REPLY to the unpadded base64url form of the first 3000 bytes of $1, followed by ";t"
# when bytes were dropped (ADR-008: the sequence stays under 4 KiB).
__console_encode() {
  emulate -L zsh
  setopt no_multibyte
  local s=$1 out= ch cut=
  local abc=ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_
  integer n=$#s i=1 a b c t p q r u
  if (( n > 3000 )); then
    n=3000
    cut=';t'
  fi
  while (( i + 2 <= n )); do
    ch=$s[i]; a=$(( #ch ))
    ch=$s[i+1]; b=$(( #ch ))
    ch=$s[i+2]; c=$(( #ch ))
    t=$(( (a & 255) << 16 | (b & 255) << 8 | (c & 255) ))
    p=$(( (t >> 18) + 1 )); q=$(( (t >> 12 & 63) + 1 )); r=$(( (t >> 6 & 63) + 1 )); u=$(( (t & 63) + 1 ))
    out+=$abc[p]$abc[q]$abc[r]$abc[u]
    (( i += 3 ))
  done
  if (( n - i == 1 )); then
    ch=$s[i]; a=$(( #ch ))
    ch=$s[i+1]; b=$(( #ch ))
    t=$(( (a & 255) << 16 | (b & 255) << 8 ))
    p=$(( (t >> 18) + 1 )); q=$(( (t >> 12 & 63) + 1 )); r=$(( (t >> 6 & 63) + 1 ))
    out+=$abc[p]$abc[q]$abc[r]
  elif (( n - i == 0 )); then
    ch=$s[i]; a=$(( #ch ))
    t=$(( (a & 255) << 16 ))
    p=$(( (t >> 18) + 1 )); q=$(( (t >> 12 & 63) + 1 ))
    out+=$abc[p]$abc[q]
  fi
  REPLY=$out$cut
}

# Sets REPLY to $1 with every byte outside the unreserved set percent-encoded.
__console_urlencode() {
  emulate -L zsh
  setopt no_multibyte
  local s=$1 out= ch hex
  integer n=$#s i a
  for (( i = 1; i <= n; i++ )); do
    ch=$s[i]
    if [[ $ch == [a-zA-Z0-9/._~-] ]]; then
      out+=$ch
    else
      a=$(( #ch ))
      hex=$(( [##16] a & 255 ))
      if (( (a & 255) < 16 )); then hex=0$hex; fi
      out+=%$hex
    fi
  done
  REPLY=$out
}

# Output start. zsh passes the command line as the user typed it; the argument is empty when
# the history mechanism is off, and then no command line is claimed.
__console_preexec() {
  emulate -L zsh
  __console_running=1
  if [[ -z $__console_nonce ]]; then
    __console_mark '' "133;C;aid=$$"
  elif [[ -n $1 ]]; then
    __console_encode "$1"
    __console_mark "X;$REPLY"
  else
    __console_mark X
  fi
}

# First precmd hook: command end, working directory, prompt start.
__console_precmd() {
  local ret=$?
  emulate -L zsh
  if [[ -n $__console_running ]]; then
    __console_running=
    __console_mark "E;$ret" "133;D;$ret;aid=$$"
  fi
  if [[ -n $__console_nonce ]]; then
    __console_encode "$PWD"
    if [[ $REPLY != *';t' ]]; then __console_mark "W;$REPLY"; fi
  else
    __console_urlencode "$PWD"
    __console_mark '' "7;file://${HOST-}$REPLY"
  fi
  __console_mark P "133;A;aid=$$"
  return ret
}

# Input start: runs when the line editor takes over, after the prompt has been drawn. The
# marker is written directly, so PS1 never holds it (PS1 may be exported, and it is listed
# by `set`).
__console_line_init() {
  emulate -L zsh
  __console_mark I "133;B;aid=$$"
}

# Looks at the session nonce: the shell variable the .zshenv shim set after its hello, not
# exported, and with a value that listings do not show (typeset -H). It is never taken from
# the environment: a variable of that name that is exported came from a parent process and is
# dropped, so a nested shell cannot speak with an inherited nonce.
__console_adopt_nonce() {
  emulate -L zsh
  if (( ${+__console_nonce} )) && [[ ${(t)__console_nonce} == *export* ]]; then
    unset __console_nonce
  fi
  if [[ -z ${__console_nonce-} || $__console_nonce == *[^0-9a-f]* ]]; then
    typeset -g __console_nonce=
  fi
  typeset -g +x -H __console_nonce
}

__console_adopt_nonce
if [[ -z ${__console_loaded-} ]]; then
  typeset -g __console_loaded=1 __console_running=
  typeset -ga precmd_functions preexec_functions
  precmd_functions=(__console_precmd $precmd_functions)
  preexec_functions+=(__console_preexec)
  # add-zle-hook-widget (zsh 5.3 and later) chains to widgets the user has. Without it there
  # is no input-start marker; prompt start and output start still frame the input.
  autoload -Uz add-zle-hook-widget 2>/dev/null
  add-zle-hook-widget line-init __console_line_init 2>/dev/null
fi
