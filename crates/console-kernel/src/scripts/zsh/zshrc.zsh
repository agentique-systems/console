# Console kernel for zsh, file 3 of 4: $ZDOTDIR/.zshrc (interactive shells). Loads the user's
# .zshrc, then installs the kernel loop. Written for Console. Licence: MIT OR Apache-2.0.
#
# zsh has no hook that runs at the top level, so the loop drives zsh's own line reader: the
# zle-line-init widget, which runs when zsh starts reading a command line, waits for the next
# Run on the channel, puts its text into the buffer and accepts it. zsh then executes the line
# exactly as a typed one (global scope, aliases, history expansion and history). Keys are
# never read from the terminal for it. The widget writes the start marker just before it
# accepts the line (ZLE's display of that line is the first output of the run); the last
# precmd function writes the end marker with the status. The prompt is kept empty. Ctrl-C ends
# the command; zsh goes back to its read loop, and the widget waits for the next Run. When the
# channel ends (the host gave up on the kernel and runs the session at Raw level, spec 4.2),
# the widget puts the user's prompt, hooks, widgets, and options back and returns: from then
# on zsh is an ordinary interactive zsh (__ck_release).

__ck_chain .zshrc

if [[ -n $__ck_hello_token ]]; then
  # One line to the host. A channel the host has closed takes nothing (SIGPIPE is ignored
  # here); the read that follows finds its end.
  __ck_send() {
    setopt localoptions localtraps
    trap '' PIPE
    print -r -u $__ck_out -- "$1" 2>/dev/null
  }

  # REPLY: $1 as a text field, with the bytes percent-encoded that the framing needs encoded.
  __ck_enc() {
    local s=$1
    s=${s//\%/%25}
    s=${s// /%20}
    s=${s//$'\n'/%0A}
    s=${s//$'\r'/%0D}
    s=${s//$'\t'/%09}
    REPLY="=$s"
  }

  # REPLY: the text of the text field $1 (every %XX as its byte).
  __ck_dec() {
    setopt localoptions extendedglob nomultibyte
    local s=${1#=}
    REPLY=${s//(#b)%([[:xdigit:]](#c2))/${(#):-0x$match[1]}}
  }

  # Keeps the prompt empty and this function the last of the precmd functions, then ends the
  # run in progress (or says hello the first time).
  __ck_precmd() {
    local s=$?
    # A token assigned under allexport would be exported to every program (spec 4.4 item 8).
    setopt localoptions noallexport
    # The user's prompt is kept for render-prompt; the kernel's own (an empty escape, told
    # apart from a prompt the user set to '') is never taken for it.
    if [[ $PS1 != '%{%}' ]]; then __ck_user_ps1=$PS1; fi
    if [[ ${RPS1-} != '%{%}' ]]; then __ck_user_rps1=${RPS1-}; fi
    PS1='%{%}' PS2='' RPS1='%{%}' RPROMPT='%{%}'
    if [[ ${precmd_functions[-1]-} != __ck_precmd ]]; then
      precmd_functions=(${precmd_functions:#__ck_precmd} __ck_precmd)
    fi
    # The output marker comes before the user's preexec output: this function first.
    if [[ ${preexec_functions[1]-} != __ck_preexec ]]; then
      preexec_functions=(__ck_preexec ${preexec_functions:#__ck_preexec})
    fi
    # A run may define its own zle-line-init (a framework reloaded): the loop takes it back,
    # and zle-line-finish too (the user's is still called, from the kernel's).
    if [[ ${widgets[zle-line-init]-} != user:__ck_line_init ]]; then
      zle -N zle-line-init __ck_line_init
    fi
    __ck_take_line_finish
    if [[ -n $__ck_running ]]; then
      # The end marker first, the state last: Ctrl-C half-way leaves the run to the next call.
      print -rn -- $'\e]7711;E;'"$__ck_run_id;$__ck_run_token;$s"$'\e\\'
      __ck_enc "$PWD"
      __ck_send "finished $__ck_run_id $s $REPLY"
      __ck_running=
    elif [[ -z $__ck_said_hello ]]; then
      __ck_said_hello=1
      if [[ -n $__ck_user_zdotdir_set || $__ck_user_zdotdir != $HOME ]]; then
        export ZDOTDIR=$__ck_user_zdotdir
      else
        unset ZDOTDIR
      fi
      __ck_enc "$ZSH_VERSION"
      __ck_send "hello k0 zsh $REPLY full complete,add-history,render-prompt $$"
      print -rn -- $'\e]7711;H;'"$__ck_hello_token"$'\e\\'
    fi
  }

  # The kernel loop's read step. A Run's start marker is written here, before ZLE draws the
  # accepted line: ZLE always displays the line it accepts (there is no way to keep it from
  # drawing it), so that display belongs to the run, as the first bytes of its output, and
  # nothing is left between runs. Type-ahead is dropped and counted just before (spec 4.4
  # item 4). The run ends in the last precmd function.
  __ck_line_init() {
    # SIGINT is ignored while the kernel waits and works here (restored when the widget
    # returns): a late Ctrl-C must not cut it off between taking a Run and accepting it.
    setopt localoptions noallexport localtraps
    # An interrupt in a completion must not break this loop (__ck_complete).
    setopt localloops 2>/dev/null
    trap '' INT
    local line junk n
    local -a f
    if [[ -n $__ck_running ]]; then
      # A run is still in progress, yet zsh asks for a line: its text was incomplete (an open
      # block, quote, or here-document). precmd ends every run that ran, so nothing else
      # brings zsh back here first. zsh would append the next run to it: end that run here,
      # status 1, and throw the buffer away (send-break returns to a new command line, which
      # runs this widget again).
      print -rn -- $'\e]7711;O;'"$__ck_run_id;$__ck_run_token"$'\e\\'
      print -r -- 'zsh: incomplete input'
      print -rn -- $'\e]7711;E;'"$__ck_run_id;$__ck_run_token;1"$'\e\\'
      __ck_enc "$PWD"
      __ck_send "finished $__ck_run_id 1 $REPLY"
      __ck_running=
      zle .send-break
      return
    fi
    __ck_enc "$PWD"
    __ck_send "ready $REPLY"
    while IFS= read -r -u $__ck_in line; do
      f=(${(s: :)line})
      case ${f[1]-} in
        run)
          [[ ${f[2]-} =~ '^[0-9a-f-]{36}$' && ${f[3]-} =~ '^[0-9a-f]{32}$' && ${f[4]-} == '='* ]] || continue
          __ck_run_id=$f[2] __ck_run_token=$f[3]
          typeset +x __ck_run_id __ck_run_token
          __ck_dec "$f[4]"
          if [[ $REPLY != *[^[:space:]]* ]]; then
            # Empty text: zsh would run nothing and call no hook. The run ends here, status 0.
            print -rn -- $'\e]7711;S;'"$__ck_run_id;$__ck_run_token;0"$'\e\\'
            print -rn -- $'\e]7711;E;'"$__ck_run_id;$__ck_run_token;0"$'\e\\'
            __ck_enc "$PWD"
            __ck_send "finished $__ck_run_id 0 $REPLY"
            __ck_send "ready $REPLY"
            continue
          fi
          BUFFER=$REPLY
          CURSOR=$#BUFFER
          # ZLE may already hold typed keys in its own buffer (a select on the terminal does
          # not see those), and it would run them after this line: `read -k` takes them from
          # ZLE. PENDING (ZLE's count of bytes waiting) guards it, because `read -t 0 -k` costs
          # about 10 ms inside ZLE when nothing waits.
          n=0
          () {
            setopt localoptions nomultibyte
            while (( PENDING > 0 )) && read -r -s -k 1 junk; do
              (( n += ${#junk} ))
            done
          }
          __ck_running=1
          print -rn -- $'\e]7711;S;'"$__ck_run_id;$__ck_run_token;$n"$'\e\\'
          zle .accept-line
          return
          ;;
        add-history)
          __ck_dec "${f[2]-=}"
          print -s -- "$REPLY"
          ;;
        render-prompt)
          __ck_enc "${(%)__ck_user_ps1}"
          __ck_send "prompt ${f[2]-0} $REPLY"
          ;;
        complete)
          # Its standard error: LOCAL_LOOPS's warning when an interrupt's `break` is cancelled.
          __ck_complete "${f[2]-0}" "${f[3]-=}" "${f[4]-=}" 2>/dev/null
          if [[ -n ${__ck_interrupted-} ]]; then
            # Abandoned: `ready` again, without an answer.
            __ck_interrupted=
            __ck_enc "$PWD"
            __ck_send "ready $REPLY"
          fi
          ;;
        is-complete)
          __ck_send "completeness ${f[2]-0} unknown"
          ;;
      esac
    done
    # The channel has ended: the host gave up on the kernel, or is gone.
    __ck_release
  }

  # Makes zsh an ordinary interactive zsh again, from within the zle-line-init widget: the
  # channel's descriptors close, the user's prompts, hooks, widgets, and parameters come back,
  # and the prompt is drawn; ZLE then reads the line from the terminal. Options changed here
  # would be undone when the widget returns (localoptions): the first precmd puts them back.
  __ck_release() {
    exec {__ck_in}<&- {__ck_out}>&-
    precmd_functions=(__ck_options_back ${precmd_functions:#(__ck_precmd|__ck_histverify_back)})
    preexec_functions=(${preexec_functions:#__ck_preexec})
    PS1=$__ck_user_ps1 PS2=$__ck_user_ps2 RPS1=$__ck_user_rps1
    if (( ${+__ck_user_eol_mark} )); then PROMPT_EOL_MARK=$__ck_user_eol_mark; else unset PROMPT_EOL_MARK; fi
    if (( ${+__ck_user_bracketed_paste} )); then zle_bracketed_paste=("${__ck_user_bracketed_paste[@]}"); fi
    if [[ -n $__ck_user_line_finish ]]; then
      zle -A $__ck_user_line_finish zle-line-finish
    else
      zle -N zle-line-finish __ck_released_widget
    fi
    if [[ -n ${widgets[__ck_user_zle_line_init]-} ]]; then
      zle -A __ck_user_zle_line_init zle-line-init
      zle __ck_user_zle_line_init
    else
      zle -N zle-line-init __ck_released_widget
    fi
    zle reset-prompt
  }

  # What a widget the user did not have does once the kernel has let go: nothing.
  __ck_released_widget() {
    :
  }

  # Spec 4.8: answers `complete` with zsh's own completion system (compsys), as Tab on the
  # same line would: the text goes into ZLE's buffer, the kernel's completion widget runs
  # compsys with every match it adds captured (__ck_compadd), and the buffer is emptied again.
  # Nothing is drawn between runs: the widget inserts nothing, lists nothing, and rings no
  # bell. A shell whose startup files did not initialise compsys gets it at its first request
  # (compinit without a dump file; insecure directories are left out silently, never asked
  # about). Called from the zle-line-init widget, between runs; programs that completion
  # functions start get no channel (its descriptors are close-on-exec).
  #
  # Ctrl-C (the host withdrawing a run held behind the completion, engine_full) abandons it.
  # The loop ignores SIGINT (`trap '' INT`), and programs inherit an ignored signal: an `ssh` to
  # a host that does not answer (Tab on `scp host:`) could not be stopped. So while compsys runs
  # SIGINT has a trap of its own: the programs it starts get the default SIGINT (a caught
  # signal is reset at exec), the trap notes the interrupt and has zsh abandon the completion
  # code (a trap function's non-zero status), the always block takes the interrupt back (zsh
  # survives), and the loop says `ready` instead of an answer (the host answers the question
  # `busy`): there, because the interrupt's `break` of every loop may skip the rest of this
  # function; LOCAL_LOOPS, set in the loop's function, cancels that break when this returns.
  # A program that runs as a job of its own (a plain command, not a substitution) gets the
  # SIGINT alone: its end stops the completion function, ZLE's completion takes the interrupt
  # itself, and the answer has no matches (seen with zsh 5.9).
  __ck_complete() {
    setopt localoptions localtraps nobeep nolistbeep noallexport
    local req=$1 before after item reply
    __ck_dec "$2"; before=$REPLY
    __ck_dec "$3"; after=$REPLY
    typeset -g __ck_replaced= __ck_interrupted=
    typeset -ga __ck_items
    __ck_items=()
    {
      TRAPINT() {
        __ck_interrupted=1
        return $(( 128 + $1 ))
      }
      if (( ! ${+_comps} )); then
        autoload -Uz compinit && compinit -D -i >/dev/null 2>&1
      fi
      if (( ${+_comps} )); then
        BUFFER=$before$after
        CURSOR=$#before
        zle __ck_complete_widget >/dev/null 2>&1
      fi
    } always {
      trap '' INT
      BUFFER= CURSOR=0
      if (( TRY_BLOCK_INTERRUPT )); then
        __ck_interrupted=1
        TRY_BLOCK_INTERRUPT=0
      fi
    }
    if [[ -n $__ck_interrupted ]]; then
      __ck_items=()
      return 0
    fi
    __ck_enc "$__ck_replaced"
    reply="completions $req $REPLY"
    for item in "${(@u)__ck_items}"; do
      __ck_enc "$item"
      reply+=" $REPLY"
    done
    __ck_items=()
    __ck_send "$reply"
  }

  # The completion widget's function: compsys (_main_complete) with compadd captured, then
  # no insertion and no list. What each match replaces is the current word up to the cursor.
  __ck_completer() {
    __ck_replaced=$IPREFIX$PREFIX
    local had=${+functions[compadd]} saved=${functions[compadd]-}
    functions[compadd]=${functions[__ck_compadd]}
    {
      _main_complete
    } always {
      if (( had )); then functions[compadd]=$saved; else unfunction compadd; fi
    }
    compstate[insert]=''
    compstate[list]=''
  }

  # compadd while __ck_completer runs: the matches a call adds, as zsh would insert them in
  # place of the current word (its ignored prefix, the -i, -P and -p prefixes, the match quoted
  # unless -Q), go to __ck_items; then the call adds them as usual, so that compsys sees them as
  # matches. Calls that only ask (-O, -A, -D) pass through.
  __ck_compadd() {
    local -A __ck_o
    local -a __ck_hits
    zparseopts -E -A __ck_o P: p: i: I: S: s: W: J: V: X: x: d: r: R: F: M: E: O: A: D: o:: \
      a k f e q Q n U C l 1 2
    if (( ${+__ck_o[-O]} + ${+__ck_o[-A]} + ${+__ck_o[-D]} )); then
      builtin compadd "$@"
      return
    fi
    builtin compadd -O __ck_hits "$@"
    local w
    for w in "${__ck_hits[@]}"; do
      (( ${+__ck_o[-Q]} )) || w=${(q)w}
      __ck_items+=("$IPREFIX${__ck_o[-i]-}${__ck_o[-P]-}${__ck_o[-p]-}$w")
    done
    builtin compadd "$@"
  }

  # The first precmd after __ck_release: the options the kernel changed, as the user had them.
  __ck_options_back() {
    precmd_functions=(${precmd_functions:#__ck_options_back})
    __ck_histverify_back
    if [[ -n $__ck_user_promptsp ]]; then setopt PROMPT_SP; fi
    if [[ -n $__ck_user_promptcr ]]; then setopt PROMPT_CR; fi
  }

  # The run's own output starts here, after ZLE's display of the accepted line (k0 output
  # marker; the host shows that display as the command, not as output).
  __ck_preexec() {
    [[ $__ck_running == 1 ]] || return 0
    __ck_running=2
    print -rn -- $'\e]7711;O;'"$__ck_run_id;$__ck_run_token"$'\e\\'
  }

  # HIST_VERIFY (oh-my-zsh sets it) would put a run with a history expansion (`!!`) back into
  # the line editor instead of running it. It is off from the moment the line is accepted
  # (zle-line-finish runs before zsh expands the line) to the next prompt, where the first
  # precmd function puts the user's setting back. Neither function uses localoptions, so the
  # change stays (the kernel's other functions restore every option they change).
  __ck_line_finish() {
    # The user's widget may itself call this one (a framework that was loaded again, or
    # add-zle-hook-widget, wraps the widget it found, which was this one): once per call.
    (( ${__ck_in_finish:-0} )) && return 0
    local __ck_in_finish=1
    if [[ -n $__ck_running && -o histverify ]]; then
      __ck_histverify=1
      unsetopt histverify
    fi
    if [[ -n $__ck_user_line_finish ]]; then
      zle "$__ck_user_line_finish" -- "$@"
    fi
  }
  __ck_histverify_back() {
    if [[ -n $__ck_histverify ]]; then
      __ck_histverify=
      setopt histverify
    fi
  }
  # Makes zle-line-finish the kernel's, keeping a user's widget of that name to call.
  __ck_take_line_finish() {
    local current=${widgets[zle-line-finish]-}
    [[ $current == user:__ck_line_finish ]] && return 0
    __ck_user_line_finish=
    if [[ -n $current ]]; then
      zle -A zle-line-finish __ck_user_zle_line_finish
      __ck_user_line_finish=__ck_user_zle_line_finish
    fi
    zle -N zle-line-finish __ck_line_finish
  }

  zmodload zsh/zleparameter 2>/dev/null
  zmodload zsh/parameter 2>/dev/null
  zle -C __ck_complete_widget complete-word __ck_completer
  precmd_functions=(__ck_histverify_back ${precmd_functions:#(__ck_precmd|__ck_histverify_back)} __ck_precmd)
  preexec_functions=(__ck_preexec ${preexec_functions:#__ck_preexec})
  # What the kernel changes, as the user's files left it, for __ck_release.
  __ck_user_ps1=$PS1 __ck_user_ps2=$PS2 __ck_user_rps1=${RPS1-}
  __ck_user_promptsp= __ck_user_promptcr=
  if [[ -o PROMPT_SP ]]; then __ck_user_promptsp=1; fi
  if [[ -o PROMPT_CR ]]; then __ck_user_promptcr=1; fi
  if (( ${+PROMPT_EOL_MARK} )); then __ck_user_eol_mark=$PROMPT_EOL_MARK; fi
  if (( ${+zle_bracketed_paste} )); then __ck_user_bracketed_paste=("${zle_bracketed_paste[@]}"); fi
  if [[ -n ${widgets[zle-line-init]-} ]]; then zle -A zle-line-init __ck_user_zle_line_init; fi
  zle -N zle-line-init __ck_line_init
  __ck_histverify=
  __ck_take_line_finish
  unsetopt PROMPT_SP PROMPT_CR 2>/dev/null
  PROMPT_EOL_MARK=''
  unset zle_bracketed_paste
  __ck_running=
  __ck_said_hello=
fi
