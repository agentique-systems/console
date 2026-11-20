# Console's Prompt-level integration for bash on a Windows host: Git Bash, MSYS2, Cygwin
# (spec 4.2, ADR-102). Written for Console. Licence: MIT OR Apache-2.0.
#
# MSYS2 cannot open the kernel channel's inherited handles (K.md), so this bash runs at Prompt
# level: Console types each run into readline (one bracketed paste, then Enter) and finds the
# run's boundaries from markers that the prompt writes into the terminal. They are
# Console-private OSC 7711 sequences without a token; any program can print one, so the
# boundaries they make are unverified (spec 4.9):
#
#   A;STATUS;DISCARDED  before every prompt: the line before ended with STATUS ($?), and
#                       DISCARDED bytes of terminal input nobody read were dropped (spec 4.4
#                       item 4), so that they never join the next run's text
#   B                   at the end of PS1: what follows is the echo of typed text
#   C                   first in PS0, once readline has accepted a line: it executes from here
#
# and the directory as OSC 9;9 (a Windows path from cygpath, which runs only after the
# directory changed) right after A.
#
# Console starts bash as `bash --rcfile <this file> -i`; bash reads this file instead of
# ~/.bashrc. It loads the user's startup files as bash would (a login shell's when
# CONSOLE_KERNEL_LOGIN is 1: bash ignores --rcfile for a login shell), then wraps
# PROMPT_COMMAND (first: keep $?; last: write A and the directory, and end PS1 with B, also
# after a prompt framework rewrote PS1), puts C first in PS0, and turns bracketed paste on.
# The console's code page is set to UTF-8 once (spec 5.8 item 4: only a program attached to
# the console can set it; a run that changes it leaves it changed). Everything defined here
# starts with __ck_.

# Aliases are expanded when a function is defined: off while this file defines functions.
if \builtin shopt -q expand_aliases; then __ck_aliases=1; else __ck_aliases=; fi
\builtin shopt -u expand_aliases

__ck_login=${CONSOLE_KERNEL_LOGIN-}
\builtin unset CONSOLE_KERNEL_LOGIN
__ck_status=0
__ck_input='\[\e]7711;B\e\\\]'
__ck_execute='\e]7711;C\e\\'
# The directory as a Windows path, and the $PWD it is for: cygpath runs only after a cd.
__ck_dir=
__ck_dir_of=

# First in PROMPT_COMMAND: keeps the status of the line before, and gives it back as $? to the
# user's own entries (not under errexit, where a failing status would end the shell).
__ck_first() {
  __ck_status=$?
  [[ $- == *e* ]] || \builtin return "$__ck_status"
}

# Last in PROMPT_COMMAND: drops terminal input nobody read, writes the prompt marker and the
# directory, and makes PS1 end with the input marker and PS0 start with the execute marker
# (also after a run or a prompt framework set them).
__ck_last() {
  \builtin local - LC_ALL=C junk discarded=0
  \builtin set +u
  # Under MSYS2 a read with a timeout returns what came before the timeout (often one byte, as
  # the console is read a byte at a time), so this reads on while a read gets anything.
  while :; do
    junk=
    IFS= \builtin read -r -s -N 4096 -t 0.01 junk 2>/dev/null
    discarded=$(( discarded + ${#junk} ))
    [[ -n $junk ]] || \builtin break
  done
  if [[ $PWD != "$__ck_dir_of" ]]; then
    __ck_dir_of=$PWD
    __ck_dir=$(\builtin command cygpath -w -- "$PWD" 2>/dev/null) || __ck_dir=
  fi
  \builtin printf '\033]7711;A;%s;%s\033\\' "$__ck_status" "$discarded"
  if [[ -n $__ck_dir ]]; then \builtin printf '\033]9;9;%s\033\\' "$__ck_dir"; fi
  case $PS1 in
    *"$__ck_input") ;;
    *) PS1=$PS1$__ck_input ;;
  esac
  case ${PS0-} in
    "$__ck_execute"*) ;;
    *) PS0=$__ck_execute${PS0-} ;;
  esac
  [[ $- == *e* ]] || \builtin return "$__ck_status"
}

if [[ -n $__ck_aliases ]]; then \builtin shopt -s expand_aliases; fi
\builtin unset __ck_aliases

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
\builtin unset __ck_login

if [[ $- == *u* ]]; then __ck_nounset=1; else __ck_nounset=; fi
\builtin set +u
if [[ ${PROMPT_COMMAND@a} == *a* ]]; then
  PROMPT_COMMAND=(__ck_first "${PROMPT_COMMAND[@]}" __ck_last)
else
  PROMPT_COMMAND=$'__ck_first\n'"${PROMPT_COMMAND-}"$'\n__ck_last'
fi
PS0=$__ck_execute${PS0-}
\builtin bind 'set enable-bracketed-paste on' 2>/dev/null
if \builtin command -v chcp.com >/dev/null 2>&1; then
  chcp.com 65001 >/dev/null 2>&1
fi
if [[ -n $__ck_nounset ]]; then \builtin set -u; fi
\builtin unset __ck_nounset
