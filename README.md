# Building RR-60 Scan

RR-60 Scan is a single Rust program: the scanning window and the RR-60 driver are built
together. The USB driver talks to the kernel's usbfs directly, so libusb, SANE and Epson's
software are **not** needed.

## 1. Install the tools

You need Rust 1.85 or newer (the window library, eframe 0.32, requires it).

```sh
# Install Rust with rustup (skip if `cargo --version` already shows 1.85+)
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
rustup update stable
```

Build-time system packages: a C linker (normally already present).

```sh
# Debian / Ubuntu
sudo apt install build-essential
# Fedora
sudo dnf install gcc
# Arch
sudo pacman -S base-devel
```

Runtime libraries for the window (already installed on almost every Linux desktop):
OpenGL, xkbcommon, and X11 or Wayland client libraries.

```sh
# Debian / Ubuntu, only if the window fails to open
sudo apt install libgl1 libxkbcommon0 libwayland-client0 libx11-6 libxcursor1 libxrandr2 libxi6
```

## 2. Build

From this folder (the one holding `Cargo.toml`):

```sh
cargo build --release
```

The program is written to `target/release/rr60-scan`. A debug build (`cargo build`) also
works but scans and image edits are much slower in it.

## 3. Let your user open the scanner (once)

Linux only lets root open USB devices unless a udev rule says otherwise:

```sh
sudo linux/install-udev-rule.sh
```

Then unplug and replug the RR-60.

## 4. Run

```sh
target/release/rr60-scan            # the scanning window
target/release/rr60-scan --test     # try it without a scanner (sample receipts)
target/release/rr60-scan --list     # check the RR-60 is seen on USB (04b8:018c)
target/release/rr60-scan --help     # all command-line options
```

## 5. Install (optional)

```sh
install -Dm755 target/release/rr60-scan ~/.local/bin/rr60-scan
```

Make sure `~/.local/bin` is on your `PATH`. For a system-wide install use
`sudo install -Dm755 target/release/rr60-scan /usr/local/bin/rr60-scan`.

## Tests

```sh
cargo test
```

The tests include a full scan through the driver against the built-in test scanner, which
speaks the same ESC/I-2 commands as the real RR-60.

## Troubleshooting

| Problem | Fix |
|---|---|
| "Permission denied" when connecting | Run step 3, then replug the scanner. |
| `--list` shows nothing | Check the cable and that the RR-60 is switched on; `lsusb` should list `04b8:018c`. |
| Window does not open | Install the runtime libraries in step 1. |
| `error: package ... requires rustc 1.85` | Run `rustup update stable`. |
