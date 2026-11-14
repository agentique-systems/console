# Console launch shim for zsh, installed as .zshenv (spec 5.4: wrapper ZDOTDIR that chains to
# the user's). Written for Console. Licence: MIT OR Apache-2.0.
#
# zsh reads .zshenv, .zprofile, .zshrc and .zlogin from ZDOTDIR. Console points ZDOTDIR at a
# directory that holds four shims. Each shim puts the user's ZDOTDIR back, sources the user's
# file of the same name, and points ZDOTDIR here again only until the next shim has run. The
# last shim leaves the user's ZDOTDIR in place.

# The nonce leaves the environment before any user file runs, so that nothing those files
# start can inherit it. The integration picks it up from this shell variable.
__console_nonce_in=${CONSOLE_NONCE-}
unset CONSOLE_NONCE
__console_dir=$ZDOTDIR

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

# Removes what the shims defined. The nonce variable stays for the integration to consume.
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
  unset __console_nonce_in
fi
