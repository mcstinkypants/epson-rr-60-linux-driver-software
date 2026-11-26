#!/bin/sh
# Install the udev rule so RR-60 Scan can open the scanner without sudo.
# Run once:  sudo ./install-udev-rule.sh   then unplug and replug the RR-60.
set -e
here=$(dirname "$0")
if [ "$(id -u)" != "0" ]; then
  echo "Please run with sudo: sudo $0" >&2
  exit 1
fi
install -m 0644 "$here/60-epson-rr60.rules" /etc/udev/rules.d/60-epson-rr60.rules
udevadm control --reload-rules
udevadm trigger --subsystem-match=usb --attr-match=idVendor=04b8 || true
echo "Done. Unplug and replug the RR-60."
