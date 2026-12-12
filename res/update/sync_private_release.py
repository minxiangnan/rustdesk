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
from generate_update_metadata import command_verify, verify_metadata_signature
from argparse import Namespace

REPO = 'minxiangnan/rustdesk'
BASE = f'https://github.com/{REPO}/releases/download'
ROOT = Path('/opt/rustdesk/updates')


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
        selectors = {item['file_name']: (item['platform'], item['arch'], item['format'])
                     for item in json.loads(raw)['artifacts']}
        if selectors != assets:
            raise ValueError('Signed metadata does not describe all five target packages')
        for name in assets:
            fetch(name)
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


if __name__ == '__main__':
    sync()
