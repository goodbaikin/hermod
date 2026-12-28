#!/usr/bin/env bash
# Build the client for Windows and run its tests there: client/test-windows.sh SSH_HOST
set -euo pipefail
host=$1
cd "$(dirname "$0")/.."
export CC_x86_64_pc_windows_gnullvm=x86_64-w64-mingw32-clang CXX_x86_64_pc_windows_gnullvm=x86_64-w64-mingw32-clang++ AR_x86_64_pc_windows_gnullvm=llvm-ar
target=x86_64-pc-windows-gnullvm
cargo build --release -p hermod-client --target $target
tests=$(cargo test --release -p hermod-client --target $target --no-run --message-format=json | grep -oE '"executable":"[^"]+"' | tail -1 | cut -d'"' -f4)
scp -q "$tests" "$1:AppData/Local/Temp/hermod-tests.exe"
trap 'ssh "$host" "cmd /c del %TEMP%\\hermod-tests.exe"' EXIT
ssh "$1" 'cmd /c "cd /d %TEMP% && hermod-tests.exe --show-output"'
