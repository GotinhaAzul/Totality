#!/bin/sh
# Inspect the actual signed CLI; no device access and no permission dialog.
set -eu
bin=${1:?expected a native signed tot executable}
codesign --verify --strict -R='info[NSMicrophoneUsageDescription] exists' "$bin"
codesign -d --entitlements - --xml "$bin" | python3 -c '
import plistlib, sys
if plistlib.loads(sys.stdin.buffer.read()) != {"com.apple.security.device.audio-input": True}:
    raise SystemExit("unexpected macOS microphone entitlements")
'
