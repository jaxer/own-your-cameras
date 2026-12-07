#!/usr/bin/env python3
"""Assemble an emulator image from a local stock dump and a native daemon build."""

import argparse
from pathlib import Path
import subprocess
import tempfile


from flash_image import FLASH_SIZE, ROOTFS_END, ROOTFS_START, pack_rootfs, stock_rootfs, write_image


def build_rootfs(stock, daemon, work):
    stock_image = work / "stock.squashfs"
    stock_image.write_bytes(stock_rootfs(stock))
    root = work / "root"
    for directory in ("bin", "dev", "proc", "sbin", "sys"):
        (root / directory).mkdir(parents=True)
    busybox = subprocess.check_output(["unsquashfs", "-cat", stock_image, "bin/busybox"])
    with daemon.open("rb") as source:
        executable = source.read(ROOTFS_END - ROOTFS_START + 1)
    if not 0 < len(executable) <= ROOTFS_END - ROOTFS_START:
        raise ValueError("daemon is empty or larger than the stock rootfs partition")
    programs = {
        "bin/busybox": busybox,
        "sbin/dg-myq-cam": executable,
        "init": Path(__file__).with_name("emulator-init").read_bytes(),
    }
    for name, contents in programs.items():
        path = root / name
        path.write_bytes(contents)
        path.chmod(0o755)
    (root / "sbin/init").symlink_to("../init")
    output = work / "bringup.squashfs"
    subprocess.run(
        ["mksquashfs", root, output, "-noappend", "-all-root", "-no-xattrs", "-comp", "xz",
         "-all-time", "0", "-mkfs-time", "0", "-no-progress", "-no-recovery",
         "-p", "dev/console c 600 0 0 5 1", "-p", "dev/null c 666 0 0 1 3"],
        check=True,
    )
    return pack_rootfs(output.read_bytes())


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("stock", type=Path, help="owner's raw SPI read")
    parser.add_argument("daemon", type=Path, help="static ARM dg-myq-cam build")
    parser.add_argument("output", type=Path, help="new private emulator image")
    args = parser.parse_args()
    with args.stock.open("rb") as source:
        stock = source.read(FLASH_SIZE + 1)
    with tempfile.TemporaryDirectory(prefix="dg-myq-") as temporary:
        rootfs = build_rootfs(stock, args.daemon, Path(temporary))
    write_image(args.output, stock, rootfs)


if __name__ == "__main__":
    main()
