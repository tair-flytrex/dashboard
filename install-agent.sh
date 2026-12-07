#!/bin/sh
# Builds Dashboard Agent.app — the background app that holds the Calendar, Mail
# and Accessibility permissions for the dashboard — and installs it in
# ~/Applications.
#
# Run it once, and again after changing src/bin/dashboard-agent.rs. The app is
# signed ad hoc, so macOS ties its permissions to the exact binary: a changed
# agent asks for Calendar, Mail and Accessibility access again. An unchanged
# one is left alone.
set -eu
cd "$(dirname "$0")"

app="$HOME/Applications/Dashboard Agent.app"
binary=target/release/dashboard-agent

cargo build --release --bin dashboard-agent

if cmp -s "$binary" "$app/Contents/MacOS/dashboard-agent"; then
    echo "Dashboard Agent is up to date."
    exit 0
fi

mkdir -p "$app/Contents/MacOS"
# Replace rather than overwrite: macOS kills a signed binary rewritten in place.
rm -f "$app/Contents/MacOS/dashboard-agent"
cp "$binary" "$app/Contents/MacOS/dashboard-agent"

cat > "$app/Contents/Info.plist" <<'EOF'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleIdentifier</key>
    <string>local.dashboard.agent</string>
    <key>CFBundleName</key>
    <string>Dashboard Agent</string>
    <key>CFBundleExecutable</key>
    <string>dashboard-agent</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleVersion</key>
    <string>1</string>
    <key>CFBundleShortVersionString</key>
    <string>1.0</string>
    <!-- A background app: no Dock icon, no menu bar. -->
    <key>LSUIElement</key>
    <true/>
    <key>NSCalendarsFullAccessUsageDescription</key>
    <string>The dashboard shows your day's events.</string>
    <key>NSAppleEventsUsageDescription</key>
    <string>The dashboard asks Mail for its unread count and files Cibus receipts.</string>
</dict>
</plist>
EOF

codesign --force --sign - "$app"

# Forget the old agent's Accessibility access. Otherwise System Settings goes
# on showing it switched on, but for the old binary: the new agent is refused,
# and is not asked about again. Forgotten, the new agent asks afresh.
tccutil reset Accessibility local.dashboard.agent >/dev/null || true

# Stop the old agent; the dashboard starts the new one when it next asks.
pkill -x dashboard-agent || true

echo "Installed $app"
