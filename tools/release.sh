#!/usr/bin/env bash
# Build what a release holds into a folder: tools/release.sh FOLDER
# Needs Docker, and llvm-mingw on PATH. The programs for Linux are built on Ubuntu 22.04, so that they run on older systems too.
set -euo pipefail
cd "$(dirname "$0")/.."
[ -z "$(git status --porcelain)" ] || { echo 'commit first: a release is built from a commit'; exit 1; }
mkdir -p "$1"
out=$(realpath "$1") work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
git archive HEAD | tar -x -C "$(mkdir "$work/src" && echo "$work/src")"
mkdir "$work/target" "$work/cargo"
rust=$(rustc --print sysroot)

docker build -q -t hermod-release - >/dev/null <<'E'
FROM ubuntu:22.04
RUN apt-get update -qq && apt-get install -y -qq --no-install-recommends gcc g++ make cmake ca-certificates git >/dev/null
E
docker run --rm --user "$(id -u):$(id -g)" -v "$rust:/rust:ro" -v "$work:/work" -w /work/src -e HOME=/work -e CARGO_HOME=/work/cargo \
  -e CARGO_TARGET_DIR=/work/target -e CARGO_PROFILE_RELEASE_STRIP=symbols -e PATH=/rust/bin:/usr/bin:/bin hermod-release cargo build --release --locked

export CC_x86_64_pc_windows_gnullvm=x86_64-w64-mingw32-clang CXX_x86_64_pc_windows_gnullvm=x86_64-w64-mingw32-clang++ AR_x86_64_pc_windows_gnullvm=llvm-ar
windows=x86_64-pc-windows-gnullvm
# Instead of the flags in .cargo/config.toml, so those are repeated. The rest keeps the paths of this machine out.
(cd "$work/src" && RUSTFLAGS="-C target-feature=+crt-static --remap-path-prefix=$HOME/.cargo=/cargo --remap-path-prefix=$rust=/rust --remap-path-prefix=$work=/work" \
  CFLAGS_x86_64_pc_windows_gnullvm="-ffile-prefix-map=$HOME=/home" CXXFLAGS_x86_64_pc_windows_gnullvm="-ffile-prefix-map=$HOME=/home" \
  CARGO_TARGET_DIR="$work/target" CARGO_PROFILE_RELEASE_STRIP=symbols cargo build --release --locked -p hermod-client --target $windows)

linux=hermod-x86_64-linux win=hermod-client-x86_64-windows
mkdir "$work/$linux" "$work/$win"
cp -r "$work"/target/release/hermod-{core,client} LICENSE client/extension "$work/$linux"
cp -r "$work/target/$windows/release/hermod-client.exe" client/windows/install.ps1 LICENSE client/extension "$work/$win"
python3 tools/licenses.py x86_64-unknown-linux-gnu hermod-core hermod-client >"$work/$linux/THIRD-PARTY.txt"
python3 tools/licenses.py $windows hermod-client >"$work/$win/THIRD-PARTY.txt"
cp "$rust/share/doc/rust/COPYRIGHT-library.html" "$work/$linux/RUST-LIBRARY.html"
cp "$rust/share/doc/rust/COPYRIGHT-library.html" "$work/$win/RUST-LIBRARY.html"
cp "$(dirname "$(command -v x86_64-w64-mingw32-clang)")/../LICENSE.TXT" "$work/$win/LLVM-MINGW.txt"
tar -C "$work" --owner=0 --group=0 -czf "$out/$linux.tar.gz" $linux
rm -f "$out/$win.zip"
(cd "$work" && python3 -m zipfile -c "$out/$win.zip" $win)
(cd "$out" && sha256sum $linux.tar.gz $win.zip | tee SHA256SUMS)
