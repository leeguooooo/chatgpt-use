#!/bin/sh
# scripts/release-assets.sh adds the shared names and keeps the ones installed versions ask for.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
fail() { echo "FAIL: $*" >&2; exit 1; }
while read -r old new; do
  rm -rf "$dir/r"; mkdir "$dir/r"
  echo "$old" > "$dir/r/$old"
  sh "$here/release-assets.sh" "$dir/r"
  cmp -s "$dir/r/$old" "$dir/r/$new" || fail "$old has no identical $new"
  for f in "$old" "$new"; do
    [ "$(awk '{print $2}' "$dir/r/$f.sha256")" = "$f" ] || fail "$f.sha256 does not name $f"
    grep -q "  $f\$" "$dir/r/SHA256SUMS" || fail "SHA256SUMS misses $f"
  done
  (cd "$dir/r" && if command -v sha256sum >/dev/null 2>&1; then sha256sum -c SHA256SUMS; else shasum -a 256 -c SHA256SUMS; fi) >/dev/null || fail "checksums of $old"
done <<'EOF'
chatgpt-use-aarch64-apple-darwin.tar.gz chatgpt-use-darwin-arm64.tar.gz
chatgpt-use-x86_64-apple-darwin.tar.gz chatgpt-use-darwin-x64.tar.gz
chatgpt-use-aarch64-unknown-linux-gnu.tar.gz chatgpt-use-linux-arm64.tar.gz
chatgpt-use-x86_64-unknown-linux-gnu.tar.gz chatgpt-use-linux-x64.tar.gz
chatgpt-use-x86_64-pc-windows-gnu.zip chatgpt-use-win32-x64.zip
chatgpt-use-x86_64-pc-windows-msvc.zip chatgpt-use-win32-x64.zip
EOF
echo "ok: release asset names"
