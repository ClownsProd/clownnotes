#!/usr/bin/env bash
# Drives the Android app on a running emulator or phone (adb): signs in to a
# ClownNotes server and saves screenshots and the log to $OUT.
#   scripts/android-smoke.sh APK SERVER_URL USER PASSWORD
# On the emulator the computer running it is 10.0.2.2.
set -uo pipefail
apk=$1 server=$2 user=$3 password=$4
out=${OUT:-android-smoke}
mkdir -p "$out"
n=0
# Every adb call has a time limit: a hung app must not hang the run.
ADB=$(command -v adb)
adb() { timeout "${ADB_TIMEOUT:-60}" "$ADB" "$@"; }
shot() {
  alive
  n=$((n + 1))
  adb exec-out screencap -p > "$out/$(printf %02d "$n")-$1.png"
}
type_text() {
  # `input text` needs spaces as %s.
  adb shell input text "'${1// /%s}'"
}

# Start only once the device has finished starting: Android restarts the
# activities of an app opened before the user is unlocked.
for _ in $(seq 60); do
  adb shell dumpsys user 2>/dev/null | grep -q RUNNING_UNLOCKED && break
  sleep 2
done
sleep 10

ADB_TIMEOUT=300 adb install -r "$apk"
# Stop at once when the device is gone (an emulator crash) instead of
# timing out on every later step.
alive() { adb get-state >/dev/null 2>&1 || { echo "device is gone"; exit 1; }; }
adb logcat -c
adb shell am start -n org.clwn.clownnotes/dev.gpui.mobile.GpuiActivity
sleep 20
shot start
adb shell dumpsys window | grep -E 'mCurrentFocus|mInputMethod' > "$out/focus.txt" || true
adb logcat -d > "$out/logcat-start.txt"

# The server field starts filled in (focus is then on Username): go back to
# it and replace its text.
adb shell input keycombination KEYCODE_SHIFT_LEFT KEYCODE_TAB
adb shell input keycombination KEYCODE_CTRL_LEFT KEYCODE_A
type_text "$server"
sleep 2
shot server-typed
adb shell input keyevent KEYCODE_TAB
type_text "$user"
adb shell input keyevent KEYCODE_TAB
type_text "$password"
sleep 1
shot credentials
adb shell input keyevent KEYCODE_ENTER
sleep 15
shot signed-in

# Typing through the soft keyboard: tap the middle of the screen (the page
# list, or the editor on a wide screen) and type.
size=$(adb shell wm size | grep -oE '[0-9]+x[0-9]+' | tail -1)
size=${size:-320x640}
w=${size%x*} h=${size#*x}
adb shell input tap $((w / 2)) $((h / 3))
sleep 3
shot tapped
type_text "Hello from Android"
sleep 2
shot typed

# Background and back.
adb shell input keyevent KEYCODE_HOME
sleep 5
adb shell am start -n org.clwn.clownnotes/dev.gpui.mobile.GpuiActivity
sleep 8
shot resumed

# Rotate.
adb shell settings put system accelerometer_rotation 0
adb shell settings put system user_rotation 1
sleep 6
shot landscape
adb shell settings put system user_rotation 0
sleep 4

adb shell input keyevent KEYCODE_BACK
sleep 3
shot back

adb shell pidof org.clwn.clownnotes > "$out/pid.txt" && echo "app still running" || echo "app NOT running"
adb logcat -d > "$out/logcat.txt"
grep -E 'clownnotes|gpui|panic|FATAL|wgpu' "$out/logcat.txt" | tail -60
