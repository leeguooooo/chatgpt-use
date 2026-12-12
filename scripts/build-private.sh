#!/bin/bash
# Build serially on the shared Apple Silicon runner. Only publish a complete set.
set -euo pipefail
export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:$PATH" CARGO_BUILD_JOBS=2
export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc
tmp=$(mktemp -d "$RUNNER_TEMP/cgu.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
python3 -m venv "$tmp/venv"
export PATH="$tmp/venv/bin:$PATH"
python -m pip install --quiet ziglang==0.16.0 cargo-zigbuild==0.23.0
ln -s /opt/homebrew/opt/llvm/bin/llvm-readelf "$tmp/venv/bin/readelf"
mkdir "$tmp/out"
for target in aarch64-apple-darwin x86_64-apple-darwin x86_64-pc-windows-gnu x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu; do
  dir="target/$target/release"
  case "$target" in
    *linux*)
      cargo zigbuild --locked --release --target "$target.2.17"
      sh scripts/check-glibc-floor.sh "$dir/chatgpt-use" 2.17 ;;
    *) cargo build --locked --release --target "$target" ;;
  esac
  if [[ $target == *windows* ]]; then
    x86_64-w64-mingw32-objdump -p "$dir/chatgpt-use.exe" | grep 'DLL Name' > "$tmp/imports"
    if grep -Ei 'libgcc|libstdc|winpthread' "$tmp/imports"; then exit 1; fi
    zip -j "$tmp/out/chatgpt-use-$target.zip" "$dir/chatgpt-use.exe"
  else
    tar -czf "$tmp/out/chatgpt-use-$target.tar.gz" -C "$dir" chatgpt-use
  fi
done
cd "$tmp/out"
for asset in *.tar.gz *.zip; do shasum -a 256 "$asset" > "$asset.sha256"; done
cat *.sha256 > SHA256SUMS
shasum -a 256 -c SHA256SUMS
mv "$tmp/out" "$GITHUB_WORKSPACE/dist"
