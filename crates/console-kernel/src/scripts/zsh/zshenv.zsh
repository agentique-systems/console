# Console kernel for zsh, file 1 of 4: $ZDOTDIR/.zshenv (spec 4.4: a ZDOTDIR wrapper that
# chains to the user's files). Written for Console. Licence: MIT OR Apache-2.0.
#
# Console starts zsh with ZDOTDIR pointing at this directory. Each of the four files here
# loads the user's own file of the same name from the user's ZDOTDIR (or $HOME) and keeps
# ZDOTDIR on this directory, so that zsh comes back for the next one; the kernel restores the
# user's ZDOTDIR at the first prompt. This first file also opens the kernel channel before any
# user file runs, as close-on-exec descriptors, so that nothing the user's files or later
# commands start inherits it. Everything defined here starts with __ck_.

__ck_zdotdir=$ZDOTDIR
if (( ${+CONSOLE_KERNEL_ZDOTDIR} )); then
  __ck_user_zdotdir=$CONSOLE_KERNEL_ZDOTDIR
  __ck_user_zdotdir_set=1
else
  __ck_user_zdotdir=$HOME
  __ck_user_zdotdir_set=
fi
__ck_channel=${CONSOLE_KERNEL_CHANNEL-}
unset CONSOLE_KERNEL_ZDOTDIR CONSOLE_KERNEL_CHANNEL

__ck_hello_token=
if [[ -o interactive && $__ck_channel =~ '^([0-9]+),([0-9]+)$' ]] && zmodload zsh/system 2>/dev/null; then
  __ck_from=$match[1] __ck_to=$match[2]
  if sysopen -r -o cloexec -u __ck_in /dev/fd/$__ck_from && sysopen -w -o cloexec -u __ck_out /dev/fd/$__ck_to; then
    exec {__ck_from}<&- {__ck_to}>&-
    if IFS= read -r -u $__ck_in __ck_line && [[ $__ck_line =~ '^init ([0-9a-f]{32})$' ]]; then
      __ck_hello_token=$match[1]
    fi
  fi
  unset __ck_from __ck_to __ck_line
fi
unset __ck_channel

# Loads the user's file $1 with the user's ZDOTDIR, and keeps what the user's files make of it.
__ck_chain() {
  ZDOTDIR=$__ck_user_zdotdir
  if [[ -r $ZDOTDIR/$1 ]]; then builtin source $ZDOTDIR/$1; fi
  __ck_user_zdotdir=$ZDOTDIR
  ZDOTDIR=$__ck_zdotdir
}

__ck_chain .zshenv
