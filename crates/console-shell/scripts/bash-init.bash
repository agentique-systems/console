# Console launch wrapper for bash (spec 5.4: --init-file wrapper that sources the user's rc
# first). Written for Console. Licence: MIT OR Apache-2.0.
#
# bash reads this file instead of ~/.bashrc. It loads the user's startup files in the order
# bash itself uses, each exactly once; the integration follows below in the same file.
# The system-wide bashrc is not sourced here: a bash built with one reads it by itself before
# this file.

# The nonce leaves the environment before any user file runs, so that nothing those files
# start can inherit it. The integration below picks it up from this shell variable.
__console_nonce_in=${CONSOLE_NONCE-}
\builtin unset CONSOLE_NONCE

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

