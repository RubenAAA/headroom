"""Drive a proxy with real-shaped multi-turn sessions built from replay snapshots.

usage: drive.py PORT SNAPSHOT_DIR SESSIONS TURNS [ABORT_EVERY] [SEED]
"""
import json, os, sys, random, socket, http.client
from concurrent.futures import ThreadPoolExecutor

port, snapdir, nsess, nturns = int(sys.argv[1]), sys.argv[2], int(sys.argv[3]), int(sys.argv[4])
abort_every = int(sys.argv[5]) if len(sys.argv) > 5 else 0
seed = sys.argv[6] if len(sys.argv) > 6 else "s"
files = sorted(os.path.join(snapdir, f) for f in os.listdir(snapdir) if f.endswith(".json"))

def user_cuts(msgs):
    return [i + 1 for i, m in enumerate(msgs) if m.get("role") == "user" and i > 0]

def send(sid, msgs, abort):
    body = json.dumps({"model": "claude-opus-5-5", "max_tokens": 64, "stream": True,
                       "system": [{"type": "text", "text": "You are a soak test."}],
                       "messages": msgs}).encode()
    c = http.client.HTTPConnection("127.0.0.1", port, timeout=60)
    try:
        c.putrequest("POST", "/v1/messages")
        for k, v in {"content-type": "application/json", "x-headroom-session-id": sid,
                     "anthropic-version": "2023-06-01", "x-api-key": "soak-fake",
                     "content-length": str(len(body))}.items():
            c.putheader(k, v)
        c.endheaders()
        c.send(body)
        if abort:
            c.sock.shutdown(socket.SHUT_RDWR); return "abort"
        r = c.getresponse(); r.read(); return r.status
    except Exception as e:
        return type(e).__name__
    finally:
        c.close()

def session(i):
    f = files[i % len(files)]
    try:
        msgs = json.load(open(f))["originals"]
    except Exception:
        return []
    cuts = user_cuts(msgs)
    if not cuts:
        return []
    cuts = cuts[-nturns:]
    sid = f"soak-{seed}-{i}"
    out = []
    for t, k in enumerate(cuts):
        abort = abort_every and (i * nturns + t) % abort_every == 0
        out.append(send(sid, msgs[:k], abort))
    return out

with ThreadPoolExecutor(8) as ex:
    res = [r for rs in ex.map(session, range(nsess)) for r in rs]
from collections import Counter
print(json.dumps(Counter(map(str, res))))
