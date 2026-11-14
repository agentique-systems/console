# Console launch shim for zsh, installed as .zshenv (spec 5.4: wrapper ZDOTDIR that chains to
# the user's; ADR-008 Amendment B: rekey at hello). Written for Console.
# Licence: MIT OR Apache-2.0.
#
# zsh reads .zshenv, .zprofile, .zshrc and .zlogin from ZDOTDIR. Console points ZDOTDIR at a
# directory that holds four shims. Each shim puts the user's ZDOTDIR back, sources the user's
# file of the same name, and points ZDOTDIR here again only until the next shim has run. The
# last shim leaves the user's ZDOTDIR in place.

# The bootstrap token leaves the environment first, before any user file runs: nothing those
# files start can inherit it. What ran before this file (/etc/zshenv and the programs it
# started) had it in its environment. That is why it is good for one hello and nothing else:
# the session nonce is made below, inside this shell.
__console_token=${CONSOLE_BOOTSTRAP_TOKEN-}
unset CONSOLE_BOOTSTRAP_TOKEN
# A switch for tests: "none" stands for a system without a cryptographic random source.
__console_source=${CONSOLE_REKEY_SOURCE-}
unset CONSOLE_REKEY_SOURCE
__console_dir=$ZDOTDIR

# Sets REPLY to 128 bits from /dev/urandom as 32 hex digits, or to nothing when it cannot be
# read. zsh has no cryptographic generator of its own, and RANDOM, the clock and process ids
# are never used: without a source there is no nonce, and the session stays unverified. One
# bounded read of sixteen bytes, by the shell itself.
__console_random() {
  emulate -L zsh
  setopt no_multibyte
  local raw= ch hex= digits=0123456789abcdef
  integer i a p q
  REPLY=
  [[ $__console_source != none && -r /dev/urandom ]] || return 0
  # -u 0 with the redirection: without -u, read -k reads from the terminal.
  read -r -k 16 -u 0 raw </dev/urandom 2>/dev/null || return 0
  (( $#raw == 16 )) || return 0
  for (( i = 1; i <= 16; i++ )); do
    ch=$raw[i]
    a=$(( #ch & 255 ))
    p=$(( a / 16 + 1 )); q=$(( a % 16 + 1 ))
    hex+=$digits[p]$digits[q]
  done
  # 32 hex digits, not all of them zero, and not the token.
  if [[ $#hex -eq 32 && $hex != *[^0-9a-f]* && $hex == *[^0]* && $hex != $__console_token ]]; then
    REPLY=$hex
  fi
}

# Rekey at hello, before any user file, and only in a shell that will read its startup files:
# the hello is authenticated by the token and announces the nonce; every later marker carries
# the nonce. The nonce is a shell variable, not exported, and hidden from listings.
typeset -g __console_nonce=
if [[ -o interactive && -o rcs && $#__console_token -eq 32 && $__console_token != *[^0-9a-f]* ]]; then
  __console_random
  if [[ -n $REPLY ]]; then
    builtin print -rn -- $'\e]7711;'"$__console_token;H;zsh;$$;__CONSOLE_INTEGRATION_VERSION__;full;n=$REPLY"$'\e\\'
    __console_nonce=$REPLY
  else
    # No cryptographic source, so no nonce. The token is spent all the same, on a hello
    # without a nonce: Console then trusts nothing on this channel, and nobody who inherited
    # the token can use it. The session goes on reporting on the open channel.
    builtin print -rn -- $'\e]7711;'"$__console_token;H;zsh;$$;__CONSOLE_INTEGRATION_VERSION__;none"$'\e\\'
  fi
  REPLY=
fi
typeset -g +x -H __console_nonce
unset __console_token __console_source
unfunction __console_random

# Puts the user's ZDOTDIR back (value, or unset), exported as the user had it.
__console_zd_user() {
  emulate -L zsh
  if (( __console_zd_set )); then
    ZDOTDIR=$__console_zd
    if (( __console_zd_exp )); then typeset -gx ZDOTDIR; fi
  else
    unset ZDOTDIR
  fi
}

# Remembers the user's ZDOTDIR and points it at the shim directory, not exported, so that zsh
# finds the next shim and no child process sees the shim directory.
__console_zd_ours() {
  emulate -L zsh
  __console_zd_set=${+ZDOTDIR}
  __console_zd=${ZDOTDIR-}
  __console_zd_exp=0
  if (( __console_zd_set )); then
    if [[ ${(t)ZDOTDIR} == *export* ]]; then __console_zd_exp=1; fi
    typeset -g +x ZDOTDIR
  fi
  ZDOTDIR=$__console_dir
}

# Removes what the shims defined. The nonce variable stays for the integration to use.
__console_zd_done() {
  emulate -L zsh
  unfunction __console_zd_user __console_zd_ours __console_zd_done
  unset __console_dir __console_zd __console_zd_set __console_zd_exp
}

# The user's own ZDOTDIR as it was before Console replaced it.
__console_zd_set=${+CONSOLE_USER_ZDOTDIR}
__console_zd=${CONSOLE_USER_ZDOTDIR-}
__console_zd_exp=1
unset CONSOLE_USER_ZDOTDIR
__console_zd_user

if [[ -r ${ZDOTDIR:-$HOME}/.zshenv ]]; then source "${ZDOTDIR:-$HOME}/.zshenv"; fi

if [[ -o interactive && -o rcs ]]; then
  __console_zd_ours
else
  # No further startup file will be read: nothing to integrate.
  __console_zd_done
  unset __console_nonce
fi
