#!/bin/sh
# Builds a static BusyBox (ash + many applets) with musl-gcc and installs it to initramfs/bin/busybox.
#   ./userland/build-busybox.sh            # default applet set (incl. network applets)
#   BB_NET=0 ./userland/build-busybox.sh   # leave out wget/nc/ping/httpd/nslookup
# ash runs applets directly (FEATURE_SH_STANDALONE + PREFER_APPLETS), so typing `vi` in ash works with no
# /bin/vi link. From Bash use `busybox vi ...`.
set -e
VER=1.37.0
BB_NET="${BB_NET:-1}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
B="$ROOT/target/busybox"
mkdir -p "$B"
cd "$B"
[ -f busybox-$VER.tar.bz2 ] || curl -fLO https://busybox.net/downloads/busybox-$VER.tar.bz2
[ -d busybox-$VER ] || tar xf busybox-$VER.tar.bz2
cd busybox-$VER
make allnoconfig HOSTCC=gcc >/dev/null
set_y() { sed -i "/^# CONFIG_$1 is not set/d;/^CONFIG_$1=/d" .config; echo "CONFIG_$1=y" >> .config; }
set_n() { sed -i "/^# CONFIG_$1 is not set/d;/^CONFIG_$1=/d" .config; echo "# CONFIG_$1 is not set" >> .config; }
set_v() { sed -i "/^CONFIG_$1=/d;/^# CONFIG_$1 is not set/d" .config; echo "CONFIG_$1=$2" >> .config; }

# --- shell ------------------------------------------------------------------------------------------
SHELL_Y="STATIC ASH SH_IS_ASH ASH_JOB_CONTROL ASH_ALIAS ASH_EXPAND_PRMT ASH_BASH_COMPAT \
  ASH_ECHO ASH_PRINTF ASH_TEST ASH_GETOPTS ASH_CMDCMD FEATURE_EDITING FEATURE_TAB_COMPLETION \
  FEATURE_SH_STANDALONE FEATURE_PREFER_APPLETS"
# --- applets from the original build -----------------------------------------------------------------
BASE_Y="LS CAT ECHO PWD CP MV RM MKDIR RMDIR TOUCH GREP SED HEAD TAIL WC SLEEP KILL ENV TRUE FALSE \
  TEST SORT UNIQ TR CUT BASENAME DIRNAME CHMOD DATE UNAME TTY STTY WHICH XARGS FIND PS HEXDUMP DD LN"
# --- new: editors, text, archives, process tools ------------------------------------------------------
NEW_Y="VI AWK FEATURE_AWK_LIBM EGREP FGREP \
  TAR FEATURE_TAR_CREATE FEATURE_TAR_FROM FEATURE_TAR_GNU_EXTENSIONS FEATURE_SEAMLESS_GZ \
  GZIP FEATURE_GZIP_DECOMPRESS GUNZIP ZCAT \
  LESS MORE TOP WATCH DIFF CMP PATCH HD XXD OD \
  UPTIME FREE DMESG CLEAR RESET TEE SEQ YES EXPR PRINTF MKTEMP TIME TIMEOUT STAT DF DU \
  READLINK REALPATH ID WHOAMI MD5SUM SHA256SUM SYNC NL KILLALL PGREP PKILL SETSID USLEEP \
  CHOWN CHGRP HOSTNAME"
NET_Y="HTTPD WGET NC PING NSLOOKUP"

for s in $SHELL_Y $BASE_Y $NEW_Y; do set_y $s; done
[ "$BB_NET" = 1 ] && for s in $NET_Y; do set_y $s; done

# vi: don't query the terminal size with an escape sequence (can hang if the console doesn't answer)
for s in FEATURE_VI_ASK_TERMINAL FEATURE_UPTIME_UTMP_SUPPORT FEATURE_WGET_HTTPS FEATURE_WGET_OPENSSL; do set_n $s; done

sed -i "/^CONFIG_SH_IS_NONE=/d;/^# CONFIG_SH_IS_NONE/d" .config
set_v BUSYBOX_EXEC_PATH '"/bin/busybox"'
set_v EXTRA_CFLAGS '"-idirafter /usr/include -Wl,-z,max-page-size=0x1000"'
set_v FEATURE_EDITING_MAX_LEN 1024
set_v FEATURE_EDITING_HISTORY 64
yes "" | make oldconfig HOSTCC=gcc >/dev/null

# Report requested options that did not stick (misspelt symbol, or dropped by a dependency).
for s in $SHELL_Y $BASE_Y $NEW_Y; do
  grep -q "^CONFIG_$s=y" .config || echo "warning: CONFIG_$s not enabled" >&2
done

make -j"$(nproc)" CC=musl-gcc HOSTCC=gcc
install -D busybox "$ROOT/initramfs/bin/busybox"
echo "installed initramfs/bin/busybox ($(wc -c < busybox) bytes)"
# Applet names for run.sh, which hard-links them into /bin (bash and exec() need real files).
if [ -f busybox.links ]; then
  sed 's|.*/||' busybox.links | sort -u > "$ROOT/userland/busybox-applets.txt"
  echo "wrote userland/busybox-applets.txt ($(wc -l < "$ROOT/userland/busybox-applets.txt") applets)"
  tr '\n' ' ' < "$ROOT/userland/busybox-applets.txt" | fold -s -w 100
  echo
fi