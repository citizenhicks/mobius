#!/usr/bin/env python3
"""Verify the exact Developer ID disk image and enclosed app before promotion."""
import argparse
import hashlib
import pathlib
import plistlib
import re
import subprocess
import tempfile
import tomllib

TEAM_ID = '3T68GZFAR6'
BUNDLE_ID = 'app.mobius.desktop'
DEVELOPER_ID = (f'anchor apple generic and certificate leaf[subject.OU] = "{TEAM_ID}" '
                'and certificate leaf[field.1.2.840.113635.100.6.1.13] exists')


def verify_checksum(directory, version):
    if not re.fullmatch(r'[0-9]+\.[0-9]+\.[0-9]+', version):
        raise ValueError('Expected a numeric X.Y.Z version')
    image = directory / f'mobius-desktop-{version}.dmg'
    with image.open('rb') as source:
        digest = hashlib.file_digest(source, 'sha256').hexdigest()
    if (directory / f'{image.name}.sha256').read_text().split() != [digest, image.name]:
        raise ValueError('Disk image checksum or filename differs')
    return image


def verify_version(info, version, build_number):
    if (info.get('CFBundleIdentifier'), info.get('CFBundleShortVersionString'), info.get('CFBundleVersion')) != (
        BUNDLE_ID, version, str(build_number)
    ):
        raise ValueError('Desktop bundle identifier, version or build number differs')


def verify(directory, version, build_number):
    image = verify_checksum(directory, version)
    def run(*args):
        subprocess.run(args, check=True)

    # Historical release images were identified by the filename up to its first dot.
    image_id = 'mobius-desktop-' + version.split('.')[0]
    run('codesign', '--verify', '--strict', '-R=' + DEVELOPER_ID + f' and identifier "{image_id}"', image)
    run('xcrun', 'stapler', 'validate', image)
    run('spctl', '--assess', '--type', 'open', '--context', 'context:primary-signature', image)
    with tempfile.TemporaryDirectory(prefix='mobius-verify-dmg-') as location:
        run('hdiutil', 'attach', '-readonly', '-nobrowse', '-noautoopen', '-mountpoint', location, image)
        try:
            app = pathlib.Path(location) / 'möbius.app'
            if app.is_symlink() or not app.is_dir():
                raise ValueError('Disk image is missing the desktop app')
            run('codesign', '--verify', '--strict', '--deep', app)
            run('codesign', '--verify', '--strict', '-R=' + DEVELOPER_ID + f' and identifier "{BUNDLE_ID}"', app)
            run('xcrun', 'stapler', 'validate', app)
            run('spctl', '--assess', '--type', 'execute', app)
            with (app / 'Contents/Info.plist').open('rb') as source:
                verify_version(plistlib.load(source), version, build_number)
        finally:
            run('hdiutil', 'detach', location)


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
    verify(args.directory, args.version, package['metadata']['bundle']['build-number'])
