# Digoo DG-MYQ firmware

Local firmware for T821-B0 with GK7102, JXH42, RTL8188FTV and stock build
`23.00.00.40`. It provides authenticated 720p H.264 RTSP, G.711 µ-law in
both directions, ONVIF snapshots, and MQTT controls for Home Assistant.

- [Install, recover or update the camera](INSTALL.md)
- [Build the binary and image-builder bundle](../../RELEASES.md#digoo-dg-myq)
- [Identify the board and back up SPI flash](../../../docs/devices/dg-myq/README.md)

## Architecture

The owner-side builder replaces only rootfs and retains the stock kernel,
drivers and sensor data. The boot scripts configure Wi-Fi and maintenance
SSH. They start media and MQTT after a station lease and the configured
IPv4 host routes are ready. The stock application is retained on a
`noexec` partition and supplies calibration data.

The Goke adapter owns the hardware ABI. The capture worker applies video
settings and publishes frames to the shared RTSP and ONVIF services. The
MQTT worker saves confirmed settings and publishes their state through the
shared MQTT and settings crates.

Hardware checks on one T821-B0 covered reboot, authenticated JPEG, live
H.264 and acoustic tests in both directions through go2rtc. The OpenIPC
Lite build evaluated for this board uses a different boot layout and its
media stack cannot load the stock JXH42 driver.

## Build and boot in QEMU

Use the [pinned Rust and Zig setup](../../README.md#host-development), `mksquashfs`, `unsquashfs`,
a [verified private stock read](../../../docs/devices/dg-myq/README.md#back-up-the-spi-flash),
and [OpenIPC qemu-bench](https://github.com/OpenIPC/qemu-bench/tree/3c8fb38dd74039c21a11f55f284cb6a29a3e068e)
with the `gk7102` machine.
Run from the repository root with `OWNER_DATA_DIR` pointing to an existing private directory and
`QEMU_BIN` pointing to qemu-bench's `qemu-system-arm`.

```sh
umask 077
make -C firmware build-dg-myq
python3 firmware/cameras/dg-myq/scripts/build-emulator-image.py \
  "$OWNER_DATA_DIR/stock-first.bin" \
  firmware/target/armv5te-unknown-linux-musleabi/release/dg-myq-cam \
  "$OWNER_DATA_DIR/dg-myq-emulator.bin"
"$QEMU_BIN" -M "gk7102,flash-file=$OWNER_DATA_DIR/dg-myq-emulator.bin" \
  -display none -serial stdio -monitor none -nic none -no-reboot
```

Expect `DG-MYQ emulator boot check complete` on the serial console. Use the
generated emulator image with QEMU. The emulator does not validate camera media.

## Runtime configuration

Store owner settings in `/rom/oyc/service.env` with mode `0600`. The boot
script sources it as root.

| Service | Variables |
| --- | --- |
| RTSP | `RTSP_PORT`, `RTSP_USERNAME`, `RTSP_PASSWORD` |
| ONVIF | `ONVIF_PORT` (distinct from RTSP), `NTP_HOST` (local IPv4 address) |
| MQTT | `CAMERA_ID`, `MQTT_HOST`, optional `CAMERA_NAME`, `MQTT_PORT` (1883), `MQTT_USERNAME`, `MQTT_PASSWORD` |

`CAMERA_ID` is a unique identifier of up to 64 letters, digits, underscores
or hyphens. MQTT uses `camera/<CAMERA_ID>` topics and saves settings in
`/rom/oyc/settings.json`. Add the viewing host, broker and time server you
use to the [station host routes](INSTALL.md#set-up-or-change-wi-fi).
