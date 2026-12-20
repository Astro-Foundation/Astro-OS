#!/usr/bin/env bash
# Boot AstroOS headless in QEMU and report PASS/FAIL.
#
# The kernel is built with the `test-harness` feature and waits for a static
# musl regression init. The init exercises threads, mmap, signals, exec, and
# the syscall ABI before QEMU exits through isa-debug-exit.
#
#   ./test.sh                  release build
#   PROFILE=dev ./test.sh      debug build
#   TIMEOUT=120 ./test.sh      allow more time (seconds, default 90)
#
# Exit status: 0 pass, 1 fail, 2 timeout, 3 build/launch error.
set -u
cd "$(dirname "$0")"

TIMEOUT="${TIMEOUT:-90}"
MUSL_CC="${MUSL_CC:-musl-gcc}"
if ! command -v "$MUSL_CC" >/dev/null 2>&1; then
    echo "missing musl compiler: $MUSL_CC" >&2
    exit 3
fi
mkdir -p target/userland
if ! "$MUSL_CC" -static -pthread -O2 -Wall -Wextra \
    -Wl,-z,max-page-size=0x1000 userland/tests/system_regression.c \
    -o target/userland/system-regression; then
    echo "could not build the userland regression suite" >&2
    exit 3
fi
if ! "$MUSL_CC" -fPIE -nostdlib -static-pie -Wl,-e,_start \
    -Wl,--build-id=none userland/tests/static_pie.c \
    -o target/userland/static-pie-test; then
    echo "could not build the static PIE relocation smoke test" >&2
    exit 3
fi
SERIAL_LOG="$(mktemp /tmp/astroos-test-serial.XXXXXX.log)"
if [ "${KEEP_SERIAL_LOG:-0}" = 1 ]; then
    echo "serial log: $SERIAL_LOG"
else
    trap 'rm -f "$SERIAL_LOG"' EXIT
fi

TIMEOUT_CMD=(timeout)
if timeout --foreground 0 true >/dev/null 2>&1; then
    TIMEOUT_CMD=(timeout --foreground)
fi

FEATURES="${FEATURES:+$FEATURES,}test-harness" \
INIT_BIN="$PWD/target/userland/system-regression" \
    HEADLESS=1 \
    SERIAL="file:${SERIAL_LOG}" \
    QEMU_WRAPPER="${TIMEOUT_CMD[*]} $TIMEOUT" \
    ./run.sh >/dev/null
status=$?

cat "$SERIAL_LOG"

case "$status" in
    33)  echo "== PASS =="; exit 0 ;;
    35)  echo "== FAIL (a FAIL line was logged or the kernel panicked) =="; exit 1 ;;
    124) echo "== TIMEOUT after ${TIMEOUT}s =="; exit 2 ;;
    *)   echo "== ERROR (exit status $status; build or launch problem) =="; exit 3 ;;
esac
