#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

APP_NAME="Cleaner"
CASK="cleaner"
REPO="its-ash/cleaner"
TAP="${TAP:-$ROOT/../homebrew-tap}"
LLM_URL="${LLM_URL:-http://127.0.0.1:9694/v1/chat/completions}"
LLM_MODEL="${LLM_MODEL:-router/text}"
EXPLICIT_VERSION="${VERSION:-}"

die() { echo "deploy: $*" >&2; exit 1; }

for tool in git gh cargo swift curl python3; do
  command -v "$tool" >/dev/null || die "$tool is not installed"
done
gh auth status >/dev/null 2>&1 || die "gh CLI is not authenticated"
[[ -d "$TAP/.git" && -x "$TAP/scripts/release.sh" ]] || die "homebrew-tap not found at $TAP"

git checkout main

tag_exists() {
  local v="$1"
  git rev-parse -q --verify "refs/tags/v$v" >/dev/null 2>&1 && return 0
  git ls-remote --exit-code --tags origin "refs/tags/v$v" >/dev/null 2>&1 && return 0
  return 1
}

CURRENT="$(sed -n 's/^version *= *"\(.*\)"/\1/p' Cargo.toml | head -1)"
[[ -n "$CURRENT" ]] || die "could not read version from Cargo.toml"

if [[ -n "$EXPLICIT_VERSION" ]]; then
  [[ "$EXPLICIT_VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "bad VERSION: $EXPLICIT_VERSION"
  ! tag_exists "$EXPLICIT_VERSION" || die "v$EXPLICIT_VERSION already exists"
  TARGET="$EXPLICIT_VERSION"
else
  TARGET="$CURRENT"
  while tag_exists "$TARGET"; do
    TARGET="$(echo "$TARGET" | awk -F. '{printf "%d.%d.%d", $1, $2, $3 + 1}')"
  done
fi

WORK="$(mktemp -d)"
COMMITTED=0
cp Cargo.toml Cargo.lock "$WORK/"
cleanup() {
  if [[ "$COMMITTED" -eq 0 ]]; then
    git reset -q 2>/dev/null || true
    cp "$WORK/Cargo.toml" "$WORK/Cargo.lock" "$ROOT/"
    echo "deploy: stopped; restored Cargo.toml and Cargo.lock" >&2
  fi
  rm -rf "$WORK"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

if [[ "$TARGET" != "$CURRENT" ]]; then
  awk -v v="$TARGET" '!done && /^version = / { print "version = \"" v "\""; done = 1; next } { print }' \
    "$WORK/Cargo.toml" > Cargo.toml
  echo "==> Bumped version: $CURRENT -> $TARGET"
else
  echo "==> Version: $TARGET"
fi

echo "==> Running cargo test"
cargo test -q

echo "==> Running swift test"
swift test --package-path "$ROOT/app" -q

echo "==> Building release bundle"
scripts/bundle.sh
ZIP="$ROOT/build/$APP_NAME-$TARGET-macos.zip"
[[ -f "$ZIP" ]] || die "missing release archive: $ZIP"

git add -A

ENDPOINT="${LLM_URL%/}"
[[ "$ENDPOINT" == */chat/completions ]] || ENDPOINT="$ENDPOINT/chat/completions"

MSG="$(git diff --cached -- . ':(exclude)Cargo.lock' | python3 -c '
import json, sys, urllib.request
diff = sys.stdin.read()[:12000]
if not diff.strip():
    sys.exit(0)
payload = {
    "model": sys.argv[2],
    "temperature": 0.2,
    "messages": [
        {"role": "system", "content": "Generate one concise conventional commit message for the git diff. Output ONLY the commit message, no quotes, no markdown, no explanation."},
        {"role": "user", "content": diff},
    ],
}
req = urllib.request.Request(sys.argv[1], data=json.dumps(payload).encode(), headers={"Content-Type": "application/json"})
with urllib.request.urlopen(req, timeout=30) as resp:
    text = json.loads(resp.read())["choices"][0]["message"]["content"].strip()
for line in text.splitlines():
    line = line.strip().strip("\"\x27`")
    if line and not line.startswith("```"):
        print(line)
        break
' "$ENDPOINT" "$LLM_MODEL" 2>/dev/null || true)"

git diff --cached --quiet || git commit -m "${MSG:-chore: release v$TARGET}"
git tag -a "v$TARGET" -m "$APP_NAME $TARGET"
COMMITTED=1

git push --atomic origin main "v$TARGET"

gh release create "v$TARGET" "$ZIP" \
  -R "$REPO" \
  --title "$APP_NAME $TARGET" \
  --generate-notes \
  --verify-tag

(
  cd "$TAP"
  git pull --ff-only -q
  scripts/release.sh "$CASK" "$TARGET" "$ZIP"
  git add "Casks/$CASK.rb"
  git diff --cached --quiet || git commit -m "$CASK $TARGET"
  git push origin main
)

echo "==> Deployed $APP_NAME $TARGET"
