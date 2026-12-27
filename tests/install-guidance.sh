#!/bin/sh
# Runs install.sh where the publisher cannot be checked and looks at what it tells the user.
set -eu
installer="$(cd "$(dirname "$0")/.." && pwd)/install.sh"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/files" "$work/tools" "$work/unsigned" "$work/refused" "$work/brew" "$work/home"
for tool in curl mktemp uname tar gzip shasum sha256sum perl mkdir rm find head cp chmod install mv cat; do
  path="$(command -v "$tool" || true)"
  [ -z "$path" ] || ln -s "$path" "$work/tools/$tool"
done
printf '#!/bin/sh\nexit 1\n' >"$work/unsigned/gh"
printf '#!/bin/sh\n[ "$1" = auth ]\n' >"$work/refused/gh"
printf '#!/bin/sh\n' >"$work/brew/brew"
printf '#!/bin/sh\necho "aas test"\n' >"$work/aas"
chmod 755 "$work/unsigned/gh" "$work/refused/gh" "$work/brew/brew" "$work/aas"
for target in aarch64-apple-darwin x86_64-apple-darwin x86_64-unknown-linux-musl aarch64-unknown-linux-musl; do
  tar -czf "$work/files/aas-$target.tar.gz" -C "$work" aas
  (cd "$work/files" && { sha256sum "aas-$target.tar.gz" 2>/dev/null || shasum -a 256 "aas-$target.tar.gz"; } >"aas-$target.sha256")
done

failed=0
# name, folder before the tools in PATH, whether skipping is offered, text to find
check() {
  name=$1 first=$2 skip=$3 want=$4
  if output="$(env -i HOME="$work/home" PATH="$first:$work/tools" TMPDIR="$work" \
    AAS_DOWNLOAD_BASE="file://$work/files" AAS_BIN_DIR="$work/bin" /bin/sh "$installer" 2>&1)"; then
    result="it installed"
  elif [ -e "$work/bin/aas" ]; then result="it left a binary"
  elif ! printf '%s' "$output" | grep -qF "$want"; then result="no '$want'"
  elif printf '%s' "$output" | grep -qF "AAS_SKIP_ATTESTATION=1 sh"; then
    [ "$skip" = yes ] && result=ok || result="it offers to skip the check"
  else
    [ "$skip" = no ] && result=ok || result="the other way is missing"
  fi
  if [ "$result" = ok ]; then echo "ok   $name"; else failed=1; echo "FAIL $name: $result"; printf '%s\n' "$output"; fi
}
check "without gh" "$work/none" yes "Install gh from https://cli.github.com"
check "without gh, with Homebrew" "$work/brew" yes "    brew install gh && gh auth login"
check "gh is not signed in" "$work/unsigned" yes "aas was not installed: the GitHub CLI (gh) is not signed in."
check "the signature is refused" "$work/refused" no "could not be confirmed"

env -i HOME="$work/home" PATH="$work/tools" TMPDIR="$work" AAS_DOWNLOAD_BASE="file://$work/files" \
  AAS_BIN_DIR="$work/bin" AAS_SKIP_ATTESTATION=1 /bin/sh "$installer" >/dev/null 2>&1 || true
if [ -x "$work/bin/aas" ]; then echo "ok   the other way installs"; else failed=1; echo "FAIL the other way installs"; fi
exit "$failed"
