# README, "Run a development instance": the daemon and the application on the dev channel, both
# in the foreground. This script starts them in the X server the job made (DISPLAY), checks
# that the application's window is mapped, and ends both with their children; the job saves
# screenshots of the screen while it runs.
cd console
cargo build -p consoled -p console
setsid cargo run -p consoled -- --foreground --channel dev &
daemon=$!
sleep 30
setsid cargo run -p console -- --channel dev &
app=$!
sleep 60
echo 'processes:'
ps -o pid,args -C consoled,console || true
echo 'windows:'
xwininfo -root -tree | grep -i console || true
mapped=0
if xwininfo -root -tree | grep -qi console; then mapped=1; fi
kill -TERM -- "-$app" "-$daemon" 2>/dev/null || true
sleep 5
kill -KILL -- "-$app" "-$daemon" 2>/dev/null || true
if [ "$mapped" != 1 ]; then echo 'no window of the application on the screen'; exit 1; fi
