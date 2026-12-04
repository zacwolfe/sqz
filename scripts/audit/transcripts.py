#!/usr/bin/env python3
"""Report where Claude Code transcripts spend tokens sqz could compress."""

import argparse
import hashlib
import json
import os
import re
import sys
import tempfile
import time
from collections import Counter, defaultdict
from pathlib import Path

MARKER = re.compile(
    r'§ref:|segments omitted|rows omitted|chars omitted|sqz expand'
    r'|\[template ×|\[→L|\[x\d+ frames\]|TOON:'
)
BASH_MIN_BYTES = 4000


def tokens(text):
    """Token estimate: UTF-8 bytes over four."""
    return len(text.encode()) // 4


def result_text(block):
    content = block.get('content')
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        return ''.join(
            part.get('text', '')
            for part in content
            if isinstance(part, dict) and part.get('type') == 'text'
        )
    return ''


def blocks(message):
    content = message.get('content')
    return content if isinstance(content, list) else []


def parse_transcript(path):
    """Collect tool calls, results, usage and events from one transcript."""
    tool_uses = {}
    results = []
    usage = {}
    events = Counter()
    modes = Counter()

    with open(path, encoding='utf-8', errors='replace') as handle:
        for line in handle:
            line = line.strip()
            if not line:
                continue
            try:
                record = json.loads(line)
            except json.JSONDecodeError:
                continue
            if not isinstance(record, dict):
                continue

            message = record.get('message')
            if not isinstance(message, dict):
                message = {}

            if record.get('permissionMode'):
                modes[record['permissionMode']] += 1
            if message.get('permissionMode'):
                modes[message['permissionMode']] += 1

            if record.get('type') == 'system':
                if record.get('subtype') == 'compact_boundary':
                    events['compact_boundary'] += 1
                else:
                    events['system'] += 1

            message_id = message.get('id')
            if message_id and message.get('usage'):
                usage.setdefault(message_id, message['usage'])

            for block in blocks(message):
                kind = block.get('type')
                if kind == 'tool_use':
                    tool_uses[block.get('id')] = {
                        'name': block.get('name', ''),
                        'input': block.get('input') or {},
                    }
                elif kind == 'tool_result':
                    results.append({
                        'use_id': block.get('tool_use_id'),
                        'text': result_text(block),
                        'is_error': bool(block.get('is_error')),
                        'transcript': str(path),
                    })
                if block.get('permissionMode'):
                    modes[block['permissionMode']] += 1

    return {
        'tool_uses': tool_uses,
        'results': results,
        'usage': usage,
        'events': events,
        'modes': modes,
    }


def merge(parsed):
    merged = {
        'tool_uses': {},
        'results': [],
        'usage': {},
        'events': Counter(),
        'modes': Counter(),
    }
    for item in parsed:
        merged['tool_uses'].update(item['tool_uses'])
        merged['results'].extend(item['results'])
        merged['usage'].update(item['usage'])
        merged['events'].update(item['events'])
        merged['modes'].update(item['modes'])
    return merged


def resolved(merged):
    """Pair every result with the tool call that produced it."""
    for result in merged['results']:
        call = merged['tool_uses'].get(result['use_id'])
        if call is None:
            continue
        yield call, result


def tool_label(name):
    parts = name.split('__')
    if name.startswith('mcp__') and len(parts) >= 3:
        return '__'.join(parts[:2])
    return name


def command_shape(command):
    if '|' in command:
        return 'pipeline'
    if any(separator in command for separator in ('&&', ';', '\n')):
        return 'list'
    return 'simple'


def read_path(call):
    inputs = call['input']
    return inputs.get('file_path') or inputs.get('path')


def is_read(call):
    name = call['name']
    return name == 'Read' or name.endswith('__read')


def tool_rows(merged):
    rows = defaultdict(lambda: {'calls': 0, 'tokens': 0})
    for call, result in resolved(merged):
        row = rows[tool_label(call['name'])]
        row['calls'] += 1
        row['tokens'] += tokens(result['text'])
    return rows


def repeat_rows(merged):
    """Count read repeats within one transcript and cross-transcript copies."""
    # Track for each transcript: set of paths already read
    transcript_paths = defaultdict(set)
    # Track for each (transcript, path): set of body digests already read
    transcript_path_digests = defaultdict(set)
    # Track for each digest: set of transcripts that have read it
    digest_transcripts = defaultdict(set)

    rows = {
        'calls': 0, 'tokens': 0, 'errors': 0, 'ok': 0,
        'identical_calls': 0, 'identical_tokens': 0,
        'cross_calls': 0, 'cross_tokens': 0,
    }

    for call, result in resolved(merged):
        if not is_read(call):
            continue
        path = read_path(call)
        if not path:
            continue
        digest = hashlib.sha256(result['text'].encode()).hexdigest()
        transcript = result['transcript']

        # Check if this path has been read in this transcript before (repeated)
        repeated = path in transcript_paths[transcript]

        # Check if same digest was already read at this (transcript, path) combination (identical)
        identical = repeated and digest in transcript_path_digests[(transcript, path)]

        # Check if digest has been read by a different transcript (cross)
        cross = not repeated and digest in digest_transcripts and \
              digest_transcripts[digest] - {transcript}

        # Update indexes
        transcript_paths[transcript].add(path)
        transcript_path_digests[(transcript, path)].add(digest)
        digest_transcripts[digest].add(transcript)

        cost = tokens(result['text'])

        # Handle accounting based on classification
        if repeated:
            rows['calls'] += 1
            rows['tokens'] += cost
            rows['errors' if result['is_error'] else 'ok'] += 1
            if identical:
                rows['identical_calls'] += 1
                rows['identical_tokens'] += cost
        elif cross:
            rows['cross_calls'] += 1
            rows['cross_tokens'] += cost
    return rows


def extension_rows(merged):
    rows = defaultdict(lambda: {'calls': 0, 'tokens': 0})
    for call, result in resolved(merged):
        if not is_read(call):
            continue
        path = read_path(call)
        if not path:
            continue
        extension = os.path.splitext(path)[1].lower() or '(none)'
        rows[extension]['calls'] += 1
        rows[extension]['tokens'] += tokens(result['text'])
    return rows


def bash_rows(merged):
    rows = defaultdict(lambda: {'calls': 0, 'tokens': 0})
    for call, result in resolved(merged):
        if call['name'] != 'Bash':
            continue
        text = result['text']
        if len(text.encode()) < BASH_MIN_BYTES:
            continue
        key = (
            command_shape(str(call['input'].get('command', ''))),
            bool(MARKER.search(text)),
            result['is_error'],
        )
        rows[key]['calls'] += 1
        rows[key]['tokens'] += tokens(text)
    return rows


def usage_rows(merged):
    totals = Counter()
    keys = (
        'input_tokens',
        'cache_creation_input_tokens',
        'cache_read_input_tokens',
        'output_tokens',
    )
    for usage in merged['usage'].values():
        for key in keys:
            totals[key] += usage.get(key, 0) or 0
    cached = (
        totals['cache_creation_input_tokens']
        + totals['cache_read_input_tokens']
    )
    share = totals['cache_read_input_tokens'] / cached * 100 if cached else 0.0
    return totals, share


def share(value, total):
    return value / total * 100 if total else 0.0


def print_report(merged):
    print('token estimates are UTF-8 bytes divided by four')
    print()
    tool = tool_rows(merged)
    if tool:
        total = sum(row['tokens'] for row in tool.values())
        print('Table 1: tool-result tokens per tool')
        print(f"{'tool':24}{'calls':>7}{'tokens':>10}{'share':>8}")
        for name, row in sorted(tool.items(), key=lambda i: -i[1]['tokens']):
            print(f"{name:24}{row['calls']:>7d}{row['tokens']:>10d}"
                  f"{share(row['tokens'], total):>7.1f}%")
        print()

    repeats = repeat_rows(merged)
    if repeats['calls'] or repeats['identical_calls'] or repeats['cross_calls']:
        print('Table 2: read repeats (same path, same or different text, within one transcript and cross-transcript copies)')
        print(f"calls {repeats['calls']}  tokens {repeats['tokens']}"
              f"  errors {repeats['errors']}  ok {repeats['ok']}")
        print(f"identical reads with same path and text: calls {repeats['identical_calls']}"
              f"  tokens {repeats['identical_tokens']}")
        if repeats['cross_calls']:
            print(f"cross-transcript copies: calls {repeats['cross_calls']}"
                  f"  tokens {repeats['cross_tokens']}")
        print()

    extensions = extension_rows(merged)
    if extensions:
        total = sum(row['tokens'] for row in extensions.values())
        print('Table 3: read-result tokens per extension')
        print(f"{'extension':14}{'calls':>7}{'tokens':>10}{'share':>8}")
        for extension, row in sorted(extensions.items(),
                                     key=lambda i: -i[1]['tokens']):
            print(f"{extension:14}{row['calls']:>7d}{row['tokens']:>10d}"
                  f"{share(row['tokens'], total):>7.1f}%")
        print()

    bash = bash_rows(merged)
    if bash:
        print('Table 4: bash results of 4000 bytes or more')
        print(f"{'shape':10}{'marker':>8}{'error':>7}{'calls':>7}{'tokens':>10}")
        for key, row in sorted(bash.items()):
            shape, marker, is_error = key
            print(f"{shape:10}{str(marker):>8}{str(is_error):>7}"
                  f"{row['calls']:>7d}{row['tokens']:>10d}")
        print()

    totals, cached = usage_rows(merged)
    if merged['usage']:
        print('Table 5: usage (one entry per message id)')
        for key in (
            'input_tokens',
            'cache_creation_input_tokens',
            'cache_read_input_tokens',
            'output_tokens',
        ):
            print(f"{key:30}{totals[key]:>12d}")
        print(f"{'cache_read_share':30}{cached:>11.1f}%")
        print()

    events = merged['events']
    if events:
        print('Table 6: events')
        print(f"{'system':22}{events.get('system', 0):>8d}")
        print(f"{'compact_boundary':22}"
              f"{events.get('compact_boundary', 0):>8d}")
        print()

    if merged['modes']:
        print('Table 7: permissionMode counts')
        for mode, count in sorted(merged['modes'].items()):
            print(f"{mode:22}{count:>8d}")
        print()


def self_test():
    """Build a transcript with known numbers and check every section."""
    checks = []
    body = 'x' * 800
    bash_text = '§ref:abc\n' + 'y' * 5200
    lines = [
        {'type': 'assistant', 'permissionMode': 'read-only', 'message': {
            'id': 'm1',
            'usage': {
                'input_tokens': 100,
                'cache_creation_input_tokens': 50,
                'cache_read_input_tokens': 25,
                'output_tokens': 10,
            },
            'content': [{
                'type': 'tool_use',
                'id': 'u1',
                'name': 'Read',
                'input': {'file_path': '/tmp/one.rs'},
            }],
        }},
        {'type': 'user', 'message': {'content': [{
            'type': 'tool_result',
            'tool_use_id': 'u1',
            'content': body,
            'is_error': False,
        }]}},
        {'type': 'assistant', 'message': {
            'id': 'm1',
            'usage': {'input_tokens': 999},
            'content': [{
                'type': 'tool_use',
                'id': 'u2',
                'name': 'Read',
                'input': {'path': '/tmp/one.rs'},
            }],
        }},
        {'type': 'user', 'message': {'content': [{
            'type': 'tool_result',
            'tool_use_id': 'u2',
            'content': [{'type': 'text', 'text': body}],
            'is_error': False,
        }]}},
        {'type': 'assistant', 'message': {
            'id': 'm2',
            'content': [{
                'type': 'tool_use',
                'id': 'u3',
                'name': 'Bash',
                'input': {'command': 'rg foo | head'},
            }],
        }},
        {'type': 'user', 'message': {'content': [{
            'type': 'tool_result',
            'tool_use_id': 'u3',
            'content': bash_text,
            'is_error': False,
        }]}},
        {'type': 'system', 'subtype': 'compact_boundary'},
        {'type': 'system', 'subtype': 'turn_duration'},
    ]

    with tempfile.TemporaryDirectory() as directory:
        path = Path(directory) / 'session.jsonl'
        path.write_text(
            '\n'.join(json.dumps(line) for line in lines) + '\n',
            encoding='utf-8',
        )
        merged = merge([parse_transcript(path)])
        other = Path(directory) / 'other.jsonl'
        other.write_text(
            json.dumps(lines[0]) + '\n' + json.dumps(lines[1]) + '\n',
            encoding='utf-8',
        )
        cross = merge([parse_transcript(path), parse_transcript(other)])

    body_tokens = tokens(body)
    bash_tokens = tokens(bash_text)

    def check(label, actual, expected):
        assert actual == expected, f'{label}: {actual!r} != {expected!r}'
        checks.append(label)

    tool = tool_rows(merged)
    check('read results pair with their calls', tool['Read']['calls'], 2)
    check('read tokens', tool['Read']['tokens'], 2 * body_tokens)
    check('bash tokens', tool['Bash']['tokens'], bash_tokens)

    repeats = repeat_rows(merged)
    check('repeat calls', repeats['calls'], 1)
    check('repeat tokens', repeats['tokens'], body_tokens)
    check('repeat errors', repeats['errors'], 0)
    check('identity is counted inside one transcript', repeats['identical_calls'], 1)

    extensions = extension_rows(merged)
    check('extension calls', extensions['.rs']['calls'], 2)
    check('extension tokens', extensions['.rs']['tokens'], 2 * body_tokens)

    cross_repeats = repeat_rows(cross)
    check('repeats stay inside one transcript', cross_repeats['calls'], 1)
    check('repeat tokens stay inside one transcript', cross_repeats['tokens'], body_tokens)
    check('identical repeats stay inside one transcript', cross_repeats['identical_calls'], 1)
    check('cross-transcript identical tokens', cross_repeats['identical_tokens'], body_tokens)
    check('cross-transcript cross tokens', cross_repeats['cross_tokens'], body_tokens)

    bash = bash_rows(merged)
    check('bash rows', list(bash), [('pipeline', True, False)])
    check('bash calls', bash[('pipeline', True, False)]['calls'], 1)

    totals, cached = usage_rows(merged)
    check('usage deduplicated per message id', totals['input_tokens'], 100)
    check('cache creation', totals['cache_creation_input_tokens'], 50)
    check('cache read share', round(cached, 1), 33.3)

    check('system events', merged['events']['system'], 1)
    check('compact boundaries', merged['events']['compact_boundary'], 1)
    check('permission modes', merged['modes']['read-only'], 1)

    body1 = 'A' * 800  # long string with more than 100 chars
    body2 = 'B' * 800  # different content

    s1_lines = [
        {'type': 'assistant', 'message': {
            'id': 'm1',
            'content': [{
                'type': 'tool_use',
                'id': 'c1',
                'name': 'Read',
                'input': {'path': '/tmp/a.rs'},
            }],
        }},
        {'type': 'user', 'message': {'content': [{
            'type': 'tool_result',
            'tool_use_id': 'c1',
            'content': body1,
            'is_error': False,
        }]}},
        {'type': 'assistant', 'message': {
            'id': 'm2',
            'content': [{
                'type': 'tool_use',
                'id': 'c2',
                'name': 'Read',
                'input': {'path': '/tmp/a.rs'},
            }],
        }},
        {'type': 'user', 'message': {'content': [{
            'type': 'tool_result',
            'tool_use_id': 'c2',
            'content': body2,  # different content
            'is_error': False,
        }]}},
    ]

    s2_lines = [
        {'type': 'assistant', 'message': {
            'id': 'm3',
            'content': [{
                'type': 'tool_use',
                'id': 'c3',
                'name': 'Read',
                'input': {'path': '/tmp/b.rs'},
            }],
        }},
        {'type': 'user', 'message': {'content': [{
            'type': 'tool_result',
            'tool_use_id': 'c3',
            'content': body1,  # same as first s1 read
            'is_error': False,
        }]}},
    ]

    with tempfile.TemporaryDirectory() as directory:
        s1_path = Path(directory) / 's1.jsonl'
        s1_path.write_text(
            '\n'.join(json.dumps(line) for line in s1_lines) + '\n',
            encoding='utf-8',
        )
        s2_path = Path(directory) / 's2.jsonl'
        s2_path.write_text(
            '\n'.join(json.dumps(line) for line in s2_lines) + '\n',
            encoding='utf-8',
        )
        merged3 = merge([parse_transcript(s1_path), parse_transcript(s2_path)])

    repeats3 = repeat_rows(merged3)
    check('repeat is only counted inside transcript that repeated it', repeats3['calls'], 1)
    check('repeat tokens are charged per transcript', repeats3['tokens'], tokens(body2))
    check('repeat with different text is not an identical repeat', repeats3['identical_calls'], 0)
    check('copy is charged as a cross-transcript copy', repeats3['cross_calls'], 1)
    check('cross-token charging uses copied body length', repeats3['cross_tokens'], tokens(body1))

    bodyB = 'B' * 800
    bodyA = 'A' * 1200

    # Transcript X reads /tmp/a.rs with bodyB
    x_lines = [
        {'type': 'assistant', 'message': {
            'id': 'm1',
            'content': [{
                'type': 'tool_use',
                'id': 'u1',
                'name': 'Read',
                'input': {'path': '/tmp/a.rs'},
            }],
        }},
        {'type': 'user', 'message': {'content': [{
            'type': 'tool_result',
            'tool_use_id': 'u1',
            'content': bodyB,
            'is_error': False,
        }]}}
    ]

    # Transcript Y reads /tmp/a.rs with bodyA and then bodyB
    y_lines = [
        {'type': 'assistant', 'message': {
            'id': 'm2',
            'content': [{
                'type': 'tool_use',
                'id': 'u2',
                'name': 'Read',
                'input': {'path': '/tmp/a.rs'},
            }],
        }},
        {'type': 'user', 'message': {'content': [{
            'type': 'tool_result',
            'tool_use_id': 'u2',
            'content': bodyA,
            'is_error': False,
        }]}},
    {'type': 'assistant', 'message': {
            'id': 'm3',
            'content': [{
                'type': 'tool_use',
                'id': 'u3',
                'name': 'Read',
                'input': {'path': '/tmp/a.rs'},
            }],
        }},
        {'type': 'user', 'message': {'content': [{
            'type': 'tool_result',
            'tool_use_id': 'u3',
            'content': bodyB,
            'is_error': False,
        }]}}
    ]

    with tempfile.TemporaryDirectory() as directory:
        x_path = Path(directory) / 'x.jsonl'
        x_path.write_text(
            '\n'.join(json.dumps(line) for line in x_lines) + '\n',
            encoding='utf-8',
        )
        y_path = Path(directory) / 'y.jsonl'
        y_path.write_text(
            '\n'.join(json.dumps(line) for line in y_lines) + '\n',
            encoding='utf-8',
        )
        merged4 = merge([parse_transcript(x_path), parse_transcript(y_path)])

    repeats4 = repeat_rows(merged4)
    check('repeat calls is 1', repeats4['calls'], 1)
    check('repeat tokens equal the token count of bodyB exactly once', repeats4['tokens'], tokens(bodyB))
    check('identical repeat calls is 0, because Y\'s earlier read of that path returned bodyA', repeats4['identical_calls'], 0)
    check('cross-transcript copy calls is 0', repeats4['cross_calls'], 0)
    check('cross-transcript copy tokens is 0', repeats4['cross_tokens'], 0)

    # Transcript Z reads /tmp/abc.rs with bodyA, then bodyB, then bodyA again
    z_lines = [
        {'type': 'assistant', 'message': {
            'id': 'm1',
            'content': [{
                'type': 'tool_use',
                'id': 'z1',
                'name': 'Read',
                'input': {'path': '/tmp/abc.rs'},
            }],
        }},
        {'type': 'user', 'message': {'content': [{
            'type': 'tool_result',
            'tool_use_id': 'z1',
            'content': bodyA,
            'is_error': False,
        }]}}
    ]
    z_lines += [
        {'type': 'assistant', 'message': {
            'id': 'm2',
            'content': [{
                'type': 'tool_use',
                'id': 'z2',
                'name': 'Read',
                'input': {'path': '/tmp/abc.rs'},
            }],
        }},
        {'type': 'user', 'message': {'content': [{
            'type': 'tool_result',
            'tool_use_id': 'z2',
            'content': bodyB,
            'is_error': False,
        }]}}
    ]
    z_lines += [
        {'type': 'assistant', 'message': {
            'id': 'm3',
            'content': [{
                'type': 'tool_use',
                'id': 'z3',
                'name': 'Read',
                'input': {'path': '/tmp/abc.rs'},
            }],
        }},
        {'type': 'user', 'message': {'content': [{
            'type': 'tool_result',
            'tool_use_id': 'z3',
            'content': bodyA,
            'is_error': False,
        }]}}
    ]

    with tempfile.TemporaryDirectory() as directory:
        z_path = Path(directory) / 'z.jsonl'
        z_path.write_text(
            '\n'.join(json.dumps(line) for line in z_lines) + '\n',
            encoding='utf-8',
        )
        merged5 = merge([parse_transcript(z_path)])

    repeats5 = repeat_rows(merged5)
    check('an intervening different read does not end the repeat run', repeats5['calls'], 2)
    check('a byte-for-byte repeat of an earlier read in the same transcript is identical', repeats5['identical_calls'], 1)

    print(f'self-test ok: {len(checks)} checks')


def transcript_paths(root, days):
    cutoff = time.time() - days * 86400
    paths = []
    for path in sorted(root.rglob('*.jsonl')):
        try:
            if path.stat().st_mtime >= cutoff:
                paths.append(path)
        except OSError:
            continue
    return paths


def main(argv=None):
    parser = argparse.ArgumentParser(
        description='Report token spend in Claude Code transcripts.')
    parser.add_argument('--dir', default='~/.claude/projects',
                        help='directory to scan for .jsonl transcripts')
    parser.add_argument('--days', type=int, default=30,
                        help='only files modified in the last N days')
    parser.add_argument('--self-test', action='store_true',
                        help='assert against a synthetic transcript')
    args = parser.parse_args(argv)

    if args.self_test:
        self_test()
        return 0

    root = Path(os.path.expanduser(args.dir))
    paths = transcript_paths(root, args.days) if root.is_dir() else []
    if not paths:
        print('No transcripts found.')
        return 0

    print(f'{len(paths)} transcripts under {root}')
    print()
    print_report(merge(parse_transcript(path) for path in paths))
    return 0


if __name__ == '__main__':
    sys.exit(main())
