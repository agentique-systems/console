# README, "Run a development instance": the daemon and the application on the dev channel, both
# in the foreground. This script starts them in the X server the job made (DISPLAY), waits until
# the application's window is mapped (at most 3 minutes: a debug build that renders through Mesa's
# software Vulkan starts slowly), and ends both with their children; the job saves screenshots
# of the screen while it runs. CONSOLE_GUI_LOG only gives the window a log file, shown when no
# window comes.
# What a desktop login gives the user's programs, and the job's bare environment lacks: a runtime
# directory of their own and a D-Bus session (as a farm desktop run has them).
if [ -z "${XDG_RUNTIME_DIR:-}" ]; then
  XDG_RUNTIME_DIR=$(mktemp -d)
  export XDG_RUNTIME_DIR
fi
# An empty VK_ICD_FILENAMES hides every Vulkan driver; a desktop sets none, and the loader finds
# Mesa's in its own directories.
if [ -z "${VK_ICD_FILENAMES:-}" ]; then unset VK_ICD_FILENAMES; fi
if [ -z "${DBUS_SESSION_BUS_ADDRESS:-}" ] && command -v dbus-run-session >/dev/null 2>&1; then
  exec dbus-run-session -- bash "$0" "$@"
fi
cd console
cargo build -p consoled -p console
setsid cargo run -p consoled -- --foreground --channel dev &
daemon=$!
sleep 30
gui_log=$HOME/console-gui.log
CONSOLE_GUI_LOG=$gui_log setsid cargo run -p console -- --channel dev &
app=$!
mapped=0
for _ in $(seq 36); do
  sleep 5
  if xwininfo -root -tree | grep -qi console; then mapped=1; break; fi
  kill -0 "$app" 2>/dev/null || break
done
sleep 10
echo 'processes:'
ps -o pid,args -C consoled,console || true
echo 'windows:'
xwininfo -root -tree | head -n 20 || true
kill -TERM -- "-$app" "-$daemon" 2>/dev/null || true
sleep 5
kill -KILL -- "-$app" "-$daemon" 2>/dev/null || true
if [ "$mapped" != 1 ]; then
  echo 'no window of the application on the screen; its log:'
  tail -n 60 "$gui_log" 2>/dev/null || true
  env | grep -E '^(DISPLAY|XDG_RUNTIME_DIR|DBUS_SESSION_BUS_ADDRESS|VK_ICD_FILENAMES)=' || true
  exit 1
fi