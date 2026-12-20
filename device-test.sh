#!/usr/bin/env bash
# Boot the QEMU device profiles and check that each selected driver comes up.
#
#   ./device-test.sh                 run every profile
#   ./device-test.sh virtio nvme     run selected profiles
#   PROFILE=dev TIMEOUT=120 ./device-test.sh
#
# Logs are retained under target/device-tests/ for debugging.
set -uo pipefail
cd "$(dirname "$0")"

TIMEOUT="${TIMEOUT:-90}"
PROFILE="${PROFILE:-release}"
OUT_DIR="$PWD/target/device-tests"
mkdir -p "$OUT_DIR"

if (($#)); then
    profiles=("$@")
else
    profiles=(virtio e1000 e1000e virtio-net virtio-rng virtio-input virtio-console modules rtl8139 hda nvme ahci usb-storage usb-hid ac97)
fi

passed=0
failed=0
for profile in "${profiles[@]}"; do
    case "$profile" in
        virtio)
            expected=(
                'VirtIO Blk.*vda discovered'
                'VirtIO GPU.*2D display ready'
            )
            ;;
        e1000) expected=('Ethernet.*Intel e1000/e1000e') ;;
        e1000e) expected=('Ethernet.*Intel e1000/e1000e') ;;
        virtio-net) expected=('VirtIO Net.*split RX/TX queues active') ;;
        virtio-rng) expected=('VirtIO RNG.*entropy queue active') ;;
        virtio-input) expected=('VirtIO Input.*keyboard event queue active') ;;
        virtio-console) expected=('VirtIO Console.*port 0 RX/TX and control queues active') ;;
        modules) expected=('Module.*pci_probe loaded' 'Module.*rust_probe loaded' 'Module.*rtl8139_probe loaded' 'third-party PCI class driver bound' 'Rust module found' 'third-party RTL8139 module bound') ;;
        rtl8139) expected=('RTL8139.*polling RX/TX ready') ;;
        hda) expected=('Intel HDA.*HDA controller reset') ;;
        nvme) expected=('NVMe.*nvme0n1 discovered') ;;
        usb-storage) expected=('USB.*Flash drive ready') ;;
        ahci) expected=('AHCI.*sd[a-z]: SATA disk at') ;;
        ac97) expected=("AC'97 codec ready") ;;
        usb-hid) expected=('USB.*Configured 2 USB HID device') ;;
        *) echo "unknown profile: $profile" >&2; echo "profiles: virtio e1000 e1000e virtio-net virtio-rng virtio-input virtio-console modules rtl8139 hda nvme ahci usb-storage usb-hid ac97" >&2; exit 2 ;;
    esac

    log="$OUT_DIR/$profile.log"
    echo "== QEMU device profile: $profile =="
    if ! PROFILE="$PROFILE" TIMEOUT="$TIMEOUT" QEMU_DEVICE_PROFILE="$profile" ./test.sh >"$log" 2>&1; then
        echo "FAIL: AstroOS regression boot failed (log: $log)"
        cat "$log"
        failed=$((failed + 1))
        continue
    fi

    missing=0
    for pattern in "${expected[@]}"; do
        if ! grep -E "$pattern" "$log" >/dev/null; then
            echo "FAIL: expected driver log not found: $pattern"
            missing=1
        fi
    done
    if ((missing)); then
        echo "Profile log: $log"
        cat "$log"
        failed=$((failed + 1))
        continue
    fi

    grep -E 'Module.*(loaded|bound)|VirtIO Blk|VirtIO GPU|VirtIO Net|VirtIO RNG|VirtIO Input|VirtIO Console|RTL8139|Intel HDA|Intel E1000|NVMe|AHCI|AC97|USB.*(xHCI|Flash drive|Configured 2 USB HID)|== PASS ==' "$log" | tail -n 8
    echo "PASS: $profile (log: $log)"
    passed=$((passed + 1))
done

echo "Device profiles: $passed passed, $failed failed"
((failed == 0))
