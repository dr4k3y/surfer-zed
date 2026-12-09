#!/usr/bin/env bash
# Builds the Surfer web (WASM) assets and copies them to server/assets/surfer/.
#
# Usage: scripts/build-surfer-wasm.sh [--download]
#   SURFER_REF   upstream git ref to build (default: v0.7.0)
#   --download   skip the build and fetch the upstream `wasm_artifacts` CI
#                artifact of the main branch instead (fallback, unpinned!)
set -euo pipefail

SURFER_REF="${SURFER_REF:-v0.7.0}"
SURFER_REPO="https://gitlab.com/surfer-project/surfer.git"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SRC="$ROOT/.cache/surfer-src"
OUT="$ROOT/server/assets/surfer"

prepare_out() { rm -rf "$OUT"; mkdir -p "$OUT"; }

if [ "${1:-}" = "--download" ]; then
  tmp="$(mktemp -d)"
  curl -fL "https://gitlab.com/surfer-project/surfer/-/jobs/artifacts/main/download?job=wasm_artifacts" -o "$tmp/a.zip"
  (cd "$tmp" && unzip -q a.zip)
  prepare_out
  cp -r "$tmp/surfer_wasm/." "$OUT/"
  rm -rf "$tmp"
  echo "Downloaded upstream wasm_artifacts into $OUT"
  exit 0
fi

command -v git >/dev/null || { echo "git is required" >&2; exit 1; }
if ! command -v trunk >/dev/null; then
  echo "trunk is required. Install it with: cargo install trunk --locked" >&2
  exit 1
fi
rustup target add wasm32-unknown-unknown

# Shallow clone at the pinned ref (re-clone when the ref changed).
if [ -d "$SRC/.git" ] && [ "$(cat "$SRC/.surfer-ref" 2>/dev/null)" != "$SURFER_REF" ]; then
  rm -rf "$SRC"
fi
if [ ! -d "$SRC/.git" ]; then
  mkdir -p "$ROOT/.cache"
  git clone --depth 1 --branch "$SURFER_REF" "$SURFER_REPO" "$SRC"
  echo "$SURFER_REF" > "$SRC/.surfer-ref"
fi
# Submodules (f128, instruction-decoder) are needed to resolve the cargo workspace.
git -C "$SRC" submodule update --init --depth 1

# Mirrors upstream .gitlab-ci.yml `pages_build`, minus the `vscode` feature.
# trunk cannot emit relative URLs, so build with a dummy public URL and rewrite it.
rm -rf "$SRC/surfer/dist"
(
  cd "$SRC"
  # Git Bash on Windows would rewrite "/dist" into a Windows path; disable that for trunk.
  MSYS_NO_PATHCONV=1 MSYS2_ARG_CONV_EXCL="*" RUSTFLAGS="--cfg=web_sys_unstable_apis" \
    trunk build --config=surfer/Trunk.toml index.html --release \
      --public-url /dist --features accesskit
)
DIST="$SRC/surfer/dist"
[ -f "$DIST/index.html" ] || { echo "trunk produced no index.html in $DIST" >&2; exit 1; }
sed -i.bak "s|/dist/|./|g" "$DIST/index.html" && rm -f "$DIST/index.html.bak"

prepare_out
cp -r "$DIST/." "$OUT/"

if grep -Eq "(src|href|from)=?[ ]*[\"']([a-zA-Z]:|/)" "$OUT/index.html"; then
  echo "WARNING: index.html still contains absolute paths" >&2
fi
echo "Surfer web assets ($SURFER_REF) written to $OUT"
ls -l "$OUT"
