import hashlib
import importlib.util
import pathlib
import tempfile
import unittest

spec = importlib.util.spec_from_file_location('verify_release', pathlib.Path(__file__).with_name('verify-release.py'))
release = importlib.util.module_from_spec(spec)
spec.loader.exec_module(release)


class PromotionTests(unittest.TestCase):
    def test_promotion_requires_the_checksum_of_the_named_disk_image(self):
        with tempfile.TemporaryDirectory() as path:
            directory = pathlib.Path(path)
            image = directory / 'mobius-desktop-1.2.3.dmg'
            data = b'fixture disk image'
            image.write_bytes(data)
            digest = hashlib.sha256(data).hexdigest()
            receipt = directory / (image.name + '.sha256')
            receipt.write_text(f'{digest}  {image.name}\n')
            self.assertEqual(release.verify_checksum(directory, '1.2.3'), image)
            receipt.write_text(f'{digest}  wrong.dmg\n')
            with self.assertRaisesRegex(ValueError, 'checksum'):
                release.verify_checksum(directory, '1.2.3')
            receipt.write_text(f'{digest}  {image.name}\n')
            image.write_bytes(b'changed')
            with self.assertRaisesRegex(ValueError, 'checksum'):
                release.verify_checksum(directory, '1.2.3')

    def test_promotion_checks_the_app_identity_and_both_version_fields(self):
        info = dict(CFBundleIdentifier='app.mobius.desktop', CFBundleShortVersionString='1.2.3', CFBundleVersion='71')
        release.verify_version(info, '1.2.3', 71)
        for field in info:
            with self.subTest(field=field), self.assertRaisesRegex(ValueError, 'differs'):
                release.verify_version({**info, field:'different'}, '1.2.3', 71)


if __name__ == '__main__':
    unittest.main()
