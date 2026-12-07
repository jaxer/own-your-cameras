# Install and operate the DG-MYQ

This guide applies to T821-B0 with stock build `23.00.00.40`.
The camera uses key-only maintenance SSH on port `2222`.

## Build the private image

Run the source build from a full Own Your Cameras checkout. If you have the
binary bundle, use its top-level `INSTALL.md` to assemble the image.
Use your verified stock SPI backup, its recorded SHA-256, one Ed25519 public key, and the
repository's [pinned Rust and Zig tools](../../README.md#host-development).
Install SquashFS tools 4.7.5 and set `DROPBEAR_SOURCE_ARCHIVE` to the pinned
tarball. Keep the output directory outside Git. [Dropbear 2026.94 source](https://matt.ucc.asn.au/dropbear/releases/dropbear-2026.94.tar.bz2)

```sh
umask 077
make -C firmware build-dg-myq
python3 tools/ds-kd8003-ime1/build_dropbear.py "$DROPBEAR_SOURCE_ARCHIVE" \
  --output-dir "$OWNER_DATA_DIR/dropbear-build"
python3 firmware/cameras/dg-myq/scripts/build-install-image.py \
  "$OWNER_DATA_DIR/stock-first.bin" --stock-sha256 "$STOCK_SHA256" \
  --daemon firmware/target/armv5te-unknown-linux-musleabi/release/dg-myq-cam \
  --xzdec firmware/target/armv5te-unknown-linux-musleabi/release/xzminidec \
  --dropbear "$OWNER_DATA_DIR/dropbear-build/dropbearmulti-arm926" \
  --authorized-key "$AUTHORIZED_KEY_FILE" \
  --recovery-config "$OWNER_DATA_DIR/recovery.json" \
  --output "$OWNER_DATA_DIR/dg-myq-install.bin"
```

The private recovery JSON has three fields: `ssid`, `psk` and `network`. Choose a unique
SSID, a separate WPA2 passphrase and an unused RFC 1918 `/30` subnet. Set `psk` to the
64-digit key derived from the SSID and passphrase. For example, run
`wpa_passphrase "$RECOVERY_SSID" | grep -E '^[[:space:]]*psk=[0-9a-f]{64}$'` and
provide the passphrase on standard input. The first usable address is the camera's
SSH address. The second is leased to the connecting computer. Keep both the recovery
passphrase and the private JSON in your credential storage. Omit `--recovery-config`
for a console- or microSD-only first installation.

The builder checks the stock kernel and filesystem and writes an owner-specific
image. Keep it with your backup. Only rootfs (`0x1e0000–0x4fffff`) changes.

## Bench install and recovery

Confirm the `T821-B0 / 170220` marking on the back of the board. The SPI
flash is on the lens side, next to the IR-cut filter connector.

<p>
  <img src="../../../docs/devices/dg-myq/board-front.jpg" width="360" alt="Lens side of the opened DG-MYQ board">
  <img src="../../../docs/devices/dg-myq/board-revision.jpg" width="270" alt="Back of the DG-MYQ board with the T821-B0 and 170220 markings">
</p>

1. Follow the [SPI backup guide](../../../docs/devices/dg-myq/README.md#back-up-the-spi-flash).
   Verify 3.3 V on VCC and the SPI signals before attaching the clip. Match pin 1
   at the chip and adapter. The photos show the XMC flash and clip placement.
   Keep a second matching
   backup available for recovery.

   <p>
     <img src="../../../docs/devices/dg-myq/spi-flash.jpg" width="285" alt="XMC SPI flash next to the IR-cut filter connector">
     <img src="../../../docs/devices/dg-myq/programmer-setup.jpg" width="285" alt="CH341A programmer and SOIC-8 clip on the DG-MYQ flash">
   </p>

2. With the camera unpowered, read the flash again and compare it to the input backup. Resolve
   any differences before writing. During initial qualification write the rootfs range only.

   ```sh
   printf '001e0000:004fffff rootfs\n' > "$OWNER_DATA_DIR/dg-myq.layout"
   flashrom -p ch341a_spi -c XM25QH64A -l "$OWNER_DATA_DIR/dg-myq.layout" \
     -i rootfs -w "$OWNER_DATA_DIR/dg-myq-install.bin"
   flashrom -p ch341a_spi -c XM25QH64A -r "$OWNER_DATA_DIR/install-readback.bin"
   cmp "$OWNER_DATA_DIR/dg-myq-install.bin" "$OWNER_DATA_DIR/install-readback.bin"
   ```

3. Disconnect the clip, then power up the camera. Join the configured recovery hotspot
   or supply the station configuration on a microSD card. Verify the host key on the bench before trusting it.
   The device generates the key on first boot and stores it in the ROM filesystem. A trusted
   device console can show its fingerprint with
   `/oyc/dropbearmulti dropbearkey -y -f /rom/oyc/host-ed25519`.
4. Load the private half of the authorized key into your SSH agent or select it with `ssh -i`.
   Check `ssh -p 2222 "root@$CAMERA_HOST" /oyc/update status`. Expect `factory fallback` before
   the first update. With the same unpowered programmer setup, restore rootfs from the verified
   backup if boot fails. Use a full verified stock restore for full-chip recovery.

   ```sh
   flashrom -p ch341a_spi -c XM25QH64A -l "$OWNER_DATA_DIR/dg-myq.layout" \
     -i rootfs -w "$OWNER_DATA_DIR/stock-first.bin"
   ```

## Set up or change Wi-Fi

Create a private `oyc-network.conf` file. Put one private IPv4 address per line at the top.
Include your SSH client and, if used, your MQTT broker. Put the router's private IPv4 address
in a second column for each off-subnet host. Reserve the SSH client's address so it stays
reachable. Then add a line containing only three hyphens, followed by the WPA2-Personal
station settings. Replace the placeholders and derive the key from the station SSID and
password just as for the recovery hotspot.

```conf
SSH_CLIENT_ADDRESS
MQTT_BROKER_ADDRESS ROUTER_ADDRESS
---
network={
    ssid="NETWORK_NAME"
    key_mgmt=WPA-PSK
    psk=WPA2_HEX_KEY
}
```

For initial setup or card-based recovery, place the file at the root of a FAT32 microSD card
with one partition. The camera tries the inserted card first. Remove it before rebooting
to try settings uploaded over SSH.

Join the configured recovery hotspot for first-time setup or use SSH over the existing
network. The upload queues a trial for the next boot. The camera saves the new settings
once it joins Wi-Fi, gets a usable DHCP lease and installs the listed peer routes. A
configuration must list at least one peer. If the trial fails, it retries the previously
saved network. If neither works, it starts the recovery hotspot when configured.

```sh
SHA256=$(shasum -a 256 "$OWNER_DATA_DIR/oyc-network.conf" | cut -d ' ' -f1)
ssh -p 2222 "root@$CAMERA_HOST" /oyc/set-network "$SHA256" \
  < "$OWNER_DATA_DIR/oyc-network.conf" &&
  ssh -p 2222 "root@$CAMERA_HOST" /sbin/reboot
```

Find the station address in your DHCP leases. The camera uses only the
configured IPv4 host routes. It ignores default routes and DNS from DHCP
and disables IPv6 and forwarding.

## Iterate over SSH

Install XZ Utils on the build host and run from the repository root.

```sh
make -C firmware build-dg-myq &&
xz --threads=1 --check=crc32 --arm --lzma2=preset=9e,dict=1MiB \
  -c firmware/target/armv5te-unknown-linux-musleabi/release/dg-myq-cam \
  > "$OWNER_DATA_DIR/dg-myq-cam.xz" &&
SHA256=$(shasum -a 256 "$OWNER_DATA_DIR/dg-myq-cam.xz" | cut -d ' ' -f1) &&
ssh -p 2222 "root@$CAMERA_HOST" /oyc/update install "$SHA256" \
  < "$OWNER_DATA_DIR/dg-myq-cam.xz" &&
ssh -p 2222 "root@$CAMERA_HOST" /sbin/reboot
```

After reboot, `/oyc/update status` shows the selected payload's digest.
Updates are limited to 352 KiB compressed and 1 MiB unpacked. If there is
insufficient space to keep both versions, use `replace` in place of
`install`. It validates the incoming payload before removing the old one.
An interrupted replacement falls back to the daemon built into rootfs.
Use `/oyc/update rollback` and reboot to select that daemon again.

## Stage diagnostics on an older maintenance image

The earlier gzip-only Own Your Cameras development image can stage the current
daemon in RAM over maintenance SSH. Use the camera's pinned host key and the
same owner identity you use for maintenance. Run from the repository root.

```sh
make -C firmware build-dg-myq &&
REMOTE_BENCH=$(python3 firmware/cameras/dg-myq/scripts/stage-bench.py \
  "$CAMERA_HOST" firmware/target/armv5te-unknown-linux-musleabi/release/dg-myq-cam) &&
ssh -p 2222 "root@$CAMERA_HOST" "$REMOTE_BENCH/load-media" &&
ssh -p 2222 "root@$CAMERA_HOST" "$REMOTE_BENCH/dg-myq-cam media-status"
```

Reboot to clear staged files and return to normal maintenance startup.

## Run media diagnostics

Run from a maintenance boot with the camera service stopped.

```sh
/oyc/load-media
/oyc/dg-myq-cam media-video-check
/oyc/dg-myq-cam media-exposure-check
/oyc/dg-myq-cam media-audio-check
/oyc/dg-myq-cam media-light-check
```

The audio check records microphone blocks and plays the stock chime.
The other checks report video frames, ISP luma and the day/night ADC count.

## Start video and two-way audio at boot

Set the [runtime variables](README.md#runtime-configuration) in
`/rom/oyc/service.env`, add your viewer or recorder to the station host
routes, and reboot. Use a DHCP reservation for a stable stream address.

| MQTT controls | Function |
| --- | --- |
| `mic_volume`, `speaker_volume` | Input and output levels, initially 100% and 25% |
| `mirror`, `flip` | Horizontal and vertical orientation |
| `brightness`, `saturation`, `hue`, `contrast`, `sharpness` | ISP picture adjustments |
| `white_balance` | Automatic correction or a JXH42 preset |
| `anti_flicker`, `auto_exposure`, `ae_compensation` | Mains frequency, automatic exposure and target compensation |
| `main_bitrate`, `main_gop`, `main_fps_target` | Maximum bitrate, keyframe interval and output frame rate |
| `ir_mode` | Day, night or light-triggered automatic switching |

When the photocell reading is unavailable, Auto uses the image sensor.
In Night it briefly turns off the IR lamp to check for daylight.

If saved exposure or sharpness settings prevent media startup, back up
`/rom/oyc/settings.json` over maintenance SSH. Remove `anti_flicker` and
`auto_exposure` for exposure failures, or `sharpness` for edge-filter
failures. Edit the `values` object, keep mode `0600`, and reboot.

## Add the ONVIF stream to Home Assistant

1. Add `ONVIF_PORT` to `/rom/oyc/service.env` with a TCP port distinct from
   `RTSP_PORT`. Set `NTP_HOST` to the private IPv4 address of your time server.
   Add both Home Assistant and the time server to the station host routes, then reboot.
2. In Home Assistant, add the ONVIF integration manually. Enter the camera's
   station address, `ONVIF_PORT` and the RTSP credentials. The device service
   path is `/onvif/device_service`. Home Assistant requires its FFmpeg integration.
3. Use the `main` profile for live view. A recorder or go2rtc can also open
   `rtsp://CAMERA_HOST:RTSP_PORT/main_pcmu` using those credentials.

ONVIF starts after video and time sync. The authenticated `/snapshot.jpg`
endpoint is available when the JPEG encoder starts.

## Use talkback from a go2rtc dashboard

1. Add the go2rtc host's private IPv4 address to the camera's station host
   routes. Connect go2rtc to `rtsp://CAMERA_HOST:RTSP_PORT/main` with the
   camera's RTSP credentials. Keep backchannel enabled for this stream.
2. Select that named stream in a dashboard card that supports two-way audio
   through go2rtc. For example, set `live_provider: go2rtc` and `go2rtc.stream`
   in Advanced Camera Card. The DG-MYQ offers one H.264 stream and G.711 µ-law
   in both directions.
3. Use Home Assistant over HTTPS so the browser can open the microphone.
   Check for live video, listen to the camera, then press push-to-talk and
   confirm that the camera speaker plays your voice.

[go2rtc RTSP configuration](https://github.com/AlexxIT/go2rtc/blob/master/internal/rtsp/README.md)
[Advanced Camera Card go2rtc provider](https://github.com/dermotduffy/advanced-camera-card/blob/main/docs/configuration/cameras/live-provider.md#go2rtc)
[Advanced Camera Card talkback controls](https://github.com/dermotduffy/advanced-camera-card/blob/main/docs/usage/2-way-audio.md)
[Home Assistant microphone permissions](https://www.home-assistant.io/integrations/camera/#two-way-audio)

## Try video and two-way audio from SSH

With the normal service stopped, set `RTSP_ADDRESS` to the station address
and port and set `RTSP_USERNAME` and `RTSP_PASSWORD` in the maintenance shell.

```sh
/oyc/load-media
/oyc/dg-myq-cam media-serve
```

Open `rtsp://CAMERA_HOST:RTSP_PORT/main` with RTSP Digest credentials.
Reconnect if an audio device becomes ready after the stream opens.
