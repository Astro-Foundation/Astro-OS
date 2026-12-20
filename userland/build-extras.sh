#!/usr/bin/env bash
# Builds extra static musl programs for AstroOS and installs them into initramfs/.
#
#   ./userland/build-extras.sh                # build everything
#   ./userland/build-extras.sh lua jq         # only these steps
#   ./userland/build-extras.sh list           # show step names
#   MUSL_CC=/path/to/musl-gcc ./userland/build-extras.sh ...
#
# Each step is independent: a failure is reported at the end and does not stop the others.
# Afterwards run ./run.sh (it repacks initramfs/ into the boot tarball).
#
# Host needs: musl-gcc (Fedora: musl-gcc musl-libc-static), curl, make, tar, xz, bzip2, and gcc/binutils
# (strip/readelf). Nothing is installed on the host.
set -uo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
W="$ROOT/target/extras"
BIN="$ROOT/initramfs/bin"
JOBS="$(nproc)"
MUSL_CC="${MUSL_CC:-musl-gcc}"
LDF="-static -Wl,-z,max-page-size=0x1000"   # same page-size flag the other AstroOS builds use

# Pinned versions (bump here). Sources are cached in target/extras/<name>/.
LUA_VER=5.4.7
MICROPYTHON_VER=1.24.1
TCC_VER=0.9.27
JQ_VER=1.7.1
SQLITE_YEAR=2024
SQLITE_ID=3460100            # = 3.46.1
ZLIB_VER=1.3.1
XZ_VER=5.4.6
ZSTD_VER=1.5.6

ALL_STEPS="busybox tools lua jq sqlite zlib xz zstd micropython tcc"

die()  { echo "error: $*" >&2; exit 1; }
warn() { echo "warning: $*" >&2; }
need() { command -v "$1" >/dev/null 2>&1 || die "missing host tool: $1"; }

# fetch URL [outfile] - download once, keep in the current directory.
fetch() {
    local url="$1" out="${2:-$(basename "$1")}"
    [ -s "$out" ] || { curl -fL --retry 3 -o "$out.part" "$url" && mv "$out.part" "$out"; }
}
# unpack ARCHIVE DIR - extract only if DIR is missing.
unpack() { [ -d "$2" ] || tar xf "$1"; }

# A dynamically linked binary cannot run on AstroOS (no ld.so), so refuse to install one.
check_static() {
    [ -f "$1" ] || { echo "error: build did not produce $1" >&2; return 1; }
    if readelf -lW "$1" 2>/dev/null | grep -q INTERP; then
        echo "error: $1 is dynamically linked; AstroOS has no dynamic loader" >&2
        return 1
    fi
}
# install_bin BUILT_FILE NAME [DEST_DIR]
install_bin() {
    local src="$1" name="$2" dir="${3:-$BIN}" tmp
    check_static "$src" || return 1
    tmp="$(mktemp)"
    strip -o "$tmp" "$src" 2>/dev/null || cp "$src" "$tmp"
    install -D -m755 "$tmp" "$dir/$name"
    rm -f "$tmp"
    echo "installed ${dir#$ROOT/}/$name ($(wc -c < "$dir/$name") bytes)"
}

# ---------------------------------------------------------------------------------------------------
step_busybox() {   # vi awk sed grep find tar gzip less top ps watch diff hexdump httpd ...
    sh "$ROOT/userland/build-busybox.sh"
}

step_tools() {     # your own C programs: userland/tools/*.c -> initramfs/bin/<name>
    local f n
    for f in "$ROOT"/userland/tools/*.c; do
        [ -e "$f" ] || continue
        n="$(basename "$f" .c)"
        $MUSL_CC -O2 -Wall $LDF -o "$W/$n" "$f"
        install_bin "$W/$n" "$n"
    done
}

step_lua() {
    mkdir -p "$W/lua" && cd "$W/lua"
    fetch "https://www.lua.org/ftp/lua-$LUA_VER.tar.gz"
    unpack "lua-$LUA_VER.tar.gz" "lua-$LUA_VER"
    cd "lua-$LUA_VER/src"
    make clean >/dev/null 2>&1 || true
    # No readline, no dlopen. LUA_USE_POSIX gives mkstemp/popen/etc.
    make -j"$JOBS" lua luac CC="$MUSL_CC -std=gnu99" SYSCFLAGS="-DLUA_USE_POSIX" SYSLIBS="" MYLDFLAGS="$LDF"
    install_bin lua lua
    install_bin luac luac
}

step_jq() {
    mkdir -p "$W/jq" && cd "$W/jq"
    fetch "https://github.com/jqlang/jq/releases/download/jq-$JQ_VER/jq-$JQ_VER.tar.gz"
    unpack "jq-$JQ_VER.tar.gz" "jq-$JQ_VER"
    cd "jq-$JQ_VER"
    make distclean >/dev/null 2>&1 || true
    # -std=gnu17: GCC 15 defaults to C23, which the bundled oniguruma does not build under.
    ./configure CC="$MUSL_CC" CFLAGS="-O2 -std=gnu17" --disable-docs --disable-maintainer-mode --disable-valgrind \
        --with-oniguruma=builtin --enable-static --enable-all-static --disable-shared
    make -j"$JOBS" LDFLAGS="-all-static -Wl,-z,max-page-size=0x1000"
    install_bin jq jq
}

step_sqlite() {    # shell + amalgamation, no threads, no extension loading
    mkdir -p "$W/sqlite" && cd "$W/sqlite"
    fetch "https://www.sqlite.org/$SQLITE_YEAR/sqlite-autoconf-$SQLITE_ID.tar.gz"
    unpack "sqlite-autoconf-$SQLITE_ID.tar.gz" "sqlite-autoconf-$SQLITE_ID"
    cd "sqlite-autoconf-$SQLITE_ID"
    $MUSL_CC -O2 -DSQLITE_THREADSAFE=0 -DSQLITE_OMIT_LOAD_EXTENSION ${SQLITE_FLAGS:-} \
        shell.c sqlite3.c -lm $LDF -o sqlite3
    install_bin sqlite3 sqlite3
}

step_zlib() {      # minigzip (gzip-compatible CLI) + the zlib self-test program
    mkdir -p "$W/zlib" && cd "$W/zlib"
    fetch "https://github.com/madler/zlib/releases/download/v$ZLIB_VER/zlib-$ZLIB_VER.tar.gz"
    unpack "zlib-$ZLIB_VER.tar.gz" "zlib-$ZLIB_VER"
    cd "zlib-$ZLIB_VER"
    CC="$MUSL_CC" CFLAGS="-O2" ./configure --static
    make -j"$JOBS" minigzip example LDFLAGS="$LDF"
    install_bin minigzip minigzip
    install_bin example zlib-example
}

step_xz() {        # threads disabled to keep the minimal userland build smaller
    mkdir -p "$W/xz" && cd "$W/xz"
    fetch "https://github.com/tukaani-project/xz/releases/download/v$XZ_VER/xz-$XZ_VER.tar.gz"
    unpack "xz-$XZ_VER.tar.gz" "xz-$XZ_VER"
    cd "xz-$XZ_VER"
    [ -f Makefile ] || ./configure CC="$MUSL_CC" CFLAGS="-O2" LDFLAGS="$LDF" --disable-shared --enable-static \
        --disable-nls --disable-threads --disable-doc --disable-scripts --disable-lzmainfo \
        --disable-lzmadec --disable-xzdec
    make -j"$JOBS"
    # libtool drops plain -static; relink the binary with -all-static.
    rm -f src/xz/xz
    make -C src/xz LDFLAGS="-all-static -Wl,-z,max-page-size=0x1000"
    install_bin src/xz/xz xz
}

step_zstd() {
    mkdir -p "$W/zstd" && cd "$W/zstd"
    fetch "https://github.com/facebook/zstd/releases/download/v$ZSTD_VER/zstd-$ZSTD_VER.tar.gz"
    unpack "zstd-$ZSTD_VER.tar.gz" "zstd-$ZSTD_VER"
    cd "zstd-$ZSTD_VER"
    make -C programs clean >/dev/null 2>&1 || true
    make -C programs -j"$JOBS" zstd CC="$MUSL_CC" LDFLAGS="$LDF" ZSTD_LEGACY_SUPPORT=0 \
        HAVE_THREAD=0 HAVE_PTHREAD=0 HAVE_ZLIB=0 HAVE_LZMA=0 HAVE_LZ4=0
    install_bin programs/zstd zstd
}

step_micropython() {   # unix port, static. Most likely step to need a tweak (its Makefile has many knobs).
    mkdir -p "$W/micropython" && cd "$W/micropython"
    fetch "https://micropython.org/resources/source/micropython-$MICROPYTHON_VER.tar.xz"
    unpack "micropython-$MICROPYTHON_VER.tar.xz" "micropython-$MICROPYTHON_VER"
    cd "micropython-$MICROPYTHON_VER"
    make -C mpy-cross -j"$JOBS" CWARN="-Wall"       # runs on the host: plain gcc; no -Werror
    make -C ports/unix -j"$JOBS" CC="$MUSL_CC" CWARN="-Wall" \
        MICROPY_PY_FFI=0 MICROPY_PY_BTREE=0 MICROPY_PY_SSL=0 MICROPY_PY_THREAD=0 \
        LDFLAGS_EXTRA="$LDF"
    install_bin ports/unix/build-standard/micropython micropython
}

step_tcc() {       # compiler + the musl headers/libs it needs, so you can compile C *on* AstroOS
    mkdir -p "$W/tcc" && cd "$W/tcc"
    fetch "https://download.savannah.gnu.org/releases/tinycc/tcc-$TCC_VER.tar.bz2"
    unpack "tcc-$TCC_VER.tar.bz2" "tcc-$TCC_VER"
    cd "tcc-$TCC_VER"
    if [ ! -f config.mak ]; then
        ./configure --cc="$MUSL_CC" --extra-cflags="-O2" --extra-ldflags="$LDF" --config-musl \
            --prefix=/usr --tccdir=/usr/lib/tcc --libpaths=/usr/lib --crtprefix=/usr/lib \
            --sysincludepaths=/usr/lib/tcc/include:/usr/include
    fi
    make -j1 tcc libtcc1.a
    local U="$ROOT/initramfs/usr"
    install_bin tcc tcc "$U/bin"
    mkdir -p "$U/lib/tcc/include"
    cp -f libtcc1.a "$U/lib/tcc/"
    cp -f include/*.h "$U/lib/tcc/include/"

    # musl headers + C runtime + libc.a from the host's musl install
    local libc crtdir inc="" d
    libc="$($MUSL_CC -print-file-name=libc.a)"
    if [ ! -f "$libc" ]; then
        libc=""
        for d in ${MUSL_LIBDIR:-} /usr/lib/musl/lib /usr/lib64/musl /usr/lib/musl /usr/local/musl/lib /usr/musl/lib; do
            [ -f "$d/libc.a" ] && { libc="$d/libc.a"; break; }
        done
    fi
    [ -n "$libc" ] || libc="$(find /usr /opt -name libc.a -path '*musl*' 2>/dev/null | head -n1)"
    [ -f "$libc" ] || die "cannot find musl libc.a (install musl-libc-static, or set MUSL_LIBDIR=/dir/with/libc.a)"
    crtdir="$(dirname "$libc")"
    for d in ${MUSL_INCDIR:-} $(echo | $MUSL_CC -E -x c -v - 2>&1 | sed -n '/search starts here/,/End of search/p' | grep '^ /') \
             /usr/include/musl /usr/lib/musl/include /usr/local/musl/include; do
        [ -f "$d/bits/alltypes.h" ] && { inc="$d"; break; }
    done
    [ -n "$inc" ] || inc="$(dirname "$(dirname "$(find /usr -path '*musl*' -name alltypes.h 2>/dev/null | head -n1)")")"
    [ -f "$inc/bits/alltypes.h" ] || die "cannot find musl headers (install musl-devel, or set MUSL_INCDIR=/dir/with/bits/alltypes.h)"
    for f in crt1.o crti.o crtn.o; do [ -f "$crtdir/$f" ] || die "missing $crtdir/$f"; done
    mkdir -p "$U/include" "$U/lib"
    cp -rL "$inc/." "$U/include/"
    cp -f "$libc" "$crtdir"/crt1.o "$crtdir"/crti.o "$crtdir"/crtn.o "$U/lib/"
    echo "installed musl headers from $inc and libc.a/crt*.o from $crtdir into initramfs/usr"
}

# ---------------------------------------------------------------------------------------------------
if [ "${1:-}" = list ]; then echo $ALL_STEPS; exit 0; fi
steps="${*:-$ALL_STEPS}"
for s in $steps; do declare -F "step_$s" >/dev/null || die "unknown step '$s' (try: list)"; done
for t in curl make tar strip readelf "$MUSL_CC"; do need "$t"; done
mkdir -p "$W" "$BIN"

ok=""; bad=""
for s in $steps; do
    echo; echo "===== $s ====="
    if ( set -e; "step_$s" ); then ok="$ok $s"; else bad="$bad $s"; fi
done

echo; echo "===== summary ====="
[ -n "$ok" ]  && echo "built:$ok"
[ -n "$bad" ] && echo "FAILED:$bad   (re-run just those with: $0$bad)"
echo "next: ./run.sh   (repacks initramfs/ and boots)"
[ -z "$bad" ]