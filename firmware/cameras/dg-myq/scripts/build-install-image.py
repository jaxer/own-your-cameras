#!/usr/bin/env python3
"""Build a private DG-MYQ SPI image with key-only maintenance SSH."""

import argparse
import hashlib
import ipaddress
import json
import os
from pathlib import Path
import re
import shlex
import struct
import subprocess
import sys
import tempfile

from flash_image import FLASH_SIZE, ROOTFS_END, ROOTFS_START, pack_rootfs, qualified_rootfs, write_image

SCRIPTS = Path(__file__).resolve().parent
CAMERA = SCRIPTS.parent
REPO = SCRIPTS.parents[3]
sys.path.insert(0, str(REPO / 'tools/mi-360'))
sys.path.insert(0, str(REPO / 'tools/ds-kd8003-ime1'))
from build_dropbear import check_static_arm
from firmware import MARKER, pseudo_manifest, public_key


def digest(data):
    return hashlib.sha256(data).hexdigest()


def read_bounded(path, limit):
    with path.open('rb') as source:
        data = source.read(limit + 1)
    if not data or len(data) > limit:
        raise ValueError(f'{path.name}: unexpected file size')
    return data


def dump_pseudo(image, path):
    subprocess.run(['unsquashfs', '-no-progress', '-pf', path, image], check=True,
                   stdout=subprocess.DEVNULL)
    return pseudo_manifest(path.read_bytes())


def remove_elf_sections(data):
    # The kernel and uClibc loader use the ELF and program headers. Drop the
    # trailing section metadata without moving any of the mapped file data.
    elf = struct.Struct('<16sHHIIIIIHHHHHH')
    program = struct.Struct('<8I')
    (ident, kind, machine, _, _, offset, sections, _, size, entry_size, count,
     _, _, _) = elf.unpack_from(data)
    header_end = offset + count * entry_size
    if (ident[:7] != b'\x7fELF\x01\x01\x01' or (kind, machine) != (2, 40)
            or size != elf.size or offset < size or entry_size != program.size
            or not count or not header_end <= sections <= len(data)):
        raise ValueError('Unexpected recovery hostapd ELF layout')
    segment_ends = (file_offset + length for _, file_offset, _, _, length, *_
                    in program.iter_unpack(data[offset:header_end]) if length)
    end = max(header_end, max(segment_ends, default=0))
    if end > sections:
        raise ValueError('Recovery hostapd section table overlaps a program segment')
    trimmed = bytearray(data[:end])
    struct.pack_into('<I', trimmed, 32, 0)  # e_shoff
    struct.pack_into('<HHH', trimmed, 46, 0, 0, 0)  # e_shentsize, e_shnum, e_shstrndx
    return bytes(trimmed)


def recovery_files(path):
    settings = json.loads(read_bounded(path, 4096))
    if not isinstance(settings, dict) or set(settings) != {'ssid', 'psk', 'network'}:
        raise ValueError('Recovery config needs ssid, psk and network')
    ssid, psk = settings['ssid'], settings['psk']
    if not isinstance(ssid, str) or not re.fullmatch(r'[A-Za-z0-9 _-]{1,32}', ssid):
        raise ValueError('Use 1–32 letters, digits, spaces, underscores or hyphens for the recovery SSID')
    if not isinstance(psk, str) or not re.fullmatch(r'[0-9a-f]{64}', psk):
        raise ValueError('Use a lowercase 64-digit WPA2 PSK for recovery')
    subnet = ipaddress.IPv4Network(settings['network'])
    private = ('10.0.0.0/8', '172.16.0.0/12', '192.168.0.0/16')
    if subnet.prefixlen != 30 or not any(subnet.subnet_of(ipaddress.IPv4Network(net)) for net in private):
        raise ValueError('Use an unused RFC 1918 /30 for recovery')
    camera, client = subnet.hosts()
    ap = (
        f'interface=wlan0\ndriver=rtl871xdrv\nssid={ssid}\nhw_mode=g\nchannel=1\n'
        f'auth_algs=1\nwpa=2\nwpa_key_mgmt=WPA-PSK\nrsn_pairwise=CCMP\nwpa_psk={psk}\n'
    )
    dhcp = (
        f'interface wlan0\nstart {client}\nend {client}\nopt subnet {subnet.netmask}\n'
        'pidfile /tmp/oyc-recovery-dhcp.pid\nlease_file /tmp/oyc-recovery.leases\n'
    )
    return {
        'oyc/recovery-ap.conf': (ap.encode(), '600'),
        'oyc/recovery-dhcp.conf': (dhcp.encode(), '600'),
        'oyc/recovery-ip': (f'{camera}\n'.encode(), '600'),
    }


def build(stock, daemon, dropbear, xzdec, authorized_key, recovery, directory):
    original = directory / 'stock.squashfs'
    lock = json.loads((CAMERA / 'firmware/stock.lock.json').read_text())
    original.write_bytes(qualified_rootfs(stock, lock))
    before_pseudo = directory / 'stock.pseudo'
    before = dump_pseudo(original, before_pseudo)
    startup_path = 'etc/init.d/rcS'
    startup = subprocess.check_output(['unsquashfs', '-cat', original, startup_path])
    vendor_start = 'patch/bin/startup'
    hostapd_path = 'patch/bin/hostapd'
    if vendor_start not in before or b'\n/patch/bin/startup \n' not in startup:
        raise ValueError('Stock application startup differs from the supported build')
    startup = (CAMERA / 'firmware/rcS').read_bytes()
    hostapd = remove_elf_sections(subprocess.check_output(
        ['unsquashfs', '-cat', original, hostapd_path]))
    header, data = before_pseudo.read_bytes().split(MARKER, 1)
    removed = tuple(path.encode() + b' ' for path in (startup_path, vendor_start, hostapd_path))
    before_pseudo.write_bytes(b'\n'.join(
        line for line in header.split(b'\n') if not line.startswith(removed))
        + MARKER + data)
    del before[vendor_start]
    files = {
        'oyc/authorized_keys': (authorized_key, '600'),
        'oyc/dg-myq-cam': (daemon, '755'),
        'oyc/dropbearmulti': (dropbear, '755'),
        'oyc/xzminidec': (xzdec, '755'),
    }
    for name in ('start', 'run', 'payload', 'update', 'wifi', 'lease', 'recovery', 'set-network',
                 'load-media'):
        files[f'oyc/{name}'] = ((CAMERA / 'firmware' / name).read_bytes(), '755')
    if recovery is not None:
        files.update(recovery_files(recovery))
    if set(before) & (set(files) | {'oyc'}):
        raise ValueError('Maintenance paths already exist in the supplied image')
    overlay = ['oyc D 0 755 0 0']
    for index, (name, (data, mode)) in enumerate(files.items()):
        source = directory / f'entry-{index}'
        source.write_bytes(data)
        overlay.append(f'{name} F 0 {mode} 0 0 cat {shlex.quote(str(source))}')
    for path, replacement in ((startup_path, startup), (hostapd_path, hostapd)):
        source = directory / Path(path).name
        source.write_bytes(replacement)
        info = before[path]
        overlay.append(f"{path} F {info['mtime']} {info['mode']} {info['uid']} {info['gid']} cat "
                       + shlex.quote(str(source)))
        before[path] = dict(info, sha256=digest(replacement), size=len(replacement))
    overlay_pseudo = directory / 'overlay.pseudo'
    overlay_pseudo.write_text('\n'.join(overlay) + '\n')
    empty = directory / 'empty'
    empty.mkdir()
    root = before['/']
    image = directory / 'install.squashfs'
    subprocess.run(['mksquashfs', empty, image, '-pf', before_pseudo, '-pf', overlay_pseudo,
                    '-comp', 'xz', '-b', '1M', '-Xbcj', 'arm', '-noappend', '-no-xattrs',
                    '-no-progress', '-no-recovery', '-processors', '2', '-mkfs-time', '0',
                    '-root-time', str(root['mtime']), '-root-mode', root['mode'],
                    '-root-uid', '0', '-root-gid', '0'], check=True, stdout=subprocess.DEVNULL)
    after = dump_pseudo(image, directory / 'install.pseudo')
    before['/'] = dict(root, uid=0, gid=0)
    if set(after) != set(before) | set(files) | {'oyc'}:
        raise ValueError('Unexpected filesystem paths in the candidate')
    if any(after[name] != info for name, info in before.items()):
        raise ValueError('A stock filesystem entry was changed')
    if after['oyc'] != {'type': 'D', 'mtime': 0, 'mode': '755', 'uid': 0, 'gid': 0, 'extra': []}:
        raise ValueError('Maintenance directory verification failed')
    for name, (data, mode) in files.items():
        if after[name] != {'type': 'R', 'mtime': 0, 'mode': mode, 'uid': 0, 'gid': 0,
                           'size': len(data), 'sha256': digest(data)}:
            raise ValueError(f'Maintenance file verification failed: {name}')
    data = image.read_bytes()
    print(f'Rootfs uses {len(data)} of {ROOTFS_END - ROOTFS_START} bytes')
    return pack_rootfs(data)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('stock', type=Path)
    parser.add_argument('--stock-sha256', required=True)
    parser.add_argument('--daemon', type=Path, required=True)
    parser.add_argument('--dropbear', type=Path, required=True)
    parser.add_argument('--xzdec', type=Path, required=True)
    parser.add_argument('--authorized-key', type=Path, required=True)
    parser.add_argument('--recovery-config', type=Path)
    parser.add_argument('--output', type=Path, required=True)
    args = parser.parse_args()
    if args.output.resolve().is_relative_to(REPO):
        raise ValueError('Keep stock-derived images outside the repository')
    os.umask(0o077)
    stock = read_bounded(args.stock, FLASH_SIZE)
    if digest(stock) != args.stock_sha256:
        raise ValueError('Stock SHA-256 disagrees with the verified backup')
    daemon = read_bounded(args.daemon, 1024 * 1024)
    dropbear = read_bounded(args.dropbear, 1024 * 1024)
    xzdec = read_bounded(args.xzdec, 128 * 1024)
    for executable in (daemon, dropbear, xzdec):
        check_static_arm(executable)
    key = public_key(read_bounded(args.authorized_key, 4096).decode()).encode()
    with tempfile.TemporaryDirectory(prefix='dg-myq-install-') as name:
        rootfs = build(stock, daemon, dropbear, xzdec, key, args.recovery_config, Path(name))
    write_image(args.output, stock, rootfs)
    print('Built a private 8 MiB install image. Only rootfs changed.')


if __name__ == '__main__':
    main()
