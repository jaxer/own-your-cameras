"""Read and replace the root partition in DG-MYQ programmer order."""

import hashlib
import os
import tempfile


FLASH_SIZE = 8 * 1024 * 1024
BOOT_END = 0x40000
BOOTENV_END = 0x50000
ROOTFS_START = 0x1E0000
ROOTFS_END = 0x500000
BOARD = b"for GK7102 rb jxh42 v1.00 (GOKE)"
PARTITIONS = b"gk7101_flash:256K(boot),64K(bootenv),1600K(kernel),3200K(rootfs),320K(rom),2752K(APP)"


def reverse_words(data):
    if len(data) % 4:
        raise ValueError("SPI data must be word-aligned")
    result = bytearray(len(data))
    for index in range(4):
        result[index::4] = data[3 - index::4]
    return result


def stock_rootfs(stock):
    if len(stock) != FLASH_SIZE or not stock.startswith(b"GK7101"):
        raise ValueError("expected a raw 8 MiB GK7101/GK7102 SPI read")
    boot = reverse_words(stock[:BOOT_END])
    bootenv = reverse_words(stock[BOOT_END:BOOTENV_END])
    if BOARD not in boot or PARTITIONS not in bootenv:
        raise ValueError("stock bootloader or partition layout does not match the DG-MYQ build")
    rootfs = reverse_words(stock[ROOTFS_START:ROOTFS_END])
    if not rootfs.startswith(b"hsqs"):
        raise ValueError("expected a SquashFS at the DG-MYQ rootfs offset")
    return rootfs


def qualified_rootfs(stock, lock):
    rootfs = stock_rootfs(stock)
    firmware = lock["firmware"]
    # Hash the programmer-format kernel without erased flash at the end.
    kernel = stock[BOOTENV_END:ROOTFS_START].rstrip(b"\xff")
    if hashlib.sha256(kernel).hexdigest() != lock["kernel_sha256"]:
        raise ValueError(f"Stock kernel does not match DG-MYQ firmware {firmware}")
    # The v4 SquashFS superblock records bytes_used at offset 40.
    size = int.from_bytes(rootfs[40:48], "little")
    if not 96 <= size <= len(rootfs) or hashlib.sha256(rootfs[:size]).hexdigest() != lock["rootfs_sha256"]:
        raise ValueError(f"Stock rootfs does not match DG-MYQ firmware {firmware}")
    return rootfs


def pack_rootfs(data):
    capacity = ROOTFS_END - ROOTFS_START
    if len(data) > capacity:
        raise ValueError("replacement rootfs exceeds the stock partition")
    return reverse_words(data.ljust(capacity, b"\xff"))


def write_image(output, stock, rootfs):
    with tempfile.NamedTemporaryFile(prefix=".dg-myq-", dir=output.parent) as image:
        image.write(stock[:ROOTFS_START])
        image.write(rootfs)
        image.write(stock[ROOTFS_END:])
        image.flush()
        os.fsync(image.fileno())
        os.link(image.name, output)
