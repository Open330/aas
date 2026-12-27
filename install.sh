#!/bin/sh
# aas installer — downloads the prebuilt static binary from GitHub Releases.
# No Node, no runtime: a single executable.
#
#   curl -fsSL https://raw.githubusercontent.com/open330/aas/main/install.sh | sh
#
# Env overrides:
#   AAS_VERSION=v0.2.14   pin a version (default: latest)
#   AAS_BIN_DIR=~/.local/bin   install location
#   AAS_SKIP_ATTESTATION=1     skip GitHub provenance verification (not recommended)
#   AAS_DOWNLOAD_BASE=https://...   release-asset base URL (testing/mirror use)

set -eu

REPO="open330/aas"
SIGNER_WORKFLOW="Open330/aas/.github/workflows/release.yml"
BIN="aas"

log() { printf '%s\n' "$*" >&2; }
die() { log "error: $*"; exit 1; }
have() { command -v "$1" >/dev/null 2>&1; }

os="$(uname -s)"
arch="$(uname -m)"

case "$os" in
  Darwin)
    case "$arch" in
      arm64|aarch64) target="aarch64-apple-darwin" ;;
      x86_64)        target="x86_64-apple-darwin" ;;
      *) die "unsupported macOS arch: $arch" ;;
    esac ;;
  Linux)
    case "$arch" in
      x86_64|amd64)  target="x86_64-unknown-linux-musl" ;;
      arm64|aarch64) target="aarch64-unknown-linux-musl" ;;
      *) die "unsupported Linux arch: $arch" ;;
    esac ;;
  *) die "unsupported OS: $os (use install.ps1 on Windows)" ;;
esac

asset="${BIN}-${target}.tar.gz"
checksum_asset="${BIN}-${target}.sha256"
version="${AAS_VERSION:-latest}"
if [ -n "${AAS_DOWNLOAD_BASE:-}" ]; then
  url="${AAS_DOWNLOAD_BASE%/}/${asset}"
  checksum_url="${AAS_DOWNLOAD_BASE%/}/${checksum_asset}"
elif [ "$version" = "latest" ]; then
  url="https://github.com/${REPO}/releases/latest/download/${asset}"
  checksum_url="https://github.com/${REPO}/releases/latest/download/${checksum_asset}"
else
  url="https://github.com/${REPO}/releases/download/${version}/${asset}"
  checksum_url="https://github.com/${REPO}/releases/download/${version}/${checksum_asset}"
fi

# Pick an install dir on PATH (writable), preferring user-local.
bindir="${AAS_BIN_DIR:-}"
if [ -z "$bindir" ]; then
  for d in "$HOME/.local/bin" "$HOME/bin" "/usr/local/bin"; do
    if [ -d "$d" ] && [ -w "$d" ]; then bindir="$d"; break; fi
  done
  [ -z "$bindir" ] && bindir="$HOME/.local/bin"
fi
mkdir -p "$bindir"

tmp="$(mktemp -d)"
stage="$bindir/.${BIN}.$$.tmp"
trap 'rm -rf "$tmp"; rm -f "$stage"' EXIT HUP INT TERM

log "Downloading $asset ..."
if have curl; then
  curl -fsSL "$url" -o "$tmp/$asset" || die "download failed: $url"
elif have wget; then
  wget -qO "$tmp/$asset" "$url" || die "download failed: $url"
else
  die "need curl or wget"
fi

log "Downloading $checksum_asset ..."
if have curl; then
  curl -fsSL "$checksum_url" -o "$tmp/$checksum_asset" || die "checksum download failed: $checksum_url"
else
  wget -qO "$tmp/$checksum_asset" "$checksum_url" || die "checksum download failed: $checksum_url"
fi

if have sha256sum; then
  (cd "$tmp" && sha256sum -c "$checksum_asset") || die "checksum verification failed"
elif have shasum; then
  (cd "$tmp" && shasum -a 256 -c "$checksum_asset") || die "checksum verification failed"
else
  die "need sha256sum or shasum to verify the release"
fi

# The checksum and archive share one release channel, so checksum verification alone cannot
# authenticate the publisher. GitHub's signed provenance binds the archive digest to this exact
# repository and release workflow. An explicit opt-out is available for constrained/offline hosts.
if [ "${AAS_SKIP_ATTESTATION:-0}" != "1" ]; then
  fetch="curl -fsSL"
  have curl || fetch="wget -qO-"
  installer="$fetch https://raw.githubusercontent.com/open330/aas/main/install.sh"
  # What happened, the safest way on, and what the other way gives up, together on one screen.
  stop_unverified() { # reason, then the commands that make the check possible
    log ""
    log "aas was not installed or changed: $1"
    log "The download is intact, but whether it really comes from the aas project was not checked."
    log ""
    log "Safest: let GitHub's signature prove it. $2"
    log "    $3"
    log "    $installer | sh"
    log ""
    log "To install without that proof (less safe): only an incomplete or damaged download would be"
    log "noticed, not a release that someone else had replaced."
    log "    $installer | AAS_SKIP_ATTESTATION=1 sh"
    if [ -n "${AAS_VERSION:-}${AAS_BIN_DIR:-}${AAS_DOWNLOAD_BASE:-}" ]; then
      log ""
      log "Set AAS_VERSION, AAS_BIN_DIR and AAS_DOWNLOAD_BASE again if you used them."
    fi
    exit 1
  }
  if ! have gh; then
    if have brew; then
      stop_unverified "the GitHub CLI (gh) is missing." "Install gh, sign in, then run this again:" \
        "brew install gh && gh auth login"
    fi
    stop_unverified "the GitHub CLI (gh) is missing." \
      "Install gh from https://cli.github.com, sign in, then run this again:" "gh auth login"
  fi
  case "$(gh attestation --help 2>&1 || true)" in
    *"unknown command"*) stop_unverified "this GitHub CLI (gh) is too old to check it." \
      "Update gh from https://cli.github.com, sign in, then run this again:" "gh auth login" ;;
  esac
  verified=0
  gh attestation verify "$tmp/$asset" \
    --repo "$REPO" \
    --signer-workflow "$SIGNER_WORKFLOW" \
    --deny-self-hosted-runners >/dev/null || verified=$?
  case "$verified" in
    0) ;;
    # gh returns 4 only when it has no login. `gh auth status` also fails without a network.
    4) stop_unverified "the GitHub CLI (gh) is not signed in." "Sign in, then run this again:" "gh auth login" ;;
    # This may be a release that is not ours: do not offer to skip the check.
    *) die "aas was not installed or changed: GitHub's signature for this release could not be confirmed.
If gh says \"Bad credentials\" above, run: gh auth login
Otherwise try again later; if it keeps failing, report it at https://github.com/$REPO/issues" ;;
  esac
fi

tar -xzf "$tmp/$asset" -C "$tmp" || die "extract failed"
# archive may contain the bare binary or a dir; find it.
binpath="$(find "$tmp" -type f -name "$BIN" -perm -u+x 2>/dev/null | head -n1)"
[ -z "$binpath" ] && binpath="$(find "$tmp" -type f -name "$BIN" | head -n1)"
[ -z "$binpath" ] && die "binary '$BIN' not found in archive"

install -m 0755 "$binpath" "$stage" 2>/dev/null || { cp "$binpath" "$stage"; chmod 0755 "$stage"; }
"$stage" --version >&2 || die "downloaded binary failed its execution check"
mv -f "$stage" "$bindir/$BIN" || die "could not replace $bindir/$BIN"

log "Installed $BIN -> $bindir/$BIN"
case ":$PATH:" in
  *":$bindir:"*) ;;
  *) log "note: $bindir is not on your PATH — add:  export PATH=\"$bindir:\$PATH\"" ;;
esac
"$bindir/$BIN" --version >&2 || die "installed binary failed its execution check"
