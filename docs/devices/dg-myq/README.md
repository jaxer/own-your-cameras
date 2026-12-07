# Digoo DG-MYQ

<img src="device.jpg" width="360" alt="Front of the Digoo DG-MYQ camera">

Fixed 720p Wi-Fi camera. This guide covers the `T821-B0 / 170220` board and stock application
build `23.00.00.40`.

| Part | Identification |
|---|---|
| SoC and boot | Goke GK7102, ARM1176, vendor U-Boot 2012.10 |
| Kernel and HAL | Linux `3.4.43-gk`, HAL `20151223` |
| Flash | 8 MiB XMC XM25QH64A, 3.3 V, JEDEC `20 70 17` |
| Wi-Fi | Realtek RTL8188FTV, USB ID `0bda:f179`, stock `8188fu.ko` |
| Image sensor | JXH42, sensor ID `0xa042` verified on the T821-B0 board |

## Back up the SPI flash

Power off the camera. Use a programmer with **3.3 V supply and 3.3 V SPI signals**, match pin 1
at both ends, and give the shell USB access to the programmer. Set `OWNER_DATA_DIR` to a new
private directory outside the repository so the fixed filenames cannot overwrite earlier reads.
A programmer can supply 3.3 V at VCC
while still driving the data lines at 5 V.

```sh
umask 077
flashrom -p ch341a_spi -c XM25QH64A -r "$OWNER_DATA_DIR/stock-first.bin"
flashrom -p ch341a_spi -c XM25QH64A -r "$OWNER_DATA_DIR/stock-second.bin"
cmp "$OWNER_DATA_DIR/stock-first.bin" "$OWNER_DATA_DIR/stock-second.bin"
wc -c "$OWNER_DATA_DIR/stock-first.bin"  # 8388608 bytes
```

Retain the raw programmer format for recovery. The flash controller reverses the byte order
within each 32-bit word. Decode that order for offline kernel and filesystem inspection.

[Build and boot the replacement userspace in QEMU](../../../firmware/cameras/dg-myq/README.md).

[Build the maintenance image and stage updates over SSH](../../../firmware/cameras/dg-myq/INSTALL.md).
