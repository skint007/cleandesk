#!/bin/bash
# Builds the programs that update themselves, signs them, and puts them on the server. Run it on the computer that
# has the key, from a clean copy of the version that you want to publish. Every computer installs it as soon as
# nobody is connected to it, so try the programs first: `packaging/release.sh build` stops before the server.
#
# Needs ~/.config/cleandesk-release.conf with:
#   key=/path/to/publisher.key          from `cargo run -p cleandesk-release -- new-key FILE`
#   server=SSH-NAME                     where the server runs, with sudo
#   folder=/srv/cleandesk-updates       what CLEANDESK_UPDATES says there
#   mac=SSH-NAME                        optional, a Mac with Rust, CMake and the Xcode command line tools
set -euo pipefail
cd "$(dirname "$0")/.."
# shellcheck source=/dev/null
source "$HOME/.config/cleandesk-release.conf"
: "${key:?is missing in the configuration}" "${server:?is missing in the configuration}"
: "${folder:?is missing in the configuration}"

if [ -n "$(git status --porcelain)" ]; then
    echo "There are changes that are not committed." >&2
    exit 1
fi
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)
# Both end up in commands that run as root on the server.
if ! [[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]]; then
    echo "The version in Cargo.toml is not a version: '$version'" >&2
    exit 1
fi
if ! [[ $folder =~ ^(/[0-9A-Za-z_-][0-9A-Za-z._-]*){2,}$ ]]; then
    echo "This is not a good folder for updates: '$folder'" >&2
    exit 1
fi
release=target/release-$version
rm -rf "$release"
mkdir -p "$release"

packaging/windows/build.sh --locked -p cleandesk-agent -p cleandesk-viewer
windows=target/win/x86_64-pc-windows-gnu/release
cp "$windows/cleandesk-agent.exe" "$release/cleandesk-agent_windows-x86_64.exe"
cp "$windows/cleandesk-viewer.exe" "$release/cleandesk-viewer_windows-x86_64.exe"

# For those that were not installed by a package manager.
cargo build --release --locked --target-dir target -p cleandesk-agent -p cleandesk-viewer
cp target/release/cleandesk-agent "$release/cleandesk-agent_linux-$(uname -m)"
cp target/release/cleandesk-viewer "$release/cleandesk-viewer_linux-$(uname -m)"

if [ -n "${mac:-}" ]; then
    # Keeps what it has built, so that the next time is faster.
    git archive HEAD | ssh "$mac" 'mkdir -p cleandesk-release && cd cleandesk-release &&
        find . -mindepth 1 -maxdepth 1 ! -name target -exec rm -rf {} + && tar -x'
    ssh "$mac" 'cd cleandesk-release && zsh -lc "cargo build --release --locked --target-dir target -p cleandesk-agent"'
    cpu=$(ssh "$mac" uname -m)
    scp -q "$mac:cleandesk-release/target/release/cleandesk-agent" "$release/cleandesk-agent_macos-${cpu/arm64/aarch64}"
fi

cargo run --quiet --release --locked --target-dir target -p cleandesk-release -- sign --key "$key" "$release"
if [ "${1:-}" = build ]; then
    echo "Not published. The files are in $release."
    exit 0
fi

# If the messages to the server have changed, an older one would refuse the new version, and every computer would go
# back to the version before.
running=$(ssh "$server" cleandesk-server --version || true)
if [ "$running" != "cleandesk-server $version" ] && [ "${1:-}" != anyway ]; then
    echo "The server has '$running'. Install version $version there first, and restart it. If that is not needed" >&2
    echo "for this version, run: packaging/release.sh anyway" >&2
    exit 1
fi

# The file `latest` goes last and in one step, because from then on computers use what it says.
tar -C "$release" -c . | ssh "$server" "sudo sh -c '
    set -e
    umask 022
    rm -rf \"$folder/$version.new\"
    mkdir -p \"$folder/$version.new\"
    tar -C \"$folder/$version.new\" --no-same-owner --no-same-permissions -x
    # The server runs as a user of its own.
    chmod -R a+rX \"$folder/$version.new\"
    mv \"$folder/$version.new/latest\" \"$folder/latest.new\"
    rm -rf \"$folder/$version\"
    mv \"$folder/$version.new\" \"$folder/$version\"
    mv \"$folder/latest.new\" \"$folder/latest\"'"
echo "Published. Computers look for updates every ten minutes."

# The Arch package is built from this branch once a day.
if git push --quiet origin HEAD:refs/heads/release; then
    echo "Arch computers get it from the paw repository after its next build, with pacman -Syu."
else
    echo "The branch 'release' was not moved, so Arch computers do not get this version. Try again with:" >&2
    echo "  git push origin HEAD:refs/heads/release" >&2
    exit 1
fi
