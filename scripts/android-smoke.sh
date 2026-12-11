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
adb shell am start -n org.clwn.clownnotes/.MainActivity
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

size=$(adb shell wm size | grep -oE '[0-9]+x[0-9]+' | tail -1)
size=${size:-320x640}
w=${size%x*} h=${size#*x}
# Taps what shows TEXT, found in the accessibility tree that GPUI gives
# Android; else taps the fallback point X Y (fractions of the screen, %).
tap_text() {
  local text=$1 fx=$2 fy=$3 bounds
  adb shell uiautomator dump /sdcard/ui.xml >/dev/null 2>&1
  adb exec-out cat /sdcard/ui.xml > "$out/ui-$n.xml" 2>/dev/null
  bounds=$(grep -oE "(text|content-desc)=\"[^\"]*$text[^\"]*\"[^>]*bounds=\"\[[0-9]+,[0-9]+\]\[[0-9]+,[0-9]+\]\"" "$out/ui-$n.xml" \
    | grep -oE '\[[0-9]+,[0-9]+\]\[[0-9]+,[0-9]+\]' | tail -1)
  if [[ $bounds =~ \[([0-9]+),([0-9]+)\]\[([0-9]+),([0-9]+)\] ]]; then
    echo "tap '$text' at $bounds"
    adb shell input tap $(((BASH_REMATCH[1] + BASH_REMATCH[3]) / 2)) $(((BASH_REMATCH[2] + BASH_REMATCH[4]) / 2))
  else
    echo "'$text' not in the accessibility tree; tapping at $fx%,$fy%"
    adb shell input tap $((w * fx / 100)) $((h * fy / 100))
  fi
}
keyboard_shown() {
  adb shell dumpsys input_method | grep -qE 'mInputShown=true|isInputViewShown=true'
}
check() { echo "$1: $2" | tee -a "$out/checks.txt"; }
# The window was drawn again at its new size after turning: an app that
# did not redraw leaves the right part of the last screenshot black.
landscape_drawn() {
  local black
  black=$(python3 "$(dirname "$0")/png-black.py" "$out/$(printf %02d "$n")-landscape.png" 2>&1)
  [[ $black =~ ^[0-9]+$ && $black -lt 50 ]] && check "$1" yes || check "$1" "NO ($black% black)"
}

# Open the page from the list (the test server has an organization with
# a page "Welcome"), then tap into its text: the soft keyboard must show.
tap_text Welcome 30 17
sleep 4
shot page
tap_text "Tap here" 50 25
sleep 3
keyboard_shown && check keyboard-after-tap yes || check keyboard-after-tap NO
shot keyboard
type_text " Hello from Android"
sleep 2
shot typed

# Back: the first press hides the keyboard, the next goes from the page to
# the list, the app stays open.
adb shell input keyevent KEYCODE_BACK
sleep 2
keyboard_shown && check keyboard-after-back still-shown || check keyboard-after-back hidden
adb shell input keyevent KEYCODE_BACK
sleep 3
shot back-to-list
adb shell pidof org.clwn.clownnotes >/dev/null && check back-from-page app-open || check back-from-page APP-CLOSED

# Tapping the focused text again brings a hidden keyboard back.
tap_text Welcome 30 17
sleep 3
tap_text "Tap here" 50 25
sleep 2
adb shell input keyevent KEYCODE_BACK  # hides the keyboard only
sleep 2
tap_text "Tap here" 50 25
sleep 3
keyboard_shown && check keyboard-after-second-tap yes || check keyboard-after-second-tap NO
shot keyboard-again

# A link: tapping it shows its address, tapping that asks Android to open
# it (the emulator may have no browser: the request in the log is enough).
adb shell input keyevent KEYCODE_BACK  # hides the keyboard
sleep 2
tap_text "link to example" 40 33
sleep 2
shot link
tap_text "https://example.org" 40 38
sleep 4
shot link-opened
adb logcat -d | grep -E 'act=android.intent.action.VIEW dat=https://example.org|open_url\(https://example.org' | tee "$out/link.txt" | grep -q . \
  && check link-opens yes || check link-opens NO
adb shell input keyevent KEYCODE_BACK  # leaves the browser, if one opened
sleep 3

# Background and back.
adb shell input keyevent KEYCODE_HOME
sleep 5
adb shell am start -n org.clwn.clownnotes/.MainActivity
sleep 8
shot resumed

# Rotate.
adb shell settings put system accelerometer_rotation 0
adb shell settings put system user_rotation 1
sleep 6
shot landscape
landscape_drawn landscape-drawn
adb shell settings put system user_rotation 0
sleep 4

# A change no manifest can declare (a system overlay; on Android 12+ new
# wallpaper colours are one) recreates the activity. GPUI cannot start
# again in the process, so the app opens again in a new one, on the page it
# showed.
pid_before=$(adb shell pidof org.clwn.clownnotes | tr -d '\r')
navbar=$(adb shell cmd overlay list | tr -d '\r' | grep -oE '\[x\] com\.android\.internal\.systemui\.navbar\.[a-z]+' | head -1 | cut -d' ' -f2)
other=com.android.internal.systemui.navbar.gestural
[[ $navbar == *gestural ]] && other=com.android.internal.systemui.navbar.threebutton
echo "navigation bar overlay: ${navbar:-none}; switching to $other"
adb shell cmd overlay enable-exclusive --category "$other"
sleep 15
pid_after=$(adb shell pidof org.clwn.clownnotes | tr -d '\r')
shot recreated
if [[ -n $pid_after && $pid_after != "$pid_before" ]]; then
  check recreated "opened again (pid $pid_before -> $pid_after)"
elif [[ -n $pid_after ]]; then
  check recreated "same process (not recreated?)"
else
  check recreated APP-CLOSED
fi
adb shell dumpsys window | grep -E 'mCurrentFocus' | tee -a "$out/focus.txt" | grep -q 'org.clwn.clownnotes/.*MainActivity' \
  && check recreated-in-front yes || check recreated-in-front NO
adb logcat -d > "$out/logcat-recreated.txt"
[[ -n $navbar ]] && adb shell cmd overlay enable-exclusive --category "$navbar"
sleep 12

# Turning the phone sideways: the same process lays out for the wider
# screen (wide enough for the page list beside the page) and back.
pid_before=$(adb shell pidof org.clwn.clownnotes | tr -d '\r')
adb shell settings put system accelerometer_rotation 0
adb shell settings put system user_rotation 1
sleep 6
shot landscape
landscape_drawn landscape-drawn-fresh
adb shell settings put system user_rotation 0
sleep 6
shot portrait-again
pid_after=$(adb shell pidof org.clwn.clownnotes | tr -d '\r')
[[ -n $pid_after && $pid_after == "$pid_before" ]] && check rotation-same-process yes \
  || check rotation-same-process "NO ($pid_before -> $pid_after)"

# A fresh start on a phone in dark mode is dark at once (no rotation needed).
adb shell cmd uimode night yes
adb shell am force-stop org.clwn.clownnotes
sleep 2
adb shell am start -n org.clwn.clownnotes/.MainActivity
sleep 12
shot dark-start
adb shell cmd uimode night no
sleep 4

adb shell pidof org.clwn.clownnotes > "$out/pid.txt" && check alive-at-end yes || check alive-at-end NO
adb logcat -d > "$out/logcat.txt"
# Back on the page list leaves the app, as elsewhere on Android.
adb shell input keyevent KEYCODE_BACK
sleep 3
shot back-from-list
adb shell dumpsys window | grep -E 'mCurrentFocus' >> "$out/focus.txt" || true
# Leaving the app (Back, or the restart above) ends its process: without a
# crash report.
adb logcat -d > "$out/logcat-end.txt"
if grep -E 'Fatal signal .*\(clwn\.clownnotes|>>> org\.clwn\.clownnotes' "$out/logcat-end.txt" | tee "$out/crashes.txt" | grep -q .; then
  check native-crash YES
else
  check native-crash none
fi

# Local notes, no server. The app's data is cleared, so it starts on the
# sign-in screen; "Use without a server" opens local notes. A page written
# there must survive Android killing the app in the background, and the app
# being stopped right after typing. (Taps are at screen fractions: GPUI's
# accessibility tree is empty on the emulator.)
tap_at() { adb shell input tap $((w * $1 / 100)) $((h * $2 / 100)); }
adb shell pm clear org.clwn.clownnotes >/dev/null
adb shell am start -n org.clwn.clownnotes/.MainActivity
sleep 15
# Google Drive: Google Play services shows Google's own sign-in (the
# emulator has no Google account, so it goes no further); Back closes it
# and the sign-in screen stays, without an error.
tap_at 50 54   # Use Google Drive
sleep 8
shot google-sign-in
adb shell dumpsys window | grep -E 'mCurrentFocus' | tee "$out/google-focus.txt" | grep -q 'com.google.android.gms' \
  && check google-sign-in-shows yes || check google-sign-in-shows "NO ($(tr -d '\r' < "$out/google-focus.txt" | xargs))"
adb logcat -d | grep -iE 'GoogleAuth|gms.*(auth|Authorization)' | tail -20 > "$out/google.txt"
adb shell input keyevent KEYCODE_BACK
sleep 4
shot google-cancelled
tap_at 50 44   # Use without a server
sleep 8
shot local-notes
tap_at 93 7    # + (new page; local notes have no close button beside it)
sleep 4
type_text "Phone note"
adb shell input keyevent KEYCODE_ENTER
type_text "Kept on the phone"
sleep 2
shot local-typed
adb shell input keyevent KEYCODE_HOME
sleep 3
adb shell am kill org.clwn.clownnotes
sleep 2
adb shell pidof org.clwn.clownnotes >/dev/null && check local-killed-in-background NO || check local-killed-in-background yes
adb shell am start -n org.clwn.clownnotes/.MainActivity
sleep 12
shot local-after-kill
# Typing, then stopped at once (no pause first): the half-second writer has it.
tap_at 90 21   # the end of the body's line
sleep 2
type_text " Still here"
sleep 2
adb shell am force-stop org.clwn.clownnotes
adb shell am start -n org.clwn.clownnotes/.MainActivity
sleep 12
shot local-after-stop
# The page has its own file (Loro compresses the text, so the screenshots
# above are what show it came back).
adb shell run-as org.clwn.clownnotes find files -path '*/pages/*.loro' 2>/dev/null | tr -d '\r' | grep -q . \
  && check local-page-file yes || check local-page-file NO
adb shell run-as org.clwn.clownnotes find files -type f 2>/dev/null | tr -d '\r' > "$out/local-files.txt"
adb logcat -d > "$out/logcat-local.txt"

grep -E 'clownnotes|gpui|panic|FATAL|wgpu' "$out/logcat.txt" | tail -60
echo; cat "$out/checks.txt"
