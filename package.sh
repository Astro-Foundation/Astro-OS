#!/usr/bin/env bash
# Pack AstroOS into a single .tar.xz that builds and boots with just ./run.sh.
#
#   ./package.sh                       -> astroos-YYYYmmdd-HHMMSS.tar.xz
#   ./package.sh -o /tmp/astroos.tar.xz
#   ./package.sh --with-disks          also pack disk.img / disk2.img (the scratch disks)
#   ./package.sh --vendor              also bundle the Rust crates, so the build works offline
#   ./package.sh --no-docs             leave out docs/
#
# Packed:   sources, build files, modules/, the prebuilt initramfs contents, test programs,
#           userland scripts and (if present) the built Limine bootloader files.
# Left out: target/, iso_root/, *.iso, .git, scratch disks (unless --with-disks),
#           editor backup files and the downloaded userland build trees.
#
# Run it from the project root (the folder that holds run.sh). Needs GNU tar and xz.
set -euo pipefail
cd "$(dirname "$0")"

OUT=""
WITH_DISKS=0
VENDOR=0
WITH_DOCS=1

usage() { sed -n '2,14p' "$0" | sed 's/^# \{0,1\}//'; }

while [ $# -gt 0 ]; do
    case "$1" in
        -o|--output)  [ $# -ge 2 ] || { echo "$1 needs a file name" >&2; exit 2; }; OUT="$2"; shift 2 ;;
        --with-disks) WITH_DISKS=1; shift ;;
        --vendor)     VENDOR=1; shift ;;
        --no-docs)    WITH_DOCS=0; shift ;;
        -h|--help)    usage; exit 0 ;;
        *) echo "unknown option: $1" >&2; usage >&2; exit 2 ;;
    esac
done

[ -f run.sh ] && [ -f Cargo.toml ] || { echo "run this from the AstroOS project root (run.sh / Cargo.toml not found)" >&2; exit 1; }
command -v xz >/dev/null 2>&1 || { echo "xz not found" >&2; exit 1; }
tar --version 2>/dev/null | grep -q GNU || { echo "GNU tar is required" >&2; exit 1; }
if [ "$VENDOR" = 1 ]; then
    command -v cargo >/dev/null 2>&1 || { echo "--vendor needs cargo" >&2; exit 1; }
fi

[ -n "$OUT" ] || OUT="astroos-$(date +%Y%m%d-%H%M%S).tar.xz"
OUT="$(realpath -m "$OUT")"
NAME="astroos"

STAGE="$(mktemp -d "${TMPDIR:-/tmp}/astroos-pack.XXXXXX")"
trap 'rm -rf "$STAGE"' EXIT
DEST="$STAGE/$NAME"
mkdir -p "$DEST"

copy_path() {     # keeps the relative layout and file modes
    mkdir -p "$DEST/$(dirname "$1")"
    cp -a "$1" "$DEST/$1"
}

# Everything run.sh and cargo need. Missing any of these is an error.
REQUIRED=(run.sh Cargo.toml Cargo.lock build.rs linker.ld limine.conf
          src assets .cargo modules initramfs programs
          userland/libastro userland/tests)
# Nice to have. Skipped quietly if absent.
OPTIONAL=(test.sh .gitignore rust-toolchain rust-toolchain.toml
          userland/README.md userland/build-bash.sh userland/build-busybox.sh
          userland/build-extras.sh userland/busybox-applets.txt userland/tools)
[ "$WITH_DOCS" = 1 ] && OPTIONAL+=(docs)

missing=()
for path in "${REQUIRED[@]}"; do
    if [ -e "$path" ]; then copy_path "$path"; else missing+=("$path"); fi
done
if [ ${#missing[@]} -gt 0 ]; then
    echo "error: required paths are missing: ${missing[*]}" >&2
    exit 1
fi
for path in "${OPTIONAL[@]}"; do
    [ -e "$path" ] && copy_path "$path"
done

# Limine: run.sh clones and builds it (needs git, make and network) only when the
# limine/ folder is absent. Ship the built pieces so that step is not needed.
LIMINE_FILES=(limine limine-bios.sys limine-bios-cd.bin limine-uefi-cd.bin BOOTX64.EFI)
limine_ok=1
for f in "${LIMINE_FILES[@]}"; do
    [ -f "limine/$f" ] || limine_ok=0
done
if [ "$limine_ok" = 1 ]; then
    mkdir -p "$DEST/limine"
    for f in "${LIMINE_FILES[@]}"; do cp -a "limine/$f" "$DEST/limine/$f"; done
else
    echo "note: limine/ is missing or incomplete; the package will fetch it on first run" >&2
    echo "      (needs git, make and network access)" >&2
fi

TAR_EXTRA=()
if [ "$WITH_DISKS" = 1 ]; then
    for disk in disk.img disk2.img; do
        [ -f "$disk" ] && cp -a --sparse=always "$disk" "$DEST/$disk"
    done
    TAR_EXTRA+=(-S)
fi

# Optional: bundle the crates so cargo never touches the network.
if [ "$VENDOR" = 1 ]; then
    echo "vendoring crates (needs network now, not later)..."
    ( cd "$DEST" && cargo vendor --locked vendor >/dev/null )
    cat >> "$DEST/.cargo/config.toml" <<'CFG'

[source.crates-io]
replace-with = "vendored-sources"

[source.vendored-sources]
directory = "vendor"
CFG
fi

# Remove junk that may have been inside the copied folders.
find "$DEST" -name .git -prune -exec rm -rf {} + 2>/dev/null || true
find "$DEST" \( -name __pycache__ -o -name .DS_Store \) -prune -exec rm -rf {} + 2>/dev/null || true
find "$DEST" -type f \( -name '*.orig' -o -name '*.rej' -o -name '*~' -o -name '*.swp' \) -delete
chmod -R u+rwX,go+rX "$DEST"

cat > "$DEST/README-PACKAGE.txt" <<TXT
AstroOS, packaged $(date -u +%Y-%m-%dT%H:%M:%SZ)

Run it:      ./run.sh            (HEADLESS=1 ./run.sh for no window, ./test.sh for PASS/FAIL)

Needs on the host (Linux, x86-64):
  rustup with a Rust toolchain and the bare-metal target:
      rustup target add x86_64-unknown-none
  qemu-system-x86_64, xorriso, gcc, GNU tar, binutils (nm)
  dosfstools (mkfs.fat) is optional: it formats the scratch disks
$( [ "$limine_ok" = 1 ] && echo "  Limine is included (prebuilt)." || echo "  git, make and network access (Limine is fetched on the first run)." )
$( [ "$VENDOR" = 1 ] && echo "  The Rust crates are bundled in vendor/; no network is needed." || echo "  Cargo downloads the crates (limine, spin, rustc-demangle) on the first build." )

First run creates: target/, iso_root/, astroos.iso$( [ "$WITH_DISKS" = 1 ] || echo ", disk.img, disk2.img" ).
TXT

mkdir -p "$(dirname "$OUT")"
rm -f "$OUT"
( cd "$STAGE" && tar --sort=name --owner=0 --group=0 --numeric-owner "${TAR_EXTRA[@]+"${TAR_EXTRA[@]}"}" -cf - "$NAME" ) \
    | xz -9e -T0 > "$OUT"

# Check the archive really holds what run.sh needs.
LIST="$(tar -tJf "$OUT")"
for must in "$NAME/run.sh" "$NAME/Cargo.toml" "$NAME/src/main.rs" "$NAME/linker.ld" "$NAME/limine.conf" "$NAME/initramfs/bin/busybox"; do
    grep -qx "$must" <<<"$LIST" || { echo "error: $must is missing from the archive" >&2; exit 1; }
done

echo "packed $(grep -vc '/$' <<<"$LIST") files"
ls -lh "$OUT" | awk '{print "size:   " $5}'
echo "sha256: $(sha256sum "$OUT" | cut -d' ' -f1)"
echo "file:   $OUT"
echo
echo "To use it:  tar -xJf $(basename "$OUT") && cd $NAME && ./run.sh"