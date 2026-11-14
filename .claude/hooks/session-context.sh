#!/usr/bin/env bash
# SessionStart: stdout is added to Claude's context. Keeps resumes after /compact or new sessions grounded.
ROOT="${CLAUDE_PROJECT_DIR:-$(pwd)}"
echo "## Console session context (auto-injected)"
if [[ -f "$ROOT/.console-dev/env" ]]; then
  # shellcheck disable=SC1090
  source "$ROOT/.console-dev/env"
  free=$(( $(df -Pk "${CONSOLE_DEV_CACHE:-$HOME}" | awk 'NR==2 {print $4}') / 1024 / 1024 ))
  echo "Resources: SLOTS=$SLOTS JOBS=$JOBS RAM=${RAM_GB}GB free_disk_now=${free}GB (min ${MIN_FREE_GB}GB). Max concurrent code-writing subagents = WORKERS=${WORKERS:-$SLOTS} (they queue for build slots)."
else
  echo "Resources: not probed yet - run scripts/dev-env-probe.sh first."
fi
if [[ -f "$ROOT/docs/progress/STATUS.md" ]]; then
  echo; echo "### docs/progress/STATUS.md (first 60 lines) - re-read fully + current PLAN before acting"
  head -n 60 "$ROOT/docs/progress/STATUS.md"
fi
wt=$(git -C "$ROOT" worktree list 2>/dev/null | wc -l | tr -d ' ')
echo; echo "Git worktrees present: $wt (remove merged ones; scripts/disk-gc.sh does this safely)."
exit 0
