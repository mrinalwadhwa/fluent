"""Verify packaging without SSH, providers, or a candidate build."""
import hashlib
import json
from pathlib import Path
import runpy
import tempfile
import unittest


class PackageTests(unittest.TestCase):
    def setUp(self):
        self.package = runpy.run_path(str(Path(__file__).with_name('ssh-evidence-package.py')))
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.output = Path(self.temp.name)
        self.candidate = 'a' * 40
        self.scenarios = self.package['SCENARIOS']
        files = {'candidate.txt': self.candidate + '\n', 'command.txt': self.package['CHECK'] + '\n',
                 'local-version.txt': 'fluent ' + self.candidate[:8], 'local-binary.sha256': 'b' * 64,
                 'local-host.txt': 'macOS fixture', 'scenarios.json': json.dumps(dict.fromkeys(self.scenarios, 'exercise scenario'))}
        for provider in self.package['PROVIDERS']:
            source = {'name': 'private-source-' + provider, 'host': 'secret-host.example', 'project_root': '/private/remote/project'}
            terminals = [{'provider': provider, 'can_control': True}]
            snapshot = {'schema_version': 1, 'source_id': source['project_root'], 'work': [{'workers': [{'terminal': terminals[0]}]}]}
            files.update({provider + '-source.json': json.dumps(source),
                          provider + '-before.json': json.dumps(snapshot), provider + '-after.json': json.dumps(snapshot),
                          provider + '-invocations.json': json.dumps(terminals),
                          provider + '-remote-versions.txt': 'fluent ' + self.candidate[:8],
                          provider + '-remote-binary.sha256': 'c' * 64 + '  /private/bin/fluent\n',
                          provider + '-remote-status.txt': 'completed fixture',
                          provider + '.typescript': '\x1b[32mObserve\x1b[0m Control Disconnected\nsecret-host.example /private/remote/project RAW-PRIVATE-OUTPUT'})
            for scenario in self.scenarios:
                files[provider + '-' + scenario + '.txt'] = 'pass ' + provider + ' ' + scenario + ': action and observed result\n'
        for name, content in files.items():
            (self.output / name).write_text(content)
        (self.output / 'dashboard-home').mkdir()
        (self.output / 'dashboard-home/secret').write_text('DASHBOARD-SECRET')
        self.required = set(files)

    def assemble(self):
        self.package['package'](self.output, self.candidate)

    def test_complete_package_binds_every_observation_and_file(self):
        self.assemble()
        raw = (self.output / 'host-evidence.json').read_bytes()
        document = json.loads(raw)
        self.assertEqual(set(document), {'schema_version', 'producer', 'check', 'working_directory', 'result', 'run_at', 'output'})
        self.assertEqual(document['schema_version'], 1)
        self.assertEqual(document['check'], 'bash tests/host/check-ssh-agent-terminal.sh')
        self.assertEqual(document['working_directory'], '.')
        self.assertEqual(document['result'], 'pass')
        self.assertRegex(document['run_at'], r'^\d{4}-\d\d-\d\dT.*Z$')
        summary = json.loads(document['output'])
        self.assertEqual(summary['candidate'], self.candidate)
        manifest_bytes = (self.output / 'manifest.json').read_bytes()
        self.assertEqual(summary['manifest_sha256'], hashlib.sha256(manifest_bytes).hexdigest())
        self.assertEqual(summary['manifest'], json.loads(manifest_bytes))
        self.assertEqual({r['path'] for r in summary['manifest']}, self.required)
        for row in summary['manifest']:
            data = (self.output / row['path']).read_bytes()
            self.assertEqual(row['size'], len(data))
            self.assertEqual(row['sha256'], hashlib.sha256(data).hexdigest())
        for provider in self.package['PROVIDERS']:
            entry = summary['providers'][provider]
            self.assertEqual(set(entry['observations']), set(self.scenarios))
            for scenario, observation in entry['observations'].items():
                self.assertEqual(observation, (self.output / (provider + '-' + scenario + '.txt')).read_text().strip())
            self.assertEqual([x['text'] for x in entry['terminal_excerpts']], ['Observe', 'Control', 'Disconnected'])
        self.assertLessEqual(len(raw), 256 * 1024)
        for secret in ('secret-host.example', '/private/', 'RAW-PRIVATE-OUTPUT', 'DASHBOARD-SECRET', 'private-source-'):
            self.assertNotIn(secret, raw.decode())

    def assert_incomplete(self):
        with self.assertRaises((ValueError, OSError)):
            self.assemble()
        self.assertTrue((self.output / 'incomplete.txt').exists())
        self.assertFalse((self.output / 'host-evidence.json').exists())
        self.assertFalse((self.output / 'result.txt').exists())

    def test_missing_every_required_file_fails_closed(self):
        for name in sorted(self.required):
            with self.subTest(name=name):
                path = self.output / name
                data = path.read_bytes()
                path.unlink()
                self.assert_incomplete()
                path.write_bytes(data)

    def test_invalid_or_private_content_retains_raw_proof(self):
        cases = [('candidate.txt', 'd' * 40), ('command.txt', 'other command'),
                 ('local-version.txt', 'wrong candidate'), ('codex-remote-binary.sha256', 'invalid'),
                 ('codex-after.json', '{}'), ('codex-invocations.json', '[]'),
                 ('codex-sources.txt', 'fail unfinished'), ('codex-sources.txt', 'pass ' + 'x' * (256 * 1024)),
                 ('codex-sources.txt', 'pass unsafe\x1b[2J observation'),
                 ('codex-sources.txt', 'pass secret-host.example observed'),
                 ('codex-sources.txt', 'pass /private/remote/project observed')]
        for name, content in cases:
            with self.subTest(name=name):
                path = self.output / name
                original = path.read_bytes()
                path.write_text(content)
                (self.output / 'result.txt').write_text('stale pass')
                (self.output / 'host-evidence.json').write_text('stale pass')
                self.assert_incomplete()
                self.assertEqual(path.read_text(), content)
                path.write_bytes(original)

    def test_symlinks_and_nonregular_files_are_rejected(self):
        path = self.output / 'codex.typescript'
        path.unlink()
        path.symlink_to(self.output / 'local-version.txt')
        self.assert_incomplete()
        path.unlink()
        path.mkdir()
        self.assert_incomplete()

    def test_aggregate_limit_does_not_truncate_observations(self):
        for provider in self.package['PROVIDERS']:
            for scenario in self.scenarios:
                (self.output / (provider + '-' + scenario + '.txt')).write_text('pass ' + '😀' * 4000)
        self.assert_incomplete()


if __name__ == '__main__':
    unittest.main()
