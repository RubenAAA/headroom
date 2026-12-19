"""Assemble the soak proxy's flags, one per line.

merge_flags.py BASE [FLAG [VALUE]]...   BASE's flags, minus any named again, then the
                                        given ones; a later flag replaces an earlier one.
merge_flags.py --drop BASE              BASE minus model routes, auth, listen/upstream
                                        and local sidecars, which a soak must not use.
"""
import sys

DROP = {'--extra-model-route', '--codex-auth-file', '--listen', '--upstream', '--local-upstream',
        '--local-model', '--sidecar-model', '--ctx-refresh-observe-token', '--zen-reasoning-replay'}


def groups(tokens):
    out = []
    for t in tokens:
        if t.startswith('--') or not out:
            out.append([t])
        else:
            out[-1].append(t)
    return out


def name(group):
    return group[0].split('=')[0]


if sys.argv[1] == '--drop':
    base = groups(open(sys.argv[2]).read().split('\n')[:-1])
    print('\n'.join(t for g in base if name(g) not in DROP for t in g))
    sys.exit()

base = groups(open(sys.argv[1]).read().split('\n')[:-1])
last = {}
for g in groups(sys.argv[2:]):
    last[name(g)] = g
kept = [t for g in base if name(g) not in last for t in g]
print('\n'.join(kept + [t for g in last.values() for t in g]))
