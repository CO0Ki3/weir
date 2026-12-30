#!/usr/bin/env bash
# Builds the archive of a release: package.sh <target> <folder>
set -euo pipefail
cd "$(dirname "$0")/.."

target=$1
out=$2
name="weir-$target"

export CARGO_PROFILE_RELEASE_LTO=fat CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1 CARGO_PROFILE_RELEASE_STRIP=symbols
program=weir
case "$target" in
  *-windows-*)
    program=weir.exe
    # Otherwise it would need a library of Visual C++ that not every computer has.
    export RUSTFLAGS="-C target-feature=+crt-static"
    ;;
esac
cargo build --release --locked --target "$target"

rm -rf "${out:?}/$name"
mkdir -p "$out/$name/scripts"
cp "target/$target/release/$program" "$out/$name/"
cp README.md CHANGELOG.md LICENSE "$out/$name/"
# What SQL Server and Oracle need to write their schema and log.
cp scripts/*.sql "$out/$name/scripts/"
python3 scripts/licenses.py "$target" > "$out/$name/THIRD-PARTY.txt"
cp "$(rustc --print sysroot)/share/doc/rust/COPYRIGHT-library.html" "$out/$name/"

cd "$out"
tar -czf "$name.tar.gz" "$name"
if command -v sha256sum > /dev/null; then sha256sum "$name.tar.gz"; else shasum -a 256 "$name.tar.gz"; fi > "$name.tar.gz.sha256"
rm -r "$name"
