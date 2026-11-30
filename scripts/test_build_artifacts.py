"""Artifact boundaries, using fixtures without Cargo, Docker or network."""
import importlib.util
from pathlib import Path
import tempfile
import unittest


def load(name):
    spec = importlib.util.spec_from_file_location(name, Path(__file__).with_name(name + '.py'))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


cloud = load('prepare-cloud-context')


class ArtifactTests(unittest.TestCase):
    def test_context_contains_only_server_inputs(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            notices = root / 'notices.txt'
            notices.write_text('Rust dependency license text')
            context = cloud.create(root / 'context', notices)
            for file in ('LICENSE', 'NOTICE', 'Cargo.lock', 'Cargo.toml', 'server/account/index.html',
                         'server/account/account.js', 'server/account/account.css', 'server/account/nest.svg',
                         'server/src/account_site.rs'):
                self.assertEqual((context / file).read_bytes(), (cloud.ROOT / file).read_bytes())
            self.assertEqual((context / 'THIRD-PARTY-NOTICES.txt').read_bytes(), notices.read_bytes())
            for name in ('web', 'web-manifest.json', 'target', 'connector', 'agent', 'client', 'crates/runtime'):
                self.assertFalse((context / name).exists())
            with self.assertRaisesRegex(ValueError, 'must be empty'):
                cloud.create(context, notices)

    def test_missing_license_text_is_rejected(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            notices = root / 'notices.txt'
            notices.write_text('  ')
            with self.assertRaisesRegex(ValueError, 'notices are empty'):
                cloud.create(root / 'context', notices)
            self.assertFalse((root / 'context').exists())


if __name__ == '__main__':
    unittest.main()
