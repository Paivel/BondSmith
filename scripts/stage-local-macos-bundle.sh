#!/usr/bin/env bash
# Stage a local macOS BondSmith.app bundle with:
#   - Contents/Frameworks/libchem_rdkit.dylib (chmod 0755)
#   - Contents/Resources/{styles,assets,samples}
#   - Real Mach-O Contents/MacOS/bondsmith-mcp (chmod 0755)
# Then sign inside-out WITHOUT `--deep` and run `--verify-rdkit` on the resulting `.app`.
#
# Usage:
#   scripts/stage-local-macos-bundle.sh [APP_PATH] [--target <rust-triple>]
#
# Optional environment variables:
#   APPLE_SIGNING_IDENTITY  Developer ID Application identity (defaults to ad-hoc `-`)
#   BONDSMITH_RDKIT_LIB     Explicit path to libchem_rdkit.dylib (overrides local dist / fetch)
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
APP_PATH=""
RUST_TARGET=""

while [ "$#" -gt 0 ]; do
  case "$1" in
    --target)
      shift
      if [ "$#" -eq 0 ]; then
        echo "error: --target requires a Rust target triple (e.g. aarch64-apple-darwin or x86_64-apple-darwin)" >&2
        exit 2
      fi
      RUST_TARGET="$1"
      ;;
    -h|--help)
      sed -n '2,12p' "${BASH_SOURCE[0]}"
      exit 0
      ;;
    *)
      if [ -z "$APP_PATH" ]; then
        APP_PATH="$1"
      else
        echo "error: unexpected argument '$1'" >&2
        exit 2
      fi
      ;;
  esac
  shift
done

if [ -z "$APP_PATH" ]; then
  if [ -n "$RUST_TARGET" ]; then
    APP_PATH="${REPO_ROOT}/apps/desktop/src-tauri/target/${RUST_TARGET}/release/bundle/macos/BondSmith.app"
  else
    APP_PATH="${REPO_ROOT}/apps/desktop/src-tauri/target/release/bundle/macos/BondSmith.app"
  fi
fi

if [ ! -d "$APP_PATH" ]; then
  echo "error: BondSmith.app not found at '${APP_PATH}'" >&2
  echo "Build the .app bundle first (e.g. cd apps/desktop && pnpm tauri build --bundles app)." >&2
  exit 1
fi

BRIDGE_TARGET=""
case "${RUST_TARGET:-$(uname -m)}" in
  aarch64-apple-darwin|arm64) BRIDGE_TARGET="darwin-arm64" ;;
  x86_64-apple-darwin|x86_64) BRIDGE_TARGET="darwin-x64" ;;
  *) BRIDGE_TARGET="darwin-arm64" ;;
esac

# 1. Locate or fetch libchem_rdkit.dylib
RDKIT_DYLIB="${BONDSMITH_RDKIT_LIB:-${REPO_ROOT}/native/rdkit-bridge/build/dist/lib/libchem_rdkit.dylib}"
if [ ! -f "$RDKIT_DYLIB" ]; then
  echo "libchem_rdkit.dylib not found at '${RDKIT_DYLIB}'; fetching prebuilt (${BRIDGE_TARGET})..."
  "${REPO_ROOT}/native/rdkit-bridge/scripts/fetch-prebuilt.sh" "$BRIDGE_TARGET"
  RDKIT_DYLIB="${REPO_ROOT}/native/rdkit-bridge/build/dist/lib/libchem_rdkit.dylib"
fi
if [ ! -f "$RDKIT_DYLIB" ]; then
  echo "error: libchem_rdkit.dylib still missing after fetch: '${RDKIT_DYLIB}'" >&2
  exit 1
fi

# 2. Build real Mach-O bondsmith-mcp binary
CARGO_ARGS=(build --release --locked -p bondsmith-ai --bin bondsmith-mcp)
if [ -n "$RUST_TARGET" ]; then
  CARGO_ARGS+=(--target "$RUST_TARGET")
  MCP_SRC="${REPO_ROOT}/target/${RUST_TARGET}/release/bondsmith-mcp"
else
  MCP_SRC="${REPO_ROOT}/target/release/bondsmith-mcp"
fi
echo "Building real Mach-O bondsmith-mcp (${CARGO_ARGS[*]})..."
(cd "$REPO_ROOT" && cargo "${CARGO_ARGS[@]}")
test -f "$MCP_SRC"
if command -v file >/dev/null 2>&1; then
  file "$MCP_SRC" | grep -q "Mach-O" || {
    echo "error: expected Mach-O binary at '${MCP_SRC}', got: $(file "$MCP_SRC")" >&2
    exit 1
  }
fi

# 3. Stage Contents/Frameworks, Contents/MacOS/bondsmith-mcp, and Contents/Resources/{styles,assets,samples}
mkdir -p "$APP_PATH/Contents/Frameworks" "$APP_PATH/Contents/Resources"
cp "$RDKIT_DYLIB" "$APP_PATH/Contents/Frameworks/libchem_rdkit.dylib"
chmod 0755 "$APP_PATH/Contents/Frameworks"
chmod 0755 "$APP_PATH/Contents/Frameworks/libchem_rdkit.dylib"

cp "$MCP_SRC" "$APP_PATH/Contents/MacOS/bondsmith-mcp"
chmod 0755 "$APP_PATH/Contents/MacOS/bondsmith-mcp"

RES_DIR="$APP_PATH/Contents/Resources"
rm -rf "$RES_DIR/styles" "$RES_DIR/assets" "$RES_DIR/samples"
mkdir -p "$RES_DIR/styles" "$RES_DIR/assets/fonts" "$RES_DIR/assets/licenses" "$RES_DIR/samples/bmrb"
cp "${REPO_ROOT}"/config/styles/*.toml "$RES_DIR/styles/"
cp -R "${REPO_ROOT}"/assets/fonts/. "$RES_DIR/assets/fonts/"
cp "${REPO_ROOT}/LICENSE" "$RES_DIR/assets/licenses/LICENSE-BondSmith.txt"
if [ -d "${REPO_ROOT}/native/rdkit-bridge/build/dist/share/licenses" ]; then
  mkdir -p "$RES_DIR/assets/licenses/rdkit-bridge"
  cp -R "${REPO_ROOT}/native/rdkit-bridge/build/dist/share/licenses/." "$RES_DIR/assets/licenses/rdkit-bridge/"
fi
# Remove TTFs already embedded via include_bytes! in chem-layout (keep PROVENANCE.md & licenses).
rm -f \
  "$RES_DIR/assets/fonts/arimo/Arimo-Regular.ttf" \
  "$RES_DIR/assets/fonts/arimo/Arimo-Bold.ttf" \
  "$RES_DIR/assets/fonts/arimo/Arimo-Italic.ttf" \
  "$RES_DIR/assets/fonts/arimo/Arimo-BoldItalic.ttf" \
  "$RES_DIR/assets/fonts/inter/Inter-Regular.ttf" \
  "$RES_DIR/assets/fonts/inter/Inter-Bold.ttf"
for fx in bmse000427_1H bmse000001_13C bmse012583_1H_baseopt bmse000427_DEPT135; do
  if [ -d "${REPO_ROOT}/tests/oracle/fixtures/bmrb/${fx}" ]; then
    cp -R "${REPO_ROOT}/tests/oracle/fixtures/bmrb/${fx}" "$RES_DIR/samples/bmrb/"
  fi
done

# 4. Sign inside-out WITHOUT `--deep`: dylib -> bondsmith-mcp -> main app binary -> .app
MAIN_BIN_NAME="$(basename "$(find "$APP_PATH/Contents/MacOS" -maxdepth 1 -type f ! -name 'bondsmith-mcp' | head -n 1)")"
if [ -z "$MAIN_BIN_NAME" ]; then
  echo "error: could not locate main executable inside '${APP_PATH}/Contents/MacOS'" >&2
  exit 1
fi
MAIN_BIN_PATH="$APP_PATH/Contents/MacOS/${MAIN_BIN_NAME}"

SIGN_ID="${APPLE_SIGNING_IDENTITY:--}"
if [ "$SIGN_ID" = "-" ]; then
  echo "Ad-hoc signing BondSmith.app inside-out (without --deep)..."
  codesign --force --sign - "$APP_PATH/Contents/Frameworks/libchem_rdkit.dylib"
  codesign --force --sign - "$APP_PATH/Contents/MacOS/bondsmith-mcp"
  codesign --force --sign - "$MAIN_BIN_PATH"
  codesign --force --sign - "$APP_PATH"
  codesign --verify --deep --strict "$APP_PATH"
else
  echo "Signing BondSmith.app inside-out (without --deep) with '${SIGN_ID}'..."
  codesign --force --options runtime --timestamp --sign "$SIGN_ID" "$APP_PATH/Contents/Frameworks/libchem_rdkit.dylib"
  codesign --force --options runtime --timestamp --sign "$SIGN_ID" "$APP_PATH/Contents/MacOS/bondsmith-mcp"
  codesign --force --options runtime --timestamp --sign "$SIGN_ID" "$MAIN_BIN_PATH"
  codesign --force --options runtime --timestamp --sign "$SIGN_ID" "$APP_PATH"
  codesign --verify --deep --strict --verbose=2 "$APP_PATH"
fi

# 5. Verify bundled RDKit bridge from /tmp with BONDSMITH_RDKIT_LIB unset
ABS_MAIN_BIN="$(cd "$APP_PATH/Contents/MacOS" && pwd)/${MAIN_BIN_NAME}"
echo "Verifying bundled RDKit bridge via --verify-rdkit..."
(cd /tmp && env -u BONDSMITH_RDKIT_LIB "$ABS_MAIN_BIN" --verify-rdkit)
echo "Staged, signed, and verified: ${APP_PATH}"
