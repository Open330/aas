#!/bin/sh
# Runs install.sh where the publisher cannot be checked and looks at what it tells the user.
set -eu
installer="$(cd "$(dirname "$0")/.." && pwd)/install.sh"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/files" "$work/tools" "$work/unsigned" "$work/refused" "$work/old" "$work/broken" "$work/signed" "$work/brew" "$work/home"
for tool in curl mktemp uname tar gzip shasum sha256sum perl mkdir rm find head cp chmod install mv cat; do
  path="$(command -v "$tool" || true)"
  [ -z "$path" ] || ln -s "$path" "$work/tools/$tool"
done
# gh returns 4 without a login, and 1 for any other failure. `auth` fails without a network too.
printf '#!/bin/sh\n[ "$2" = --help ] || exit 4\n' >"$work/unsigned/gh"
printf '#!/bin/sh\n[ "$2" = --help ] || exit 1\n' >"$work/refused/gh"
printf '#!/bin/sh\necho "unknown command \\"attestation\\" for \\"gh\\"" >&2\nexit 1\n' >"$work/old/gh"
printf '#!/bin/sh\necho "invalid config" >&2\nexit 1\n' >"$work/broken/gh"
printf '#!/bin/sh\n[ "$2" = --help ] || echo "$*" >"%s/asked"\n' "$work" >"$work/signed/gh"
printf '#!/bin/sh\n' >"$work/brew/brew"
printf '#!/bin/sh\necho "aas test"\n' >"$work/aas"
chmod 755 "$work/unsigned/gh" "$work/refused/gh" "$work/old/gh" "$work/broken/gh" "$work/signed/gh" "$work/brew/brew" "$work/aas"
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
  elif printf '%s' "$output" | grep -qF "AAS_SKIP_ATTESTATION"; then
    [ "$skip" = yes ] && result=ok || result="it offers to skip the check"
  else
    [ "$skip" = no ] && result=ok || result="the other way is missing"
  fi
  if [ "$result" = ok ]; then echo "ok   $name"; else failed=1; echo "FAIL $name: $result"; printf '%s\n' "$output"; fi
}
check "without gh" "$work/none" yes "Install gh from https://cli.github.com"
check "without gh, with Homebrew" "$work/brew" yes "    brew install gh && gh auth login"
check "gh is not signed in" "$work/unsigned" yes "aas was not installed or changed: the GitHub CLI (gh) is not signed in."
check "gh is too old" "$work/old" yes "too old to check it"
check "gh cannot start" "$work/broken" no "invalid config"
check "the signature is refused" "$work/refused" no "could not be confirmed"

env -i HOME="$work/home" PATH="$work/signed:$work/tools" TMPDIR="$work" AAS_DOWNLOAD_BASE="file://$work/files" \
  AAS_BIN_DIR="$work/checked" /bin/sh "$installer" >/dev/null 2>&1 || true
if [ -x "$work/checked/aas" ] && grep -q "^attestation verify .* --repo open330/aas --signer-workflow [^ ]*/release.yml" "$work/asked"; then
  echo "ok   a confirmed release installs"
else failed=1; echo "FAIL a confirmed release installs"; fi

env -i HOME="$work/home" PATH="$work/tools" TMPDIR="$work" AAS_DOWNLOAD_BASE="file://$work/files" \
  AAS_BIN_DIR="$work/bin" AAS_SKIP_ATTESTATION=1 /bin/sh "$installer" >/dev/null 2>&1 || true
if [ -x "$work/bin/aas" ]; then echo "ok   the other way installs"; else failed=1; echo "FAIL the other way installs"; fi
exit "$failed"
