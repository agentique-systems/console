# The tools of the Linux desktop runs, checked as the runs use them (as root, with the user
# runner): the programs are on the PATH and answer; an X server in memory serves a display that
# xdotool and ImageMagick reach; Mesa's software Vulkan (lavapipe) is a device there; a headless
# sway starts as runner and grim captures it. Every check prints what it printed and, if it
# failed, which check and with what status; the script runs every check and exits 1 if any
# failed. Part of the Linux image bake (`scripts::LINUX_BAKE`), and runnable on its own on a
# builder that has the packages: `bash xtask/src/remote/scripts/linux_desktop_check.sh`.
set +e
set -u
# The checks report failures themselves (in the bake, the bake's trap would report each failing
# command of a check again).
trap - ERR
failed=0
check() {
  local what=$1 out status
  shift
  out=$("$@" 2>&1)
  status=$?
  printf '%s\n' "$out" | sed -n '1,15p'
  if [ "$status" -ne 0 ]; then
    echo "check failed: $what (exit $status)"
    failed=1
  else
    echo "check ok: $what"
  fi
}
check "the desktop programs are on the PATH" sh -c '
  for program in Xvfb xdotool import identify sway swaymsg grim wtype dbus-run-session dbus-send gdbus ibus-daemon vulkaninfo pwsh nvim python3; do
    command -v "$program" || { echo "missing: $program"; exit 1; }
  done'
check "PowerShell answers" pwsh -NoProfile -NonInteractive -Command '$PSVersionTable.PSVersion.ToString()'
check "Neovim answers" nvim --version
check "Python 3 answers" python3 --version
check "sway answers" sway --version
# lavapipe's driver file: lvp_icd.json since Mesa 25 (Ubuntu 24.04's updates), before that
# lvp_icd.<architecture>.json.
lavapipe=$(ls /usr/share/vulkan/icd.d/lvp_icd*.json 2> /dev/null | head -n 1)
check "lavapipe's Vulkan driver file is installed" sh -c 'ls -1 /usr/share/vulkan/icd.d/; ls /usr/share/vulkan/icd.d/lvp_icd*.json'
# An X server in memory, as the X11 desktop runs start it.
display=:97
xlog=$(mktemp)
Xvfb "$display" -screen 0 1280x800x24 -nolisten tcp -noreset > "$xlog" 2>&1 &
server=$!
for _ in $(seq 40); do
  if DISPLAY=$display xdotool getdisplaygeometry > /dev/null 2>&1; then break; fi
  sleep 0.5
done
check "Xvfb serves $display (xdotool reaches it)" env DISPLAY="$display" xdotool getdisplaygeometry
shot=$(mktemp --suffix=.png)
check "ImageMagick captures the display" env DISPLAY="$display" import -window root "png:$shot"
check "ImageMagick reads the capture" identify "$shot"
check "lavapipe is a Vulkan device with the display (as GPUI's renderer sees it)" sh -c '
  summary=$(DISPLAY="$1" VK_ICD_FILENAMES="$2" vulkaninfo --summary 2>&1)
  status=$?
  printf "%s\n" "$summary" | grep -E "deviceName|driverName|deviceType|ERROR"
  [ "$status" -eq 0 ] || { echo "vulkaninfo exited with $status"; exit 1; }
  printf "%s\n" "$summary" | grep -q "deviceName *= *llvmpipe" || { echo "no llvmpipe device"; exit 1; }' check "$display" "$lavapipe"
kill "$server" 2> /dev/null
wait "$server" 2> /dev/null
if [ "$failed" -ne 0 ]; then
  echo "Xvfb's log:"
  sed -n '1,30p' "$xlog"
fi
rm -f "$xlog" "$shot"
# A headless sway, as the sway desktop runs start it: as runner, in a runtime directory of its
# own, with the pixman renderer and no Xwayland; swaymsg reaches it and grim captures it.
runtime=$(mktemp -d)
chown runner:runner "$runtime"
check "a headless sway starts as runner, answers swaymsg, and grim captures it" sudo -u runner env -i \
  PATH=/usr/local/bin:/usr/bin:/bin HOME=/home/runner XDG_RUNTIME_DIR="$runtime" \
  WLR_BACKENDS=headless WLR_RENDERER=pixman WLR_LIBINPUT_NO_DEVICES=1 sh -c '
  printf "xwayland disable\n" > "$XDG_RUNTIME_DIR/sway.config"
  sway --config "$XDG_RUNTIME_DIR/sway.config" > "$XDG_RUNTIME_DIR/sway.log" 2>&1 &
  sway=$!
  for _ in $(seq 40); do
    SWAYSOCK=$(ls "$XDG_RUNTIME_DIR"/sway-ipc.*.sock 2> /dev/null | head -n 1)
    socket=$(ls "$XDG_RUNTIME_DIR" | grep -E "^wayland-[0-9]+$" | head -n 1)
    if [ -n "$SWAYSOCK" ] && [ -n "$socket" ] && SWAYSOCK=$SWAYSOCK swaymsg -t get_outputs > /dev/null 2>&1; then break; fi
    sleep 0.5
  done
  export SWAYSOCK WAYLAND_DISPLAY=$socket
  status=0
  swaymsg -t get_outputs | grep -E "name|current_mode" | head -n 4 || status=1
  grim "$XDG_RUNTIME_DIR/shot.png" || status=1
  [ -s "$XDG_RUNTIME_DIR/shot.png" ] || status=1
  if [ "$status" -ne 0 ]; then echo "sway log:"; sed -n "1,30p" "$XDG_RUNTIME_DIR/sway.log"; fi
  kill "$sway" 2> /dev/null
  wait "$sway" 2> /dev/null
  exit "$status"'
# runner empties its directory itself; root removes only the empty directory (root never deletes
# what runner could write).
sudo -u runner find "$runtime" -mindepth 1 -delete
rmdir "$runtime" || echo "note: $runtime is not empty"
if [ "$failed" -ne 0 ]; then
  echo "the desktop runs' tools: some checks failed (see above)"
  exit 1
fi
echo "the desktop runs' tools: every check passed"
