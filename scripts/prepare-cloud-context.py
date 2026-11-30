"""Prepare a server-only Docker context from tracked source and its license notices."""
import argparse
from pathlib import Path
import shutil
import subprocess

ROOT = Path(__file__).resolve().parents[1]
MEMBERS = ('server', 'crates/social')


def create(output, notices, root=ROOT):
    if not notices.read_text(encoding='utf-8').strip():
        raise ValueError('Rust third-party notices are empty')
    if output.exists() and any(output.iterdir()):
        raise ValueError('Build context must be empty')
    output.mkdir(parents=True, exist_ok=True)
    for member in MEMBERS:
        # Copy the tracked working-tree snapshot, including staged new files and local edits; never build/data directories.
        tracked = subprocess.check_output(['git', 'ls-files', '-z', '--', member], cwd=root).decode().split('\0')
        for name in filter(None, tracked):
            source = root / name
            if source.is_file():
                destination = output / name
                destination.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy2(source, destination)
    shutil.copy2(root / 'Cargo.toml', output / 'Cargo.toml')
    shutil.copy2(root / 'Cargo.lock', output / 'Cargo.lock')
    shutil.copy2(root / 'server/Dockerfile', output / 'Dockerfile')
    shutil.copy2(root / 'LICENSE', output / 'LICENSE')
    shutil.copy2(root / 'NOTICE', output / 'NOTICE')
    shutil.copy2(notices, output / 'THIRD-PARTY-NOTICES.txt')
    return output


if __name__ == '__main__':
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('--output', type=Path, required=True)
    p.add_argument('--third-party-notices', type=Path, required=True, help='cargo-about generated Rust dependency notices')
    a = p.parse_args()
    print(create(a.output, a.third_party_notices))
