# Console launch wrapper for bash (spec 5.4: --init-file wrapper that sources the user's rc
# first; ADR-008 Amendment B: rekey at hello). Written for Console. Licence: MIT OR Apache-2.0.
#
# bash reads this file instead of ~/.bashrc. It says hello, then loads the user's startup
# files in the order bash itself uses, each exactly once; the integration follows below in
# the same file. The system-wide bashrc is not sourced here: a bash built with one reads it
# by itself before this file.

# The bootstrap token leaves the environment first, before any user file runs: nothing those
# files start can inherit it. What ran before this file (a system-wide bashrc and the programs
# it started, a launcher) had it in its environment. That is why it is good for one hello and
# nothing else: the session nonce is made below, inside this shell.
__console_token=${CONSOLE_BOOTSTRAP_TOKEN-}
\builtin unset CONSOLE_BOOTSTRAP_TOKEN
# A switch for tests. "none" stands for a system without a cryptographic random source;
# "urandom" makes a newer bash read /dev/urandom as an older one does.
__console_source=${CONSOLE_REKEY_SOURCE-}
\builtin unset CONSOLE_REKEY_SOURCE

# Aliases are expanded when a function is defined. Switch that off while the function below
# is read; the setting is put back before the user's files are loaded.
if \builtin shopt -q expand_aliases; then __console_aliases=1; else __console_aliases=; fi
\builtin shopt -u expand_aliases

# Sets __console_fresh to 128 bits from the system's cryptographic generator as 32 hex
# digits, or to nothing when there is no such source. Never RANDOM, the clock or a process
# id: without a source there is no nonce, and the session stays unverified.
__console_random() {
  builtin local a b c d n i=0 hex= lc
  __console_fresh=
  # bash promises a generator that is not linear only on systems with /dev/urandom or
  # arc4random, so its presence is required for both ways below.
  [[ $__console_source != none && -r /dev/urandom ]] || builtin return 0
  if [[ $__console_source != urandom && -n ${SRANDOM-} ]] &&
    (( BASH_VERSINFO[0] > 5 || (BASH_VERSINFO[0] == 5 && BASH_VERSINFO[1] >= 1) )); then
    # bash 5.1 and later: every read of SRANDOM gives 32 bits from the system's generator.
    a=$SRANDOM b=$SRANDOM c=$SRANDOM d=$SRANDOM
    # A SRANDOM that was unset and set again is an ordinary variable: four equal reads.
    if [[ $a$b$c$d != *[!0-9]* ]] && ! [[ $a == "$b" && $b == "$c" && $c == "$d" ]]; then
      builtin printf -v hex '%08x%08x%08x%08x' "$a" "$b" "$c" "$d"
    fi
  fi
  if [[ -z $hex ]]; then
    # Older bash: sixteen bytes from /dev/urandom, one at a time, without another program.
    if [[ -n ${LC_ALL+x} ]]; then lc=s$LC_ALL; else lc=u; fi
    LC_ALL=C
    while (( i < 16 )); do
      IFS= builtin read -r -d '' -n 1 b <&3 || { hex=; builtin break; }
      # The delimiter is the NUL byte: an empty result is that byte.
      if [[ -z $b ]]; then n=0; else builtin printf -v n %d "'$b"; fi
      builtin printf -v n %02x $(( n & 255 ))
      hex+=$n
      i=$(( i + 1 ))
    done 3</dev/urandom 2>/dev/null
    case $lc in
      s*) LC_ALL=${lc#s} ;;
      u) builtin unset LC_ALL ;;
    esac 2>/dev/null
  fi
  # 32 hex digits, not all of them zero, and not the token.
  if [[ ${#hex} -eq 32 && $hex != *[!0-9a-f]* && $hex == *[!0]* && $hex != "$__console_token" ]]; then
    __console_fresh=$hex
  fi
}

# Rekey at hello, before any user file: the hello is authenticated by the token and announces
# the nonce; every later marker carries the nonce. The level is "full" here; the integration
# corrects it if command lines turn out not to be reportable.
__console_nonce=
__console_hello=
if [[ ${#__console_token} -eq 32 && $__console_token != *[!0-9a-f]* ]]; then
  __console_random
  if [[ -n $__console_fresh ]]; then
    \builtin printf '\033]7711;%s;H;bash;%s;__CONSOLE_INTEGRATION_VERSION__;%s;n=%s\033\\' \
      "$__console_token" "$$" full "$__console_fresh"
    __console_nonce=$__console_fresh
    __console_hello=full
  else
    # No cryptographic source, so no nonce. The token is spent all the same, on a hello
    # without a nonce: Console then trusts nothing on this channel, and nobody who inherited
    # the token can use it. The session goes on reporting on the open channel.
    \builtin printf '\033]7711;%s;H;bash;%s;__CONSOLE_INTEGRATION_VERSION__;none\033\\' \
      "$__console_token" "$$"
  fi
fi
# The nonce is a shell variable and never an environment variable.
\builtin export -n __console_nonce __console_hello
\builtin unset __console_token __console_source __console_fresh
\builtin unset -f __console_random

if [[ -n $__console_aliases ]]; then \builtin shopt -s expand_aliases; fi
\builtin unset __console_aliases

if [[ -n ${CONSOLE_BASH_LOGIN-} ]]; then
  # The session was meant to be a login shell (--login). bash ignores --init-file for login
  # shells, so Console starts a non-login shell and the login files are loaded here.
  \builtin unset CONSOLE_BASH_LOGIN
  if [[ -r /etc/profile ]]; then \builtin source /etc/profile; fi
  if [[ -r ~/.bash_profile ]]; then
    \builtin source ~/.bash_profile
  elif [[ -r ~/.bash_login ]]; then
    \builtin source ~/.bash_login
  elif [[ -r ~/.profile ]]; then
    \builtin source ~/.profile
  fi
  # A login shell runs ~/.bash_logout when it exits.
  if [[ -r ~/.bash_logout && -z $(\builtin trap -p EXIT) ]]; then
    \builtin trap '\builtin source ~/.bash_logout' EXIT
  fi
elif [[ -r ~/.bashrc ]]; then
  \builtin source ~/.bashrc
fi

# Spec 6.6: Windows sessions run with the console code page set to UTF-8 for input and output.
# MSYS2 and Cygwin write Unicode themselves; this is for the native programs they start.
case ${OSTYPE-} in
  msys*|cygwin*) chcp.com 65001 >/dev/null 2>&1 ;;
esac

