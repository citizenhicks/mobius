import hashlib
import importlib.util
import pathlib
import plistlib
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
        info = plistlib.loads((pathlib.Path(__file__).parents[1] / 'platform/Info.plist').read_bytes())
        info.update(CFBundleShortVersionString='1.2.3', CFBundleVersion='71')
        release.verify_version(info, '1.2.3', 71)
        for field in ('CFBundleIdentifier', 'CFBundleShortVersionString', 'CFBundleVersion'):
            with self.subTest(field=field), self.assertRaisesRegex(ValueError, 'differs'):
                release.verify_version({**info, field:'different'}, '1.2.3', 71)

    def test_production_moves_teams_without_changing_the_login_callback(self):
        self.assertEqual(release.signing_identity('0.18.9'), ('3T68GZFAR6', 'app.mobius.desktop'))
        self.assertEqual(release.signing_identity('0.18.10-rc.1'), ('C49WTF4DSV', 'app.mobius.desktop.nightly'))
        self.assertEqual(release.signing_identity('0.18.10'), ('C49WTF4DSV', 'app.mobius.desktop.prod'))
        info = plistlib.loads((pathlib.Path(__file__).parents[1] / 'platform/Info.plist').read_bytes())
        info.update(CFBundleShortVersionString='0.18.10', CFBundleVersion='84')
        release.verify_version(info, '0.18.10', 84)
        with self.assertRaisesRegex(ValueError, 'identifier'):
            release.verify_version({**info, 'CFBundleIdentifier': 'app.mobius.desktop'}, '0.18.10', 84)
        info['MobiusCloud']['callbackScheme'] = info['CFBundleIdentifier']
        with self.assertRaisesRegex(ValueError, 'Production Cloud'):
            release.verify_version(info, '0.18.10', 84)

    def test_stable_release_refuses_the_previous_cloud(self):
        info = plistlib.loads((pathlib.Path(__file__).parents[1] / 'platform/Info.plist').read_bytes())
        info.update(CFBundleIdentifier='app.mobius.desktop', CFBundleShortVersionString='0.18.0', CFBundleVersion='75')
        release.verify_version(info, '0.18.0', 75)
        for field, previous in [('api', 'https://mobius.thinkingsand.dev/'),
                                ('site', 'https://mobius.thinkingsand.dev'),
                                ('gateway', 'wss://mobius-{id}.thinkingsand.dev')]:
            with self.subTest(field=field), self.assertRaisesRegex(ValueError, 'Production Cloud'):
                release.verify_version({**info, 'MobiusCloud': {**info['MobiusCloud'], field: previous}},
                                       '0.18.0', 75)

    def test_nightly_requires_its_own_identity_callback_and_rc_number(self):
        bundle = 'app.mobius.desktop.nightly'
        version = '0.18.0-rc.1'
        info = dict(CFBundleIdentifier=bundle, CFBundleDisplayName='möbius Nightly',
                    CFBundleShortVersionString='0.18.0', CFBundleVersion='72',
                    MobiusReleaseVersion=version, CFBundleURLTypes=[{'CFBundleURLSchemes': [bundle]}],
                    MobiusCloud={'callbackScheme': bundle, 'api': 'https://mobius-nightly.thinkingsand.dev/',
                                 'gateway': 'wss://mobius-{id}-gwnightly.thinkingsand.dev'})
        release.verify_version(info, version, 72)
        for changes in [{'CFBundleIdentifier': 'app.mobius.desktop'},
                        {'MobiusReleaseVersion': '0.18.0-rc.2'},
                        {'CFBundleURLTypes': [{'CFBundleURLSchemes': ['app.mobius.desktop']}]},
                        {'MobiusCloud': {**info['MobiusCloud'], 'api': 'https://mobius.thinkingsand.dev'}}]:
            with self.subTest(changes=changes), self.assertRaisesRegex(ValueError, 'differs'):
                release.verify_version({**info, **changes}, version, 72)


if __name__ == '__main__':
    unittest.main()
