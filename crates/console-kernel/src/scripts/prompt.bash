# Console's Prompt-level integration for bash on a Windows host: Git Bash, MSYS2, Cygwin
# (spec 4.2, ADR-102). Written for Console. Licence: MIT OR Apache-2.0.
#
# MSYS2 cannot open the kernel channel's inherited handles (K.md), so this bash runs at Prompt
# level: Console types each run into readline (one bracketed paste, then Enter) and finds the
# run's boundaries from markers that the prompt writes into the terminal. They are
# Console-private OSC 7711 sequences with no per-run token, so the boundaries they make are
# unverified (spec 4.9). Each carries NONCE, a random value made here for the session and kept
# in shell variables that are never exported (PS1 and PS0 only name them): a program the shell
# starts cannot know it, and a marker without it (printed by a program, or found in a file) is
# no boundary for Console:
#
#   A;STATUS;DISCARDED;NONCE  first in PS1: the line before ended with STATUS ($?), and
#                             DISCARDED bytes of terminal input nobody read were dropped (spec
#                             4.4 item 4), so that they never join the next run's text
#   B;NONCE                   last in PS1: what follows is the echo of typed text
#   C;NONCE                   first in PS0, once readline has accepted a line: it executes from
#                             here
#
# and the directory as OSC 9;9 (a Windows path from cygpath, which runs only after the
# directory changed) right after A. A is part of PS1, so that the time bash takes to expand
# the user's prompt (command substitutions such as __git_ps1) lies before it: between A and B
# is only the prompt as readline draws it.
#
# Console starts bash as `bash --rcfile <this file> -i`; bash reads this file instead of
# ~/.bashrc. It loads the user's startup files as bash would (a login shell's when
# CONSOLE_KERNEL_LOGIN is 1: bash ignores --rcfile for a login shell), then wraps
# PROMPT_COMMAND (first: keep $?; last: drop type-ahead, make A, and put A first and B last in
# PS1 and C first in PS0, also after a run or a prompt framework set them), turns promptvars
# (which A in PS1 needs) and bracketed paste on. The console's code page is set to UTF-8 once
# (spec 5.8 item 4: only a program attached to the console can set it; a run that changes it
# leaves it changed). Everything defined here starts with __ck_.

# Aliases are expanded when a function is defined: off while this file defines functions.
if \builtin shopt -q expand_aliases; then __ck_aliases=1; else __ck_aliases=; fi
\builtin shopt -u expand_aliases

__ck_login=${CONSOLE_KERNEL_LOGIN-}
\builtin unset CONSOLE_KERNEL_LOGIN
# Neither exported (allexport, also from an inherited SHELLOPTS) nor traced (xtrace) while the
# nonce and the markers are made; both come back before the user's files run.
__ck_set=$-
\builtin set +a +x
# 128 bits: SRANDOM (bash 5.1 and later) comes from the system's random source.
if [[ -n ${SRANDOM-} ]]; then
  \builtin printf -v __ck_nonce '%08x%08x%08x%08x' "$SRANDOM" "$SRANDOM" "$SRANDOM" "$SRANDOM"
else
  __ck_nonce=$(od -An -N16 -tx1 /dev/urandom 2>/dev/null)
  __ck_nonce=${__ck_nonce//[!0-9a-f]/}
fi
__ck_status=0
__ck_a=
__ck_b=$'\e]7711;B;'$__ck_nonce$'\e\\'
__ck_c=$'\e]7711;C;'$__ck_nonce$'\e\\'
# PS1 and PS0 name the markers instead of holding them (promptvars expands them), so that the
# nonce is not in PS1 or PS0 when a startup file exported them.
__ck_prefix='\[${__ck_a}\]'
__ck_input='\[${__ck_b}\]'
__ck_execute='${__ck_c}'
# The directory as a Windows path, and the $PWD it is for: cygpath runs only after a cd.
__ck_dir=
__ck_dir_of=

# First in PROMPT_COMMAND: keeps the status of the line before, and gives it back as $? to the
# user's own entries (not under errexit, where a failing status would end the shell).
__ck_first() {
  __ck_status=$?
  [[ $- == *e* ]] || \builtin return "$__ck_status"
}

# Last in PROMPT_COMMAND: drops terminal input nobody read, makes the prompt marker and the
# directory (A, written by PS1), and puts the markers into PS1 and PS0.
__ck_last() {
  \builtin local - LC_ALL=C junk discarded=0 ps
  # Not under nounset; not under allexport, which would export A; not under xtrace, which would
  # show the nonce in a run's output (`local -` restores all three).
  \builtin set +u +a +x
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
  \builtin printf -v __ck_a '\033]7711;A;%s;%s;%s\033\\' "$__ck_status" "$discarded" "$__ck_nonce"
  if [[ -n $__ck_dir ]]; then __ck_a+=$'\e]9;9;'$__ck_dir$'\e\\'; fi
  \builtin shopt -s promptvars
  ps=${PS1-}
  ps=${ps#"$__ck_prefix"}
  ps=${ps%"$__ck_input"}
  PS1=$__ck_prefix$ps$__ck_input
  ps=${PS0-}
  PS0=$__ck_execute${ps#"$__ck_execute"}
  [[ $- == *e* ]] || \builtin return "$__ck_status"
}

if [[ -n $__ck_aliases ]]; then \builtin shopt -s expand_aliases; fi
\builtin unset __ck_aliases
if [[ $__ck_set == *a* ]]; then \builtin set -a; fi
if [[ $__ck_set == *x* ]]; then \builtin set -x; fi
\builtin unset __ck_set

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
# Never in the environment of a program, also under a startup file's `set -a`.
\builtin declare +x __ck_nonce __ck_a __ck_b __ck_c __ck_prefix __ck_input __ck_execute

if [[ $- == *u* ]]; then __ck_nounset=1; else __ck_nounset=; fi
\builtin set +u
if [[ ${PROMPT_COMMAND@a} == *a* ]]; then
  PROMPT_COMMAND=(__ck_first "${PROMPT_COMMAND[@]}" __ck_last)
else
  PROMPT_COMMAND=$'__ck_first\n'"${PROMPT_COMMAND-}"$'\n__ck_last'
fi
\builtin bind 'set enable-bracketed-paste on' 2>/dev/null
if \builtin command -v chcp.com >/dev/null 2>&1; then
  chcp.com 65001 >/dev/null 2>&1
fi
if [[ -n $__ck_nounset ]]; then \builtin set -u; fi
\builtin unset __ck_nounset
