#!/bin/sh
# Embedded in cl config. The setup dialog runs this through sudo on Linux.
set -eu
case ${SUDO_UID:-} in ''|*[!0-9]*) echo "Missing caller UID" >&2; exit 1;; esac

case "$1" in
    install)
        if ! command -v dkms >/dev/null || ! command -v git >/dev/null || ! command -v make >/dev/null; then
            apt-get update
            apt-get install -y dkms build-essential "linux-headers-$(uname -r)" git
        fi
        # Pin both the kernel source and the DKMS build instructions.
        revision=834ff3a184ee29c505976fd783ce4cd01ec85a51
        tmp=$(mktemp -d)
        trap 'rm -rf "$tmp"' EXIT
        git init -q "$tmp/src"
        git -C "$tmp/src" fetch --depth=1 https://github.com/Fred78290/nct6687d.git "$revision"
        git -C "$tmp/src" checkout --detach "$revision"
        mkdir "$tmp/dkms"
        for file in dkms.conf Kbuild Makefile nct6687.c; do
            cp "$tmp/src/$file" "$tmp/dkms/"
        done
        if dkms status nct6687d/1 2>/dev/null | grep -q '^nct6687d/1'; then
            dkms remove nct6687d/1 --all
        fi
        dkms install "$tmp/dkms"
        printf 'blacklist nct6683\n' > /etc/modprobe.d/computer-link-hwmon.conf
        printf 'nct6687\n' > /etc/modules-load.d/computer-link-hwmon.conf
        rmmod nct6683 2>/dev/null || true
        if ! modprobe nct6687; then
            echo "If Secure Boot is enabled, reboot and complete MOK enrollment so nct6687 can load." >&2
        fi
        ;;
    load)
        loaded=""
        for m in nct6775 it87 asus-ec-sensors gigabyte_wmi msi-ec f71882fg w83627ehf; do
            if modprobe "$m" 2>/dev/null; then loaded="$m"; break; fi
        done
        if [ -z "$loaded" ] && modprobe nct6683 force=1 2>/dev/null; then
            loaded=nct6683
            printf 'options nct6683 force=1\n' > /etc/modprobe.d/computer-link-hwmon.conf
        fi
        if [ -z "$loaded" ]; then
            echo "No compatible Super I/O hwmon module loaded on this board." >&2
            exit 1
        fi
        printf '%s\n' "$loaded" > /etc/modules-load.d/computer-link-hwmon.conf
        ;;
    permissions) ;;
    *) exit 2 ;;
esac

# Match the board filter in board_hwmon_status. Do not grant every local
# account write access or change the mode of read-only driver attributes.
cat > /etc/udev/rules.d/60-computer-link-hwmon.rules <<RULE
ACTION=="add|change", SUBSYSTEM=="hwmon", ATTR{name}!="amdgpu|nouveau|i915|xe|k10temp|coretemp|nvme", RUN+="/bin/sh -c 'chown $SUDO_UID /sys%p/pwm[0-9] /sys%p/pwm[0-9]_enable /sys%p/device/pwm[0-9] /sys%p/device/pwm[0-9]_enable 2>/dev/null || true'"
RULE
udevadm control --reload-rules
udevadm trigger --subsystem-match=hwmon --settle
