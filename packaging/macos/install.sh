#!/bin/bash
# Builds the agent on this Mac, installs it in /Applications and starts it at every login.
# Enrol the Mac first: cargo run --release -p cleandesk-agent -- enroll --server SERVER --code CODE
set -euo pipefail
cd "$(dirname "$0")/../.."

name=dev.skint007.cleandesk.agent
app="/Applications/CleanDesk Agent.app"
plist="$HOME/Library/LaunchAgents/$name.plist"
data="$HOME/Library/Application Support/cleandesk"
keychain="$data/signing.keychain-db"
identity="CleanDesk local signing"

if [ ! -f "$data/agent.json" ]; then
    echo "Enrol this Mac first: cargo run --release -p cleandesk-agent -- enroll --server SERVER --code CODE" >&2
    exit 1
fi
cargo build --release --target-dir target -p cleandesk-agent

# macOS ties its permissions to the signature. A certificate of our own keeps it the same across
# updates. It lives in its own keychain, so signing does not need the login password.
umask 077
if [ ! -f "$keychain" ]; then
    work=$(mktemp -d)
    trap 'rm -rf "$work"' EXIT
    password=$(openssl rand -hex 24)
    cat >"$work/openssl.cnf" <<EOF
[req]
distinguished_name = dn
x509_extensions = ext
prompt = no
[dn]
CN = $identity
[ext]
keyUsage = critical, digitalSignature
extendedKeyUsage = critical, codeSigning
EOF
    /usr/bin/openssl req -x509 -newkey rsa:2048 -nodes -days 7300 -config "$work/openssl.cnf" \
        -keyout "$work/key.pem" -out "$work/cert.pem" 2>/dev/null
    /usr/bin/openssl pkcs12 -export -inkey "$work/key.pem" -in "$work/cert.pem" \
        -passout "pass:$password" -out "$work/identity.p12"
    security create-keychain -p "$password" "$work/signing.keychain-db"
    security import "$work/identity.p12" -k "$work/signing.keychain-db" -P "$password" -T /usr/bin/codesign >/dev/null
    security set-key-partition-list -S apple-tool:,apple: -s -k "$password" "$work/signing.keychain-db" >/dev/null
    # The keychain goes last, so that an interrupted run starts over instead of using half of one.
    echo "$password" >"$data/signing.password"
    mv "$work/signing.keychain-db" "$keychain"
fi
security unlock-keychain -p "$(cat "$data/signing.password")" "$keychain"

stage=$(mktemp -d)/agent.app
mkdir -p "$stage/Contents/MacOS"
cp packaging/macos/Info.plist "$stage/Contents/"
cp target/release/cleandesk-agent "$stage/Contents/MacOS/"
chmod -R go+rX "$stage"
codesign --force --keychain "$keychain" --sign "$identity" --identifier "$name" "$stage"

launchctl bootout "gui/$UID/$name" 2>/dev/null || true
rm -rf "$app"
mv "$stage" "$app"

mkdir -p "$(dirname "$plist")" "$HOME/Library/Logs"
cat >"$plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key><string>$name</string>
    <key>ProgramArguments</key>
    <array>
        <string>$app/Contents/MacOS/cleandesk-agent</string>
        <string>run</string>
        <string>--log-file</string>
        <string>$HOME/Library/Logs/cleandesk-agent.log</string>
    </array>
    <key>RunAtLoad</key><true/>
    <key>KeepAlive</key><true/>
    <key>ProcessType</key><string>Interactive</string>
</dict>
</plist>
EOF
launchctl bootstrap "gui/$UID" "$plist"

# Starts the agent again after someone has quit it, like opening the app does.
command=
for folder in /opt/homebrew/bin /usr/local/bin; do
    if [ -w "$folder" ]; then
        command="$folder/cleandesk"
        ln -sf "$app/Contents/MacOS/cleandesk-agent" "$command"
        break
    fi
done
if [ -z "$command" ]; then
    echo "For the command cleandesk, which starts the agent again after someone has quit it, run:"
    echo "  sudo mkdir -p /usr/local/bin && sudo ln -sf '$app/Contents/MacOS/cleandesk-agent' /usr/local/bin/cleandesk"
fi
echo "Running. If this is a new installation, allow CleanDesk Agent in System Settings, under Privacy & Security:"
echo "  - Screen & System Audio Recording"
echo "  - System & App Protection Override (called Accessibility before macOS 27)"
