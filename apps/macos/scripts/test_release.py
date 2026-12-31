import argparse
import hashlib
import importlib.util
import pathlib
import plistlib
import tempfile
import unittest
import unittest.mock
import xml.etree.ElementTree as ET
import appcast

spec = importlib.util.spec_from_file_location('verify_release', pathlib.Path(__file__).with_name('verify-release.py'))
release = importlib.util.module_from_spec(spec)
spec.loader.exec_module(release)


class PromotionTests(unittest.TestCase):
    def test_appcast_separates_the_visible_version_from_update_ordering_and_pins_bundle_id(self):
        args = argparse.Namespace(version='0.18.10', build_number=84, bundle_id='app.mobius.desktop.prod',
                                  date=None, minimum_system='27.3', notes_url='https://example.com/notes',
                                  url='https://example.com/update.zip', length=15, signature='test-signature')
        item = appcast.item(args)
        self.assertEqual(item.findtext(f'{release.SPARKLE}version'), '84')
        self.assertEqual(item.findtext(f'{release.SPARKLE}shortVersionString'), '0.18.10')
        self.assertEqual(item.findtext(f'{release.SPARKLE}bundleIdentifier'), 'app.mobius.desktop.prod')

    def test_promotes_only_the_matching_sparkle_archive_and_appcast(self):
        with tempfile.TemporaryDirectory() as temporary:
            directory = pathlib.Path(temporary)
            archive = directory / 'mobius-desktop-0.18.10.zip'
            archive.write_bytes(b'release archive')
            digest = hashlib.sha256(archive.read_bytes()).hexdigest()
            (directory / f'{archive.name}.sha256').write_text(f'{digest}  {archive.name}\n')
            feed = directory / 'appcast.xml'
            original = '''<rss xmlns:sparkle="http://www.andymatuschak.org/xml-namespaces/sparkle"><channel><item>
                <sparkle:bundleIdentifier>app.mobius.desktop.prod</sparkle:bundleIdentifier>
                <sparkle:version>84</sparkle:version><sparkle:shortVersionString>0.18.10</sparkle:shortVersionString>
                <enclosure url="https://github.com/citizenhicks/mobius/releases/download/mobius-desktop-v0.18.10/mobius-desktop-0.18.10.zip" length="15" sparkle:edSignature="test-signature"/>
                </item></channel></rss>'''
            feed.write_text(original)
            self.assertEqual(release.verify_appcast(directory, '0.18.10', 84), (archive, 'test-signature'))
            with self.assertRaisesRegex(ValueError, 'build number'):
                release.verify_appcast(directory, '0.18.10', 85)
            feed.write_text(original.replace('app.mobius.desktop.prod', 'app.mobius.desktop'))
            with self.assertRaisesRegex(ValueError, 'bundle identifier'):
                release.verify_appcast(directory, '0.18.10', 84)
            feed.write_text(original.replace('shortVersionString>0.18.10', 'shortVersionString>0.18.11'))
            with self.assertRaisesRegex(ValueError, 'requested version'):
                release.verify_appcast(directory, '0.18.10', 84)
            feed.write_text(original)
            archive.write_bytes(b'altered archive')
            with self.assertRaisesRegex(ValueError, 'checksum'):
                release.verify_appcast(directory, '0.18.10', 84)

    def test_appcast_keeps_at_most_ten_entries(self):
        with tempfile.TemporaryDirectory() as temporary:
            directory = pathlib.Path(temporary)
            existing = directory / 'existing.xml'
            output = directory / 'appcast.xml'
            tree = appcast.empty_feed('möbius for macOS', 'https://example.com')
            channel = tree.getroot().find('channel')
            for index in range(12, 0, -1):
                args = argparse.Namespace(version=f'0.18.{index}', build_number=index,
                                          bundle_id='app.mobius.desktop.prod', date=None,
                                          minimum_system='27.3', notes_url='https://example.com/tag/v',
                                          url='https://example.com/update.zip', length=15, signature='sig')
                channel.append(appcast.item(args))
            tree.write(existing, encoding='utf-8', xml_declaration=True)
            argv = [
                'appcast.py', '--existing', str(existing), '--output', str(output),
                '--version', '0.18.13', '--build-number', '13',
                '--bundle-id', 'app.mobius.desktop.prod',
                '--url', 'https://example.com/update.zip', '--length', '15',
                '--signature', 'sig', '--notes-url', 'https://example.com/tag/v0.18.13',
                '--minimum-system', '27.3',
            ]
            with unittest.mock.patch('sys.argv', argv):
                appcast.main()
            items = ET.parse(output).getroot().findall('channel/item')
            self.assertEqual(len(items), 10)
            self.assertEqual(items[0].findtext(f'{release.SPARKLE}shortVersionString'), '0.18.13')
            self.assertEqual(items[-1].findtext(f'{release.SPARKLE}shortVersionString'), '0.18.4')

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
                        {'SUFeedURL': release.FEED_URL},
                        {'CFBundleURLTypes': [{'CFBundleURLSchemes': ['app.mobius.desktop']}]},
                        {'MobiusCloud': {**info['MobiusCloud'], 'api': 'https://mobius.thinkingsand.dev'}}]:
            with self.subTest(changes=changes), self.assertRaisesRegex(ValueError, 'differs'):
                release.verify_version({**info, **changes}, version, 72)


if __name__ == '__main__':
    unittest.main()
