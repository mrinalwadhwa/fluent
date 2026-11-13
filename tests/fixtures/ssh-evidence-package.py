"""Package allowlisted SSH observations; keep raw host evidence external."""
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import re
import stat
import unicodedata

CHECK = 'bash tests/host/check-ssh-agent-terminal.sh'
PROVIDERS = ('codex', 'claude', 'pi')
SCENARIOS = ('sources', 'embedded-observe', 'embedded-control', 'fullscreen',
             'disconnect', 'completion', 'cancellation', 'failure-return')
MAX_DOCUMENT = 256 * 1024
# Only fixed interface vocabulary can leave a raw capture. Offsets refer to
# the original capture bytes, whose digest appears in the manifest.
LABELS = re.compile(rb'\b(?:Observe|Control|Disconnected|Unavailable)\b')
CONTROLS = re.compile(rb'\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\)|[@-_])|[\x00-\x08\x0b-\x1f\x7f-\x9f]')


def encoded(value):
    return (json.dumps(value, ensure_ascii=True, sort_keys=True, indent=2) + '\n').encode('utf-8')


def require(condition, message):
    if not condition:
        raise ValueError(message)


def read_file(directory, name, capture=False):
    """Hash one regular file without following a symlink or buffering captures."""
    descriptor = os.open(name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=directory)
    with os.fdopen(descriptor, 'rb') as stream:
        before = os.fstat(stream.fileno())
        require(stat.S_ISREG(before.st_mode), name + ': expected a regular file')
        digest = hashlib.sha256()
        content = bytearray()
        excerpts = []
        size = 0
        while True:
            chunk = stream.read(65536)
            if not chunk:
                break
            digest.update(chunk)
            if capture:
                content.extend(chunk[:max(0, 32768 - len(content))])
            else:
                require(size + len(chunk) <= MAX_DOCUMENT, name + ': supporting text exceeds package limit')
                content.extend(chunk)
            size += len(chunk)
        if capture:
            # Strip recognized terminal controls before selecting fixed labels.
            # Map each remaining byte back to its original capture offset.
            offsets = []
            plain = bytearray()
            cursor = 0
            for control in CONTROLS.finditer(content):
                plain.extend(content[cursor:control.start()])
                offsets.extend(range(cursor, control.start()))
                cursor = control.end()
            plain.extend(content[cursor:])
            offsets.extend(range(cursor, len(content)))
            for match in LABELS.finditer(plain):
                if len(excerpts) == 12:
                    break
                excerpts.append({'offset': offsets[match.start()], 'text': match[0].decode('ascii')})
        after = os.fstat(stream.fileno())
        require((before.st_size, before.st_mtime_ns, before.st_ctime_ns) ==
                (after.st_size, after.st_mtime_ns, after.st_ctime_ns), name + ': changed while reading')
        require(size > 0 and size == after.st_size, name + ': empty or incomplete file')
        return {'path': name, 'size': size, 'sha256': digest.hexdigest()}, bytes(content), excerpts


def publish(directory, name, data):
    """Publish complete bytes exclusively, so no partial document looks passing."""
    temporary = '.' + name + '.tmp'
    descriptor = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600, dir_fd=directory)
    try:
        with os.fdopen(descriptor, 'wb') as stream:
            stream.write(data)
            stream.flush()
            os.fsync(stream.fileno())
        os.link(temporary, name, src_dir_fd=directory, dst_dir_fd=directory, follow_symlinks=False)
    finally:
        os.unlink(temporary, dir_fd=directory)


def assemble(directory, candidate):
    require(re.fullmatch('[0-9a-f]{40}', candidate) is not None, 'invalid final candidate')
    names = ['candidate.txt', 'command.txt', 'local-version.txt', 'local-binary.sha256',
             'local-host.txt', 'scenarios.json']
    for provider in PROVIDERS:
        names.extend(provider + suffix for suffix in ('-source.json', '-before.json', '-after.json',
                     '-invocations.json', '-remote-versions.txt', '-remote-binary.sha256', '-remote-status.txt', '.typescript'))
        names.extend(provider + '-' + scenario + '.txt' for scenario in SCENARIOS)
    manifest, texts, excerpts = [], {}, {}
    for name in names:
        row, content, selections = read_file(directory, name, name.endswith('.typescript'))
        manifest.append(row)
        if name.endswith('.typescript'):
            excerpts[name] = selections
        else:
            texts[name] = content.decode('utf-8')
    require(texts['candidate.txt'].strip() == candidate, 'candidate changed')
    require(texts['command.txt'].strip() == CHECK, 'command changed')
    require(candidate[:8] in texts['local-version.txt'], 'local version does not identify candidate')
    require(re.fullmatch('[0-9a-f]{64}', texts['local-binary.sha256'].strip()) is not None, 'invalid local binary digest')
    scenarios = json.loads(texts['scenarios.json'])
    require(set(scenarios) == set(SCENARIOS) and all(isinstance(v, str) and v.strip() for v in scenarios.values()), 'incomplete scenarios')
    sources = {p: json.loads(texts[p + '-source.json']) for p in PROVIDERS}
    private = set()
    for source in sources.values():
        for key in ('name', 'host', 'project_root'):
            require(isinstance(source.get(key), str) and source[key], 'incomplete source identity')
            private.add(source[key])
    providers = {}
    for provider in PROVIDERS:
        source = sources[provider]
        require(candidate[:8] in texts[provider + '-remote-versions.txt'], provider + ': remote version mismatch')
        require(re.fullmatch(r'[0-9a-f]{64}\s+[^\n]+', texts[provider + '-remote-binary.sha256'].strip()) is not None,
                provider + ': invalid remote binary digest')
        snapshots = []
        for phase in ('before', 'after'):
            snapshot = json.loads(texts[provider + '-' + phase + '.json'])
            require(snapshot.get('schema_version') == 1 and snapshot.get('source_id') == source['project_root']
                    and isinstance(snapshot.get('work'), list), provider + ': inconsistent snapshot')
            snapshots.append(snapshot)
        terminals = [w['terminal'] for item in snapshots[0]['work'] for w in item['workers'] if w.get('terminal')]
        matches = [t for t in terminals if t.get('provider') == provider and t.get('can_control')]
        require(matches and json.loads(texts[provider + '-invocations.json']) == matches, provider + ': inconsistent invocation identities')
        observations = {}
        for scenario in SCENARIOS:
            # The driver adds exactly one newline. Preserve every observation
            # character so unsafe trailing controls cannot disappear in strip().
            observation = texts[provider + '-' + scenario + '.txt'].removesuffix('\n')
            require(observation.startswith('pass ') and len(observation) > 10, provider + ': unfinished observation')
            require(not any(unicodedata.category(c).startswith('C') for c in observation), provider + ': unsafe observation controls')
            require(not any(value in observation for value in private), provider + ': observation contains private source identity')
            observations[scenario] = observation
        providers[provider] = {'source_identity_sha256': hashlib.sha256(encoded(source)).hexdigest(),
                               'observations': observations, 'terminal_excerpts': excerpts[provider + '.typescript']}
    manifest.sort(key=lambda row: row['path'])
    manifest_bytes = encoded(manifest)
    run_at = datetime.now(timezone.utc).isoformat().replace('+00:00', 'Z')
    summary = {'candidate': candidate, 'command': CHECK, 'run_at': run_at, 'providers': providers,
               'manifest': manifest, 'manifest_sha256': hashlib.sha256(manifest_bytes).hexdigest(),
               'review': 'Recorded operator observations, not release acceptance. Targeted Tests Review remains required. '
                         'Excerpts contain only selected interface labels, not complete frames; offsets address raw capture bytes. '
                         'Full captures remain external. Request bounded follow-up evidence when needed.'}
    document = encoded({'schema_version': 1, 'producer': 'ssh-host-journey', 'check': CHECK,
                        'working_directory': '.', 'result': 'pass', 'run_at': run_at, 'output': encoded(summary).decode()})
    require(len(document) <= MAX_DOCUMENT, 'host evidence exceeds 256 KiB; observations were not truncated')
    # Detect replacement/tampering between the initial read and publication.
    for row in manifest:
        current, _, _ = read_file(directory, row['path'], row['path'].endswith('.typescript'))
        require(current == row, row['path'] + ': evidence changed before publication')
    publish(directory, 'manifest.json', manifest_bytes)
    publish(directory, 'host-evidence.json', document)


def package(output, candidate):
    """Withhold passing artifacts on failure and preserve the external raw files."""
    directory = os.open(output, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        try:
            require(not os.path.lexists(Path(output) / 'incomplete.txt'), 'run already marked incomplete')
            assemble(directory, candidate)
        except BaseException:
            for name in ('host-evidence.json', 'result.txt'):
                try:
                    os.unlink(name, dir_fd=directory)
                except FileNotFoundError:
                    pass
            # Never follow a preexisting incomplete marker supplied as a symlink.
            try:
                publish(directory, 'incomplete.txt', b'SSH evidence packaging failed; retain raw observations and inspect the driver error.\n')
            except FileExistsError:
                pass
            raise
    finally:
        os.close(directory)
