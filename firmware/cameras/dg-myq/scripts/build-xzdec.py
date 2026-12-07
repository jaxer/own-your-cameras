#!/usr/bin/env python3
"""Build the pinned XZ Embedded decoder for the DG-MYQ maintenance image."""
import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile

SCRIPTS = Path(__file__).resolve().parent
FIRMWARE = SCRIPTS.parents[2]
ATOMICS = FIRMWARE.parent / 'tools/ds-kd8003-ime1/sync_atomics.c'
sys.path.insert(0, str(FIRMWARE / 'scripts'))
from download import fetch

PIN = json.loads((SCRIPTS.parent / 'xz-embedded.json').read_text())
REVISION = PIN['revision']
SHA256 = PIN['sha256']
URL = f'https://codeload.github.com/tukaani-project/xz-embedded/tar.gz/{REVISION}'


def build(output):
    output.parent.mkdir(parents=True, exist_ok=True)
    archive = FIRMWARE / '.tools' / f'xz-embedded-{REVISION}.tar.gz'
    archive.parent.mkdir(parents=True, exist_ok=True)
    if not archive.exists():
        with tempfile.TemporaryDirectory(prefix='xz-download-', dir=archive.parent) as temp:
            download = Path(temp) / archive.name
            download.write_bytes(fetch(URL, SHA256))
            download.replace(archive)
    if hashlib.sha256(archive.read_bytes()).hexdigest() != SHA256:
        raise ValueError('Cached XZ Embedded archive differs from the pinned source')

    with tempfile.TemporaryDirectory(prefix='build-xzdec-', dir=output.parent) as temp:
        with tarfile.open(archive, 'r:gz') as bundle:
            bundle.extractall(temp, filter='data')
        source = Path(temp) / f'xz-embedded-{REVISION}'
        linux = source / 'linux/lib/xz'
        binary = Path(temp) / output.name
        subprocess.run([
            SCRIPTS / 'zig-linker', '-static', '-Os', '-s', '-DXZ_DEC_DYNALLOC',
            '-DXZ_DEC_CONCATENATED', '-DXZ_DEC_ARM', '-DDICT_SIZE_MAX=4194304',
            '-I', source / 'linux/include/linux', '-I', source / 'userspace',
            source / 'userspace/xzminidec.c', linux / 'xz_crc32.c',
            linux / 'xz_dec_stream.c', linux / 'xz_dec_lzma2.c', linux / 'xz_dec_bcj.c', ATOMICS,
            '-o', binary,
        ], check=True)
        binary.replace(output)


if __name__ == '__main__':
    build(Path(sys.argv[1]))
