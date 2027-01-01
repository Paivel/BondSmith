#!/bin/bash
# Adds the BondSmith tab to Word for Mac: the template goes into Word's Startup folder and a small helper script into
# Word's scripts folder. Run it again after moving the program; with --remove it takes the tab away.
set -u
cd "$(dirname "$0")" || exit 1
office="$HOME/Library/Group Containers/UBF8T346G9.Office"
scripts="$HOME/Library/Application Scripts/com.microsoft.Word"
if [ "${1:-}" = "--remove" ]; then
  for c in "User Content.localized" "User Content"; do for s in "Startup.localized" "Startup"; do
    rm -f "$office/$c/$s/Word/BondSmith.dotm"; done; done
  rm -f "$scripts/BondSmith.applescript"
  echo "The BondSmith tab is removed. Restart Word."; exit 0
fi
app=""
for d in "/Applications/BondSmith Reactio.app" "$HOME/Applications/BondSmith Reactio.app" "$PWD/../BondSmith Reactio.app" "/Applications/BondSmith.app"; do
  [ -d "$d" ] && { app="$(cd "$d" && pwd)"; break; }
done
[ -n "$app" ] || { echo "BondSmith was not found. Build it first, or drag it to Applications."; exit 1; }
[ -d "$office" ] || { echo "Word for Mac was not found. Open Word once, then run this again."; exit 1; }
c="User Content.localized"; [ -d "$office/$c" ] || { [ -d "$office/User Content" ] && c="User Content"; }
s="Startup.localized"; [ -d "$office/$c/$s" ] || { [ -d "$office/$c/Startup" ] && s="Startup"; }
mkdir -p "$office/$c/$s/Word" "$scripts" || exit 1
cp BondSmith.dotm "$office/$c/$s/Word/" || exit 1
xattr -d com.apple.quarantine "$office/$c/$s/Word/BondSmith.dotm" 2>/dev/null
sed "s|__APP__|$app|" BondSmith.applescript > "$scripts/BondSmith.applescript" || exit 1
echo "The BondSmith tab is in Word. Quit Word (Cmd+Q) and open it again."
echo "It opens spectra in: $app"
