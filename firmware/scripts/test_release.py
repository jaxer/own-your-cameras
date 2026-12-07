"""Release boundaries: link stubs and invalid models cannot become runtime assets."""
import importlib.util
import io
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch
import urllib.error

import bundle_image
import link_stubs
import release


class ReleaseBoundary(unittest.TestCase):
    def test_source_download_falls_back_without_relaxing_hash(self):
        data = b'isolated source fixture'
        with tempfile.TemporaryDirectory() as directory:
            archive = Path(directory) / 'source.tar.bz2'
            with patch.object(release, 'DROPBEAR_SHA256', release.digest(data)), patch.object(
                    release.urllib.request, 'urlopen', side_effect=[
                        urllib.error.HTTPError(release.DROPBEAR_URLS[0], 403, 'Forbidden', {}, None),
                        io.BytesIO(data)]) as opener:
                release.download_dropbear(archive)
            self.assertEqual(archive.read_bytes(), data)
            self.assertEqual(opener.call_count, 2)

    def test_source_download_rejects_wrong_content_without_writing_it(self):
        with tempfile.TemporaryDirectory() as directory:
            archive = Path(directory) / 'source.tar.bz2'
            with patch.object(release.urllib.request, 'urlopen', return_value=io.BytesIO(b'wrong source')):
                with self.assertRaisesRegex(ValueError, 'digest mismatch'):
                    release.download_dropbear(archive)
            self.assertFalse(archive.exists())

    def test_generated_link_interface_cannot_be_packaged_as_a_runtime_binary(self):
        manifest = json.loads((release.ROOT / 'firmware/abi/reolink-e1-zoom/hdal.json').read_text())
        with self.assertRaisesRegex(ValueError, 'link stubs'):
            release.check_binary(link_stubs.generate(manifest), 40)

    def test_binary_architecture_and_bounds_are_checked(self):
        for data in [b'', b'\x7fELF' + bytes(100), b'not an executable']:
            with self.assertRaises(ValueError): release.check_binary(data, 8)

    def test_builder_sources_exclude_build_inputs_and_deployment_material(self):
        for model in release.MODELS:
            paths = release.source_paths(model)
            self.assertTrue(paths)
            for path in paths:
                self.assertTrue(path.is_file(), path)
                self.assertFalse(any(p in path.parts for p in ('.tools', 'target', 'vendor', 'private', 'backups')))
                self.assertNotIn(path.suffix, ('.so', '.pak', '.bin', '.key'))

    def test_image_wrapper_refuses_modified_or_outside_files_before_execution(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            record = dict(schema=1, model='mi360', files={'payload': '0' * 64})
            (root / 'manifest.json').write_text(json.dumps(record))
            (root / 'payload').write_bytes(b'changed')
            with self.assertRaisesRegex(ValueError, 'differs'): bundle_image.verify(root)
            record['files'] = {'../outside': '0' * 64}
            (root / 'manifest.json').write_text(json.dumps(record))
            with self.assertRaisesRegex(ValueError, 'Unsafe'): bundle_image.verify(root)

    def test_dg_myq_fingerprints_exclude_mutable_partitions_and_require_the_stock_pair(self):
        script = release.ROOT / 'firmware/cameras/dg-myq/scripts/flash_image.py'
        spec = importlib.util.spec_from_file_location('dg_myq_flash_image', script)
        flash = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(flash)

        stock = bytearray(b'\xff') * flash.FLASH_SIZE
        stock[:8] = b'GK7101xx'
        board = flash.BOARD.ljust((len(flash.BOARD) + 3) & ~3, b' ')
        stock[8:8 + len(board)] = flash.reverse_words(board)
        layout = flash.PARTITIONS.ljust((len(flash.PARTITIONS) + 3) & ~3, b' ')
        stock[flash.BOOT_END:flash.BOOT_END + len(layout)] = flash.reverse_words(layout)
        kernel = b'kernel bytes'
        stock[flash.BOOTENV_END:flash.BOOTENV_END + len(kernel)] = kernel
        rootfs = bytearray(b'hsqs' + bytes(92))
        rootfs[40:48] = len(rootfs).to_bytes(8, 'little')
        stock[flash.ROOTFS_START:flash.ROOTFS_START + len(rootfs)] = flash.reverse_words(rootfs)
        lock = dict(firmware='fixture', kernel_sha256=release.digest(kernel),
                    rootfs_sha256=release.digest(rootfs))

        stock[flash.ROOTFS_END] = 0
        self.assertTrue(flash.qualified_rootfs(stock, lock).startswith(rootfs))
        stock[flash.ROOTFS_START + 60] ^= 1
        with self.assertRaisesRegex(ValueError, 'Stock rootfs'):
            flash.qualified_rootfs(stock, lock)
        stock[flash.ROOTFS_START + 60] ^= 1
        stock[flash.BOOTENV_END + 4] ^= 1
        with self.assertRaisesRegex(ValueError, 'Stock kernel'):
            flash.qualified_rootfs(stock, lock)


if __name__ == '__main__': unittest.main()
