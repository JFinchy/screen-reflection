#!/usr/bin/env bash
set -euo pipefail

usage() {
  cat <<'EOF'
Usage:
  npm run install:local [-- --reset-tcc]
  MACOS_SIGNING_IDENTITY="<Certificate Name>" npm run install:local [-- --reset-tcc]

Builds Screen Reflection.app signed with a stable local code-signing
identity (never ad-hoc), verifies the signature, and installs it to
/Applications/Screen Reflection.app so macOS keeps your Screen Recording grant.

Options:
  --reset-tcc   Reset Screen Recording, Accessibility, and Apple Events permissions for com.jacobfinch.screen-reflection
  -h, --help    Show this help message
EOF
}

RESET_TCC=0
while (($# > 0)); do
  case "$1" in
    --reset-tcc)
      RESET_TCC=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "Unknown option: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$REPO_ROOT"

IDENTITY="${MACOS_SIGNING_IDENTITY:-}"
if [[ -z "$IDENTITY" ]]; then
  IDENTITIES=()
  while IFS= read -r line; do
    [[ -n "$line" ]] && IDENTITIES+=("$line")
  done < <(
    security find-identity -v -p codesigning 2>/dev/null \
      | sed -nE 's/^[[:space:]]*[0-9]+\)[[:space:]]+[0-9A-Fa-f]{40}[[:space:]]+"([^"]+)".*/\1/p' \
      | awk '!seen[$0]++'
  )

  if ((${#IDENTITIES[@]} == 0)); then
    echo "No valid code-signing identity found in Keychain." >&2
    echo "Create a self-signed Code Signing certificate in Keychain Access (or pass MACOS_SIGNING_IDENTITY=\"...\")." >&2
    exit 1
  elif ((${#IDENTITIES[@]} > 1)); then
    echo "Multiple code-signing identities found; specify which one to use with MACOS_SIGNING_IDENTITY:" >&2
    for id in "${IDENTITIES[@]}"; do
      echo "  - $id" >&2
    done
    exit 1
  else
    IDENTITY="${IDENTITIES[0]}"
    echo "Using local signing identity: $IDENTITY"
  fi
else
  echo "Using MACOS_SIGNING_IDENTITY: $IDENTITY"
fi

CONFIG_JSON="$(node -e 'console.log(JSON.stringify({bundle:{createUpdaterArtifacts:false,macOS:{signingIdentity:process.argv[1]}}}))' "$IDENTITY")"

osascript -e 'tell application "Screen Reflection" to quit' >/dev/null 2>&1 || true
if pgrep -x screen-reflection >/dev/null 2>&1; then
  for _ in 1 2 3 4 5 6 7 8 9 10; do
    pgrep -x screen-reflection >/dev/null 2>&1 || break
    sleep 0.2
  done
  if pgrep -x screen-reflection >/dev/null 2>&1; then
    pkill -x screen-reflection || true
  fi
fi

npm run tauri build -- --bundles app --config "$CONFIG_JSON"

BUILT_APP="$REPO_ROOT/src-tauri/target/release/bundle/macos/Screen Reflection.app"
INSTALLED_APP="/Applications/Screen Reflection.app"

codesign --verify --deep --strict "$BUILT_APP"
SIG_INFO="$(codesign -dv --requirements - "$BUILT_APP" 2>&1)"
if grep -qE 'Signature=adhoc|linker-signed' <<<"$SIG_INFO"; then
  echo "Error: built app appears to be ad-hoc or linker-signed; refusing to install." >&2
  echo "$SIG_INFO" >&2
  exit 1
fi

rm -rf "$INSTALLED_APP"
cp -R "$BUILT_APP" "$INSTALLED_APP"
codesign --verify --deep --strict "$INSTALLED_APP"

if ((RESET_TCC == 1)); then
  tccutil reset ScreenCapture com.jacobfinch.screen-reflection
  tccutil reset Accessibility com.jacobfinch.screen-reflection
  tccutil reset AppleEvents com.jacobfinch.screen-reflection
  echo "Reset ScreenCapture, Accessibility, and AppleEvents TCC permissions for com.jacobfinch.screen-reflection."
fi

echo "Installed signed app to $INSTALLED_APP:"
codesign -dv --requirements - "$INSTALLED_APP" 2>&1 | grep -E '^(Authority=|Identifier=|#? ?designated =>)' || true
echo "Launch /Applications/Screen Reflection.app to use or grant Screen Recording permission."
