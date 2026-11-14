# Console launch shim for zsh, installed as .zprofile. See .zshenv in this directory.
__console_zd_user
if [[ -r ${ZDOTDIR:-$HOME}/.zprofile ]]; then source "${ZDOTDIR:-$HOME}/.zprofile"; fi
__console_zd_ours
