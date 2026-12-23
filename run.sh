#!/usr/bin/env bash
# Build AstroOS, make a bootable ISO and start it in QEMU.
#
#   ./run.sh                      release build
#   PROFILE=dev ./run.sh          debug build
#   FEATURES=debug-logs ./run.sh  also show log_debug! output
#   VIDEO=virtio ./run.sh         use virtio-gpu instead of the standard VGA
#   QEMU_DEVICE_PROFILE=virtio ./run.sh  boot with only the VirtIO test devices
#   QEMU_DEVICE_PROFILE=desktop ./run.sh  e1000 net + SATA/VirtIO/NVMe disks + Intel HDA sound
#   QEMU_DEVICE_PROFILE=drivers ./run.sh  pvpanic, i6300esb watchdog, virtio-balloon
#   AUDIO_BACKEND=pa ./run.sh     host audio for the desktop profile (pipewire, pa, alsa, none;
#                                 default: pipewire, or none when HEADLESS=1)
#   HEADLESS=1 ./run.sh           no window (serial output only)
#   QEMU_EXTRA="-m 2G" ./run.sh   extra QEMU arguments
#   QEMU_WRAPPER="timeout 60" ./run.sh   run QEMU under a wrapper command
set -euo pipefail
cd "$(dirname "$0")"

LIMINE_BRANCH="${LIMINE_BRANCH:-v9.x-binary}"
PROFILE="${PROFILE:-release}"
FEATURES="${FEATURES:-}"
VIDEO="${VIDEO:-std}"
HEADLESS="${HEADLESS:-}"
SERIAL="${SERIAL:-stdio}"
QEMU_DEVICE_PROFILE="${QEMU_DEVICE_PROFILE:-full}"

# Fetch and build Limine once
if [ ! -d limine ]; then
    git clone https://github.com/limine-bootloader/limine.git --branch="$LIMINE_BRANCH" --depth=1
    make -C limine
fi

CARGO_ARGS=()
case "$PROFILE" in
    release) CARGO_ARGS+=(--release); BIN_DIR=release ;;
    dev)     BIN_DIR=debug ;;
    *) echo "PROFILE must be release or dev" >&2; exit 2 ;;
esac
if [ -n "$FEATURES" ]; then
    CARGO_ARGS+=(--features "$FEATURES")
fi
cargo build "${CARGO_ARGS[@]}"

# Build the freestanding syscall compatibility program as /init. GCC emits a
# static x86-64 ELF without a hosted libc; all calls go through libastro.
USERLAND_CC="${USERLAND_CC:-gcc}"
mkdir -p target/userland
"$USERLAND_CC" -m64 -std=c11 -O2 -ffreestanding -fno-stack-protector \
    -fno-pie -fno-builtin -nostdlib -no-pie \
    -Iuserland/libastro/include userland/libastro/astro.c \
    userland/tests/syscall_compat.c -Wl,-e,_start -Wl,-z,max-page-size=0x1000 \
    -o target/userland/abi-test

# Assemble the ISO tree
rm -rf iso_root
mkdir -p iso_root/boot/limine iso_root/EFI/BOOT
KERNEL="target/x86_64-unknown-none/$BIN_DIR/astro_os"
cp "$KERNEL" iso_root/boot/astro_os

# Symbol table (ADDRESS NAME per line) for readable backtraces, loaded as a
# Limine module. The file must always exist, even if empty.
: > iso_root/boot/kernel.sym
if command -v nm >/dev/null 2>&1; then
    nm -n --defined-only "$KERNEL" | awk '$2 ~ /^[tTwW]$/ { print $1, $3 }' > iso_root/boot/kernel.sym
else
    echo "warning: nm not found (install binutils); backtraces will show raw addresses" >&2
fi
cp limine.conf limine/limine-bios.sys limine/limine-bios-cd.bin limine/limine-uefi-cd.bin iso_root/boot/limine/
cp limine/BOOTX64.EFI iso_root/EFI/BOOT/

# Stage the regular initramfs plus the freshly built ABI test as /init.
mkdir -p iso_root/initramfs iso_root/boot
cp -a initramfs/. iso_root/initramfs/
cp "${INIT_BIN:-target/userland/abi-test}" iso_root/initramfs/init
mkdir -p iso_root/initramfs/lib/modules
shopt -s nullglob
for module_source in modules/installed/*.c modules/installed/*.rs; do
    module_package="$(./tools/amod-build "$module_source")"
    install -m 0644 "$module_package" "iso_root/initramfs/lib/modules/$(basename "$module_package")"
done
shopt -u nullglob
mkdir -p iso_root/initramfs/bin
cp target/userland/abi-test iso_root/initramfs/bin/abi-test
if [ -f target/userland/static-pie-test ]; then
    cp target/userland/static-pie-test iso_root/initramfs/bin/static-pie-test
fi
mkdir -p iso_root/initramfs/bin
cp target/userland/abi-test iso_root/initramfs/bin/abi-test

# BusyBox applet links (/bin/dmesg, /bin/ls, ...). BusyBox's own ash finds applets
# by name, but bash and exec() need real paths. They are hard links, which the
# kernel's tar loader resolves to the same data (no extra space in the archive).
BB="iso_root/initramfs/bin/busybox"
if [ -x "$BB" ]; then
    mkdir -p iso_root/initramfs/bin
    # Applet names: from the binary itself if it supports --list, otherwise from
    # userland/busybox-applets.txt (written by userland/build-busybox.sh).
    applets="$("$BB" --list 2>/dev/null || true)"
    if [ -z "$applets" ] && [ -f userland/busybox-applets.txt ]; then
        applets="$(cat userland/busybox-applets.txt)"
    fi
    if [ -z "$applets" ]; then
        echo "warning: no BusyBox applet list (run userland/build-busybox.sh); no applet links created" >&2
    fi
    for applet in $applets; do
        [ -e "iso_root/initramfs/bin/$applet" ] || ln "$BB" "iso_root/initramfs/bin/$applet"
    done
fi

# Dynamic musl executables name this interpreter in PT_INTERP. Include it in
# the image when the configured musl toolchain can locate it; static-only
# builds remain usable without a musl compiler installed.
MUSL_CC="${MUSL_CC:-musl-gcc}"
if command -v "$MUSL_CC" >/dev/null 2>&1; then
    MUSL_LOADER="$("$MUSL_CC" -print-file-name=ld-musl-x86_64.so.1)"
    if [ -f "$MUSL_LOADER" ]; then
        mkdir -p iso_root/initramfs/lib
        cp "$MUSL_LOADER" iso_root/initramfs/lib/ld-musl-x86_64.so.1
    else
        echo "warning: musl dynamic linker not found at $MUSL_LOADER; dynamic musl binaries will not start" >&2
    fi
fi
tar --format=ustar --owner=0 --group=0 -cf iso_root/boot/initramfs.tar -C iso_root/initramfs .

xorriso -as mkisofs -R -r -J \
    -b boot/limine/limine-bios-cd.bin -no-emul-boot -boot-load-size 4 -boot-info-table \
    -hfsplus -apm-block-size 2048 \
    --efi-boot boot/limine/limine-uefi-cd.bin -efi-boot-part --efi-boot-image --protective-msdos-label \
    iso_root -o astroos.iso

./limine/limine bios-install astroos.iso

# Scratch disk for the NVMe/FAT32 drivers (sparse; formatted if mkfs.fat exists)
if [ ! -f disk.img ]; then
    truncate -s 256M disk.img
    if command -v mkfs.fat >/dev/null 2>&1; then
        mkfs.fat -F 32 disk.img >/dev/null
    fi
fi

# Second scratch disk for the VirtIO block driver
if [ ! -f disk2.img ]; then
    truncate -s 64M disk2.img
    if command -v mkfs.fat >/dev/null 2>&1; then
        mkfs.fat -F 32 disk2.img >/dev/null
    fi
fi

# Third scratch disk, attached to the Q35 SATA (AHCI) controller by the desktop
# profile. Each image is used by exactly one device (QEMU locks image files).
if [ ! -f disk3.img ]; then
    truncate -s 128M disk3.img
    if command -v mkfs.fat >/dev/null 2>&1; then
        mkfs.fat -F 32 disk3.img >/dev/null
    fi
fi

# Host audio backend for profiles with Intel HDA sound.
if [ -z "${AUDIO_BACKEND:-}" ]; then
    if [ -n "$HEADLESS" ]; then AUDIO_BACKEND=none; else AUDIO_BACKEND=pipewire; fi
fi

case "$QEMU_DEVICE_PROFILE" in
    desktop)
        # Everything the drivers support that is useful day to day: networking,
        # three kinds of disk and sound. /disk is the first FAT32 volume found.
        VIDEO_ARGS=(-vga std)
        DEVICE_ARGS=(
            -netdev user,id=net0 -device e1000,netdev=net0
            -drive file=disk3.img,if=ide,format=raw
            -drive file=disk2.img,if=none,id=vblk,format=raw
            -device virtio-blk-pci,drive=vblk
            -drive file=disk.img,if=none,id=nvm,format=raw
            -device nvme,serial=astroos0,drive=nvm
            -audiodev "$AUDIO_BACKEND,id=snd0"
            -device intel-hda -device hda-duplex,audiodev=snd0
        )
        ;;
    full)
        case "$VIDEO" in
            std)    VIDEO_ARGS=(-vga std) ;;
            virtio) VIDEO_ARGS=(-vga none -device virtio-gpu-pci) ;;
            *) echo "VIDEO must be std or virtio" >&2; exit 2 ;;
        esac
        DEVICE_ARGS=(
            -netdev user,id=net0 -device e1000,netdev=net0
            -drive file=disk.img,if=none,id=nvm,format=raw
            -device nvme,serial=astroos0,drive=nvm
            -drive file=disk2.img,if=none,id=vblk,format=raw
            -device virtio-blk-pci,drive=vblk
        )
        ;;
    virtio)
        # Keep the bootloader framebuffer for early console self-checks while
        # also probing the VirtIO GPU driver.
        VIDEO_ARGS=(-vga std -device virtio-gpu-pci)
        DEVICE_ARGS=(-drive file=disk2.img,if=none,id=vblk,format=raw -device virtio-blk-pci,drive=vblk)
        ;;
    e1000)
        VIDEO_ARGS=(-vga std)
        DEVICE_ARGS=(-netdev user,id=net0 -device e1000,netdev=net0)
        ;;
    e1000e)
        VIDEO_ARGS=(-vga std)
        DEVICE_ARGS=(-netdev user,id=net0 -device e1000e,netdev=net0)
        ;;
    virtio-net)
        VIDEO_ARGS=(-vga std)
        DEVICE_ARGS=(-netdev user,id=net0 -device virtio-net-pci,netdev=net0)
        ;;
    virtio-rng)
        VIDEO_ARGS=(-vga std)
        DEVICE_ARGS=(-device virtio-rng-pci,disable-legacy=on)
        ;;
    virtio-input)
        VIDEO_ARGS=(-vga std)
        DEVICE_ARGS=(-device virtio-keyboard-pci,disable-legacy=on)
        ;;
    virtio-console)
        VIDEO_ARGS=(-vga std)
        DEVICE_ARGS=(-chardev null,id=virtconsole0 -device virtio-serial-pci,disable-legacy=on -device virtconsole,chardev=virtconsole0)
        ;;
    modules)
        VIDEO_ARGS=(-vga std)
        DEVICE_ARGS=(-netdev user,id=modnet0 -device rtl8139,netdev=modnet0)
        ;;
    rtl8139)
        VIDEO_ARGS=(-vga std)
        DEVICE_ARGS=(-netdev user,id=net0 -device rtl8139,netdev=net0)
        ;;
    hda)
        VIDEO_ARGS=(-vga std)
        DEVICE_ARGS=(-device intel-hda -device hda-duplex)
        ;;
    nvme)
        VIDEO_ARGS=(-vga std)
        DEVICE_ARGS=(-drive file=disk.img,if=none,id=nvm,format=raw -device nvme,serial=astroos0,drive=nvm)
        ;;
    usb-storage)
        VIDEO_ARGS=(-vga std)
        DEVICE_ARGS=(-drive file=disk2.img,if=none,id=usbdrive,format=raw -device usb-storage,bus=xhci.0,drive=usbdrive)
        ;;
    ahci)
        VIDEO_ARGS=(-vga std)
        # Q35 provides an ICH9 AHCI controller; attach a disk to its SATA bus.
        DEVICE_ARGS=(-drive file=disk.img,if=ide,format=raw)
        ;;
    ac97)
        VIDEO_ARGS=(-vga std)
        DEVICE_ARGS=(-device AC97)
        ;;
    drivers)
        # pvpanic, hardware watchdog and balloon (see docs/driver-registry.md).
        VIDEO_ARGS=(-vga std)
        DEVICE_ARGS=(-device pvpanic-pci -device i6300esb -device virtio-balloon-pci)
        ;;
    usb-hid)
        VIDEO_ARGS=(-vga std)
        DEVICE_ARGS=()
        ;;
    *) echo "QEMU_DEVICE_PROFILE must be full, desktop, virtio, e1000, e1000e, virtio-net, virtio-rng, virtio-input, virtio-console, modules, rtl8139, hda, nvme, usb-storage, ahci, ac97, drivers, or usb-hid" >&2; exit 2 ;;
esac

DISPLAY_ARGS=()
if [ -n "$HEADLESS" ]; then
    DISPLAY_ARGS=(-display none -no-reboot)
fi

WRAPPER=()
if [ -n "${QEMU_WRAPPER:-}" ]; then
    read -r -a WRAPPER <<< "$QEMU_WRAPPER"
fi
EXTRA=()
if [ -n "${QEMU_EXTRA:-}" ]; then
    read -r -a EXTRA <<< "$QEMU_EXTRA"
fi

# isa-debug-exit lets the kernel end the VM with a status (used by test.sh):
# QEMU exits with 33 for success and 35 for failure.
${WRAPPER[@]+"${WRAPPER[@]}"} qemu-system-x86_64 \
    -M q35 -cpu max -m 1G -rtc base=utc \
    -nic none \
    "${VIDEO_ARGS[@]}" \
    ${DISPLAY_ARGS[@]+"${DISPLAY_ARGS[@]}"} \
    -cdrom astroos.iso -boot d \
    -serial "$SERIAL" \
    -device isa-debug-exit,iobase=0xf4,iosize=0x04 \
    -device qemu-xhci,id=xhci \
    -device usb-kbd,bus=xhci.0 \
    -device usb-mouse,bus=xhci.0 \
    "${DEVICE_ARGS[@]}" \
    ${EXTRA[@]+"${EXTRA[@]}"}