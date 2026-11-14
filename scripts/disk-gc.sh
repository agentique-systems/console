#!/usr/bin/env bash
# Reclaims disk safely. Never touches source code or unmerged work.
set -uo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
# shellcheck disable=SC1090
[[ -f "$ROOT/.console-dev/env" ]] && source "$ROOT/.console-dev/env"
CACHE="${CONSOLE_DEV_CACHE:-$HOME/.cache/console-dev}"
df_gb() { echo $(( $(df -Pk "$CACHE" | awk 'NR==2 {print $4}') / 1024 / 1024 )); }
echo "free before: $(df_gb)GB"

# 1. Prune git worktree metadata for deleted dirs; list worktrees whose branch is merged into main.
git -C "$ROOT" worktree prune
git -C "$ROOT" worktree list --porcelain | awk '/^worktree /{w=$2} /^branch /{print w" "$2}' | while read -r wt br; do
  b="${br#refs/heads/}"
  [[ "$wt" == "$ROOT" || "$b" == "main" ]] && continue
  if git -C "$ROOT" merge-base --is-ancestor "$b" main 2>/dev/null && [[ -z "$(git -C "$wt" status --porcelain 2>/dev/null)" ]]; then
    echo "removing merged, clean worktree: $wt ($b)"
    git -C "$ROOT" worktree remove "$wt" && git -C "$ROOT" branch -d "$b" >/dev/null
  fi
done

# 2. Incremental caches in idle slots; local target/ dirs that bypassed cargo-slot.
for t in "$CACHE"/target-slot-*; do
  [[ -d "$t" ]] || continue
  n="${t##*-}"
  if [[ -d "$CACHE/locks/slot-$n.d" ]]; then echo "slot $n busy - skipped"; continue; fi
  find "$t" -maxdepth 3 -type d -name incremental -prune -exec rm -rf {} + 2>/dev/null
done
find "$ROOT" -maxdepth 4 -type d -name target -path '*/target' -not -path "$CACHE/*" -prune -exec rm -rf {} + 2>/dev/null

# 3. Cargo registry extracted sources are re-extractable from the .crate cache.
rm -rf "${CARGO_HOME:-$HOME/.cargo}/registry/src" 2>/dev/null

# 4. Old fuzz corpora artifacts / bench outputs beyond baselines.
find "$ROOT" -type d -path '*/fuzz/artifacts' -prune -exec rm -rf {} + 2>/dev/null
echo "free after: $(df_gb)GB"
if [[ -d "$CACHE" ]]; then du -sh "$CACHE"/target-slot-* 2>/dev/null; fi
