#!/bin/sh
# Builds a static Bash with musl-gcc and installs it to initramfs/bin/bash.
set -e
VER=5.2.37
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
B="$ROOT/target/bash"
mkdir -p "$B"
cd "$B"
[ -f bash-$VER.tar.gz ] || curl -LO https://ftp.gnu.org/gnu/bash/bash-$VER.tar.gz
[ -d bash-$VER ] || tar xf bash-$VER.tar.gz
cd bash-$VER
if [ ! -f Makefile ]; then
    CC=musl-gcc CFLAGS="-O2 -std=gnu17 -Wno-implicit-function-declaration" \
    LDFLAGS="-static -Wl,-z,max-page-size=0x1000" \
    bash_cv_termcap_lib=gnutermcap \
    ./configure --host=x86_64-linux-musl \
        --without-bash-malloc --disable-nls --enable-job-control \
        --enable-readline --without-installed-readline \
        --disable-net-redirections --disable-progcomp --without-curses
fi
make -j"$(nproc)"
strip -o bash.stripped bash
install -D bash.stripped "$ROOT/initramfs/bin/bash"
echo "installed initramfs/bin/bash"