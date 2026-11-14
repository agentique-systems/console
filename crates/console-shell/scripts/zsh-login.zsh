# Console launch shim for zsh, installed as .zlogin. See .zshenv in this directory.
__console_zd_user
__console_zd_done
if [[ -r ${ZDOTDIR:-$HOME}/.zlogin ]]; then source "${ZDOTDIR:-$HOME}/.zlogin"; fi
