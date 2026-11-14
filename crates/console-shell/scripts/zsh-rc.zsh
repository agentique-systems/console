# Console launch shim for zsh, installed as .zshrc. See .zshenv in this directory.
__console_zd_user
# A system zshrc may have derived HISTFILE from ZDOTDIR while it pointed at this directory.
if [[ ${HISTFILE-} == "$__console_dir"/* ]]; then HISTFILE=${ZDOTDIR:-$HOME}/${HISTFILE:t}; fi
if [[ -r ${ZDOTDIR:-$HOME}/.zshrc ]]; then source "${ZDOTDIR:-$HOME}/.zshrc"; fi
if [[ -r $__console_dir/console.zsh ]]; then source "$__console_dir/console.zsh"; fi
if [[ -o login ]]; then
  # .zlogin is still to come.
  __console_zd_ours
else
  __console_zd_done
fi
