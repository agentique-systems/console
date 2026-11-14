#!/usr/bin/env bash
# PreToolUse(Bash) guard: route heavy cargo commands through scripts/cargo-slot.
# Exit 2 = block and tell Claude why (stderr is fed back).
input="$(cat)"
if command -v jq >/dev/null; then
  cmd="$(printf '%s' "$input" | jq -r '.tool_input.command // empty')"
else
  cmd="$(printf '%s' "$input" | python3 -c 'import json,sys; print(json.load(sys.stdin).get("tool_input",{}).get("command",""))' 2>/dev/null)"
fi
[[ -z "$cmd" ]] && exit 0

# Strip the allowed wrapper invocations, then look for any remaining heavy cargo call.
stripped="$(printf '%s' "$cmd" | sed -E 's#[^[:space:];&|()]*scripts/cargo-slot[^;&|]*##g')"
heavy='(^|[;&|(`[:space:]])cargo([[:space:]]+\+[^[:space:]]+)?[[:space:]]+(build|b|check|c|test|t|run|r|clippy|bench|doc|nextest|fuzz|install|miri|llvm-cov|tarpaulin)([[:space:]]|$)'
if printf '%s' "$stripped" | grep -Eq "$heavy"; then
  echo "BLOCKED by resource policy: run heavy cargo commands via scripts/cargo-slot (e.g. 'scripts/cargo-slot check -p <crate>'). It bounds RAM/disk with shared build slots. See CLAUDE.md 'Resource rules'." >&2
  exit 2
fi
# Never let agents nuke shared caches or slots wholesale.
if printf '%s' "$cmd" | grep -Eq 'rm[[:space:]]+-[a-zA-Z]*r[a-zA-Z]*f?[[:space:]]+[^;&|]*(\.cache/console-dev|\.cargo([[:space:]/]|$)|~/?([[:space:]]|$)|\$HOME([[:space:]/]|$))'; then
  echo "BLOCKED: do not delete shared caches or home directories; use scripts/disk-gc.sh." >&2
  exit 2
fi
exit 0
