#!/usr/bin/env python3
"""Verify the exact Developer ID disk image, enclosed app, and production Sparkle update before promotion."""
import argparse
import hashlib
import pathlib
import plistlib
import re
import subprocess
import tempfile
import tomllib
import xml.etree.ElementTree as ET

TEAM_ID = 'C49WTF4DSV'
PRODUCTION_CALLBACK = 'app.mobius.desktop'
SPARKLE = '{http://www.andymatuschak.org/xml-namespaces/sparkle}'
FEED_URL = 'https://github.com/citizenhicks/mobius/releases/download/mobius-desktop-appcast/appcast.xml'


def signing_identity(version):
    base, _, rc = version.partition('-rc.')
    if rc:
        return TEAM_ID, 'app.mobius.desktop.nightly'
    # Retain the original signing requirement when verifying older downloads.
    if tuple(map(int, base.split('.'))) < (0, 18, 10):
        return '3T68GZFAR6', 'app.mobius.desktop'
    return TEAM_ID, 'app.mobius.desktop.prod'


def verify_checksum(directory, version):
    if not re.fullmatch(r'[0-9]+\.[0-9]+\.[0-9]+(?:-rc\.[1-9][0-9]*)?', version):
        raise ValueError('Expected X.Y.Z or X.Y.Z-rc.N')
    image = directory / f'mobius-desktop-{version}.dmg'
    with image.open('rb') as source:
        digest = hashlib.file_digest(source, 'sha256').hexdigest()
    if (directory / f'{image.name}.sha256').read_text().split() != [digest, image.name]:
        raise ValueError('Disk image checksum or filename differs')
    return image


def verify_appcast(directory, version, build_number):
    if not re.fullmatch(r'[0-9]+\.[0-9]+\.[0-9]+', version):
        raise ValueError('Expected a numeric X.Y.Z production version for Sparkle')
    archive = directory / f'mobius-desktop-{version}.zip'
    with archive.open('rb') as source:
        digest = hashlib.file_digest(source, 'sha256').hexdigest()
    if (directory / f'{archive.name}.sha256').read_text().split() != [digest, archive.name]:
        raise ValueError('Archive checksum or filename differs')
    _, bundle_id = signing_identity(version)
    item = ET.parse(directory / 'appcast.xml').find('channel/item')
    if item is None or item.findtext(f'{SPARKLE}shortVersionString') != version:
        raise ValueError('Appcast does not promote the requested version')
    if item.findtext(f'{SPARKLE}version') != str(build_number):
        raise ValueError('Appcast bundle build number differs')
    if item.findtext(f'{SPARKLE}bundleIdentifier') != bundle_id:
        raise ValueError('Appcast bundle identifier differs')
    enclosure = item.find('enclosure')
    url = f'https://github.com/citizenhicks/mobius/releases/download/mobius-desktop-v{version}/{archive.name}'
    if enclosure is None or enclosure.get('url') != url:
        raise ValueError('Appcast archive URL differs')
    if enclosure.get('length') != str(archive.stat().st_size):
        raise ValueError('Appcast archive size differs')
    signature = enclosure.get(f'{SPARKLE}edSignature')
    if not signature:
        raise ValueError('Appcast has no signature')
    return archive, signature


def verify_version(info, version, build_number):
    base, _, rc = version.partition('-rc.')
    _, bundle_id = signing_identity(version)
    cloud = info.get('MobiusCloud', {})
    schemes = [scheme for entry in info.get('CFBundleURLTypes', [])
               for scheme in entry.get('CFBundleURLSchemes', [])]
    if rc:
        if (info.get('MobiusReleaseVersion') != version or info.get('CFBundleDisplayName') != 'möbius Nightly'
                or info.get('SUFeedURL') is not None
                or cloud.get('callbackScheme') != bundle_id or schemes != [bundle_id]
                or cloud.get('gateway') != 'wss://mobius-{id}-gwnightly.thinkingsand.dev'
                or cloud.get('api', '').rstrip('/') != 'https://mobius-nightly.thinkingsand.dev'):
            raise ValueError('Nightly release version, identity or Cloud configuration differs')
    elif tuple(map(int, base.split('.'))) >= (0, 18, 0):
        if (cloud.get('callbackScheme') != PRODUCTION_CALLBACK or schemes != [PRODUCTION_CALLBACK]
                or cloud.get('api') != 'https://mobius-prod.thinkingsand.dev/'
                or cloud.get('site') != 'https://mobius-prod.thinkingsand.dev'
                or cloud.get('gateway') != 'wss://mobius-{id}-gwprod.thinkingsand.dev'):
            raise ValueError('Production Cloud configuration differs')
    if (info.get('CFBundleIdentifier'), info.get('CFBundleShortVersionString'), info.get('CFBundleVersion')) != (
        bundle_id, base, str(build_number)
    ):
        raise ValueError('Desktop bundle identifier, version or build number differs')


def verify(directory, version, build_number):
    image = verify_checksum(directory, version)
    nightly = '-rc.' in version
    team, bundle_id = signing_identity(version)
    developer_id = (f'anchor apple generic and certificate leaf[subject.OU] = "{team}" '
                    'and certificate leaf[field.1.2.840.113635.100.6.1.13] exists')

    def run(*args):
        subprocess.run(args, check=True)

    def verify_app(app):
        if app.is_symlink() or not app.is_dir():
            raise ValueError('Release package is missing the desktop app')
        if nightly:
            appearance = plistlib.loads((app / 'Contents/Resources/ChannelAppearance.plist').read_bytes())
            if appearance.get('label') != 'NIGHTLY':
                raise ValueError('Expected nightly channel artwork')
        run('codesign', '--verify', '--strict', '--deep', app)
        run('codesign', '--verify', '--strict', '-R=' + developer_id + f' and identifier "{bundle_id}"', app)
        run('xcrun', 'stapler', 'validate', app)
        run('spctl', '--assess', '--type', 'execute', app)
        with (app / 'Contents/Info.plist').open('rb') as source:
            verify_version(plistlib.load(source), version, build_number)

    # Historical release images were identified by the filename up to its first dot.
    image_id = 'mobius-desktop-' + version.split('.')[0]
    run('codesign', '--verify', '--strict', '-R=' + developer_id + f' and identifier "{image_id}"', image)
    run('xcrun', 'stapler', 'validate', image)
    run('spctl', '--assess', '--type', 'open', '--context', 'context:primary-signature', image)
    with tempfile.TemporaryDirectory(prefix='mobius-verify-dmg-') as location:
        run('hdiutil', 'attach', '-readonly', '-nobrowse', '-noautoopen', '-mountpoint', location, image)
        try:
            verify_app(pathlib.Path(location) / ('möbius Nightly.app' if nightly else 'möbius.app'))
        finally:
            run('hdiutil', 'detach', location)

    if nightly:
        return None

    archive, signature = verify_appcast(directory, version, build_number)
    with tempfile.TemporaryDirectory(prefix='mobius-verify-zip-') as location:
        run('ditto', '-x', '-k', archive, location)
        verify_app(pathlib.Path(location) / 'möbius.app')
    return signature


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('directory', type=pathlib.Path)
    parser.add_argument('version')
    parser.add_argument('--manifest', type=pathlib.Path, default=pathlib.Path(__file__).resolve().parents[1] / 'Cargo.toml')
    args = parser.parse_args()
    with args.manifest.open('rb') as source:
        package = tomllib.load(source)['package']
    if package['version'] != args.version:
        raise ValueError('Tagged release source version differs')
    signature = verify(args.directory, args.version, package['metadata']['bundle']['build-number'])
    if signature is not None:
        print(signature)
