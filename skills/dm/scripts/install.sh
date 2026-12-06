#!/bin/sh
set -eu

tag=v0.2.0
release=${DM_RELEASE_BASE_URL:-https://github.com/rekyungmin/dm/releases/download}
case "$(uname -s)-$(uname -m)" in
    Darwin-arm64)  target=aarch64-apple-darwin ;;
    Darwin-x86_64) target=x86_64-apple-darwin ;;
    Linux-aarch64|Linux-arm64) target=aarch64-unknown-linux-musl ;;
    Linux-x86_64)  target=x86_64-unknown-linux-musl ;;
    *) echo "No dm release for $(uname -sm)." >&2; exit 1 ;;
esac

asset="dm-$target"
work=$(mktemp -d "${TMPDIR:-/tmp}/dm-download.XXXXXXXX")
trap 'rm -rf "$work"' EXIT
trap 'exit 1' HUP INT TERM

fetch() {
    curl --proto '=https' --proto-redir '=https' --fail --silent --show-error \
        --location --retry 2 --output "$work/$1" "${release%/}/$tag/$1"
}
fetch "$asset"
fetch "$asset.sha256"
if command -v sha256sum >/dev/null 2>&1; then
    actual=$(sha256sum < "$work/$asset")
else
    actual=$(shasum -a 256 < "$work/$asset")
fi
read -r expected filename < "$work/$asset.sha256"
if [ "${actual%% *}" != "$expected" ] || [ "$filename" != "$asset" ]; then
    echo "SHA-256 verification failed for $asset." >&2
    exit 1
fi
chmod 755 "$work/$asset"
DM_INSTALL_SKILL_DIR=$(CDPATH='' cd -- "$(dirname "$0")/.." && pwd -P)
export DM_INSTALL_SKILL_DIR
"$work/$asset" install "$@"
