RR-60 Scan — Linux driver and scanning app for the Epson RR-60

The RR-60 talks Epson's ESC/I-2 command language over USB (id 04b8:018c).
This program speaks it directly through Linux usbfs; no Epson software,
libusb or SANE is needed.

First-time setup (lets your user open the scanner without sudo):
    sudo linux/install-udev-rule.sh     then unplug and replug the scanner

Command line:
    rr60-scan --list           list Epson USB devices
    rr60-scan --info           print what the scanner reports (INFO / CAPA)
    rr60-scan --scan out.pdf [--dpi 300] [--mode color|gray|bw]
              [--size auto|letter|a4|a5|card] [--duplex] [--raw]
    Add --test to any of these to use the built-in test scanner.
    The output type follows the file extension: .pdf .jpg .png .tif

Building from source: see BUILDING.md (short version: cargo build --release,
then run the udev rule setup above once).
