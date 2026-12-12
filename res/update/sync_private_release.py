"""Mirror complete, signed private releases for CN60's /updates/ location."""

import base64
import json
import os
import re
import subprocess
import tempfile
from pathlib import Path
from urllib.request import Request, urlopen

# Same pinned public key as PRIVATE_UPDATE_KEYS in src/update_metadata.rs.
os.environ['RUSTDESK_UPDATE_ED25519_KEY_ID'] = '2026-ed25519-private'
os.environ['RUSTDESK_UPDATE_ED25519_PUBLIC_KEY'] = base64.b64encode(bytes.fromhex(
    '7991ab730bafc0e2e76c3bd8f84f1bffae2b72e749d4e45f5c4b4977a87e2717'
)).decode()
from generate_update_metadata import command_verify, sha256_hex, verify_metadata_signature
from argparse import Namespace

REPO = 'minxiangnan/rustdesk'
BASE = f'https://github.com/{REPO}/releases/download'
ROOT = Path('/opt/rustdesk/updates')


def fetch_package(asset_id, artifact, destination):
    digest = artifact['sha256']
    size = artifact['size']
    if not re.fullmatch(r'[0-9a-f]{64}', digest) or type(size) is not int or size <= 0:
        raise ValueError('Invalid signed package size or digest')
    if type(asset_id) is not int or asset_id <= 0:
        raise ValueError('Invalid GitHub release asset ID')
    cache = ROOT.parent / '.release-downloads'
    cache.mkdir(mode=0o700, exist_ok=True)
    partial = cache / digest
    if partial.exists() and partial.stat().st_size >= size:
        if partial.stat().st_size == size and sha256_hex(partial) == digest:
            os.link(partial, destination)
            return partial
        partial.unlink()
    url = f'https://api.github.com/repos/{REPO}/releases/assets/{asset_id}'
    for attempt in range(3):
        result = subprocess.run([
            'curl', '-fsSL', '--proto', '=https', '--proto-redir', '=https',
            '--connect-timeout', '20', '--max-time', '600', '--speed-time', '45',
            '--speed-limit', '1024', '--continue-at', '-', '--max-filesize', str(size),
            '-o', str(partial), '-H', 'Accept: application/octet-stream', url,
        ])
        if result.returncode == 0:
            break
        if result.returncode == 33:
            partial.unlink(missing_ok=True)
        if attempt == 2:
            result.check_returncode()
    if partial.stat().st_size != size or sha256_hex(partial) != digest:
        partial.unlink()
        raise ValueError(f'Corrupt download: {destination.name}')
    os.link(partial, destination)
    return partial


def sync():
    api = Request(f'https://api.github.com/repos/{REPO}/releases/latest',
                  headers={'User-Agent': 'CN60-release-mirror'})
    with urlopen(api, timeout=30) as response:
        release = json.load(response)
    tag = release['tag_name']
    match = re.fullmatch(r'v(\d+\.\d+\.\d+)-\d+', tag, flags=re.ASCII)
    if not match or release['draft'] or release['prerelease']:
        raise ValueError('Expected a published stable build')
    version = match[1]
    assets = {f'rustdesk-{version}-{arch}.{ext}': (platform, arch, ext)
              for platform, ext in [('windows', 'exe'), ('macos', 'dmg')]
              for arch in ['x86_64', 'aarch64']}
    assets[f'rustdesk-{version}-aarch64-signed.apk'] = ('android', 'aarch64', 'apk')
    metadata, signature = 'rustdesk-update.json', 'rustdesk-update.json.sig'
    expected = set(assets) | {metadata, signature}
    asset_ids = {item['name']: item['id'] for item in release['assets']}
    if not expected.issubset(asset_ids):
        raise ValueError(f'{tag} is incomplete')

    latest = ROOT / 'latest.json'
    if latest.exists() and json.loads(latest.read_text())['tag_name'] == tag:
        return
    with tempfile.TemporaryDirectory(dir=ROOT.parent) as staging:
        staged = Path(staging) / tag
        staged.mkdir(mode=0o755)

        def fetch(name):
            asset_id = asset_ids[name]
            if type(asset_id) is not int or asset_id <= 0:
                raise ValueError('Invalid GitHub release asset ID')
            subprocess.run(['curl', '-fsSL', '--proto', '=https', '--proto-redir', '=https',
                            '--retry', '2', '--max-time', '600', '-o', str(staged / name),
                            '-H', 'Accept: application/octet-stream',
                            f'https://api.github.com/repos/{REPO}/releases/assets/{asset_id}'], check=True)
        fetch(metadata)
        fetch(signature)
        raw = (staged / metadata).read_bytes()
        verify_metadata_signature(raw, json.loads((staged / signature).read_bytes()))
        signed = json.loads(raw)
        items = signed['artifacts']
        selectors = {item['file_name']: (item['platform'], item['arch'], item['format'])
                     for item in items}
        if signed['release_id'] != tag or len(items) != len(assets) or selectors != assets:
            raise ValueError('Signed metadata does not describe all five target packages')
        cached = []
        for item in items:
            name = item['file_name']
            cached.append(fetch_package(asset_ids[name], item, staged / name))
        command_verify(Namespace(metadata=staged / metadata, signature=staged / signature,
                                 artifact=[staged / name for name in assets], release_id=tag,
                                 version=tag[1:], package_id='rustdesk', release_base_url=BASE))
        dest = ROOT / tag
        if dest.exists():
            if any((staged / name).stat().st_size != (dest / name).stat().st_size for name in expected):
                raise ValueError('Existing version differs from the published release')
            command_verify(Namespace(metadata=dest / metadata, signature=dest / signature,
                                     artifact=[dest / name for name in assets], release_id=tag,
                                     version=tag[1:], package_id='rustdesk', release_base_url=BASE))
            if (dest / metadata).read_bytes() != raw:
                raise ValueError('Existing version has different signed metadata')
        else:
            staged.rename(dest)
        index = Path(staging) / 'latest.json'
        index.write_text(json.dumps({'tag_name': tag}) + '\n')
        index.replace(latest)
        for package in cached:
            package.unlink(missing_ok=True)


if __name__ == '__main__':
    sync()
