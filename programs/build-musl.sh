#!/bin/sh
# Builds the C test programs as static musl executables (no libc needed at runtime).
#   Fedora: sudo dnf install musl-gcc musl-libc-static
set -e
cd "$(dirname "$0")"
for name in hello:hello-c musl-test:musl-test init-sh:init-sh; do
    src="${name%%:*}.c"
    out="${name##*:}"
    musl-gcc -static -O2 -Wall -Wl,-z,max-page-size=0x1000 -o "$out" "$src"
    echo "built programs/$out"
done