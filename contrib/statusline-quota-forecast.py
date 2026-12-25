#!/usr/bin/env python3
"""Render subscription quota forecasts from live gauges and meter history."""

from __future__ import annotations

import datetime as dt
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import statistics
import sys
import time
from collections import defaultdict


WINDOW_SECONDS = {"5h": 5 * 60 * 60, "7d": 7 * 24 * 60 * 60}
METRIC_RE = re.compile(
    r'proxy_ratelimit_unified_(utilization|reset_seconds)\{window="([^"]+)"\}\s+(\S+)'
)
HISTORY_DAYS = 28
STATE_VERSION = 1
RED = "\x1b[31m"
RESET = "\x1b[0m"


def percent(value: float) -> str:
    rendered = f"{value:.0f}%"
    return f"{RED}{rendered}{RESET}" if value > 100 else rendered


def parse_metrics(lines: list[str]) -> dict[str, dict[str, float]]:
    windows: dict[str, dict[str, float]] = defaultdict(dict)
    for line in lines:
        match = METRIC_RE.match(line)
        if match:
            field, window, value = match.groups()
            windows[window][field] = float(value)
    return windows


def history_state_path(log_path: str) -> Path:
    """One state file per log: two proxies sharing one rescan their logs on every switch."""
    state_home = Path(os.environ.get("XDG_STATE_HOME") or "~/.local/state").expanduser()
    digest = hashlib.sha256(os.fsencode(log_path)).hexdigest()[:12]
    return state_home / "headroom" / f"quota-forecast-history-{digest}.json"


def read_logged_samples(path: str) -> tuple[list[dict], dict[int, list[tuple[dt.datetime, float]]]]:
    """Incrementally cache the sparse meter events from the append-only proxy log."""
    lock_fd = None
    try:
        log_path = os.path.realpath(path)
        state_path = history_state_path(log_path)
        state_path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
        lock_fd = os.open(str(state_path) + ".lock", os.O_CREAT | os.O_RDWR, 0o600)
        os.fchmod(lock_fd, 0o600)
    except OSError:
        if lock_fd is not None:
            os.close(lock_fd)
        return [], {}

    fcntl.flock(lock_fd, fcntl.LOCK_EX)
    try:
        try:
            with open(state_path, encoding="utf-8") as state_file:
                state = json.load(state_file)
        except (OSError, ValueError):
            state = {}
        if not isinstance(state, dict):
            state = {}

        try:
            log_file = open(log_path, "rb")
        except OSError:
            return [], {}

        with log_file:
            log_stat = os.fstat(log_file.fileno())
            same_log = (
                state.get("version") == STATE_VERSION
                and state.get("log_path") == log_path
                and state.get("device") == log_stat.st_dev
                and state.get("inode") == log_stat.st_ino
                and isinstance(state.get("offset"), int)
                and 0 <= state["offset"] <= log_stat.st_size
                and isinstance(state.get("samples"), list)
            )
            samples = state["samples"] if same_log else []
            offset = state["offset"] if same_log else 0
            changed = not same_log
            log_file.seek(offset)

            while offset < log_stat.st_size:
                line = log_file.readline(log_stat.st_size - offset)
                if not line or not line.endswith(b"\n"):
                    break
                next_offset = offset + len(line)
                if b"unified_utilization_sample" in line:
                    try:
                        record = json.loads(line)
                        fields = record.get("fields", {})
                        window = fields.get("window")
                        if (
                            fields.get("event") == "unified_utilization_sample"
                            and window in ("5h", "7d")
                            and fields.get("utilization") is not None
                        ):
                            samples.append(
                                {
                                    "timestamp": record["timestamp"],
                                    "request_id": fields.get("request_id") or "",
                                    "window": window,
                                    "utilization": float(fields["utilization"]),
                                    "reset_unix": int(fields.get("reset_unix") or 0),
                                }
                            )
                    except (KeyError, TypeError, ValueError):
                        pass
                offset = next_offset

        cutoff = time.time() - HISTORY_DAYS * 24 * 3600
        retained = []
        for sample in samples:
            try:
                observed = dt.datetime.fromisoformat(
                    sample["timestamp"].replace("Z", "+00:00")
                ).timestamp()
            except (KeyError, TypeError, ValueError):
                changed = True
                continue
            if observed >= cutoff:
                retained.append(sample)
        if len(retained) != len(samples):
            changed = True
        if len(retained) > 5000:
            changed = True
        samples = retained[-5000:]

        if changed or offset != state.get("offset"):
            next_state = {
                "version": STATE_VERSION,
                "log_path": log_path,
                "device": log_stat.st_dev,
                "inode": log_stat.st_ino,
                "offset": offset,
                "samples": samples,
            }
            temporary = state_path.with_name(f"{state_path.name}.{os.getpid()}.tmp")
            fd = os.open(str(temporary), os.O_CREAT | os.O_WRONLY | os.O_TRUNC, 0o600)
            with os.fdopen(fd, "w", encoding="utf-8") as state_file:
                json.dump(next_state, state_file, separators=(",", ":"))
                state_file.flush()
                os.fsync(state_file.fileno())
            os.replace(temporary, state_path)

    except OSError:
        return [], {}
    finally:
        fcntl.flock(lock_fd, fcntl.LOCK_UN)
        os.close(lock_fd)

    events_by_request: dict[str, dict] = {}
    seven_day_samples: list[tuple[dt.datetime, float, int]] = []
    for index, sample in enumerate(samples):
        try:
            observed = dt.datetime.fromisoformat(
                sample["timestamp"].replace("Z", "+00:00")
            ).astimezone()
            window = sample["window"]
            utilization = float(sample["utilization"])
            reset = int(sample.get("reset_unix") or 0)
        except (KeyError, TypeError, ValueError):
            continue

        request_id = sample.get("request_id") or f"{observed.isoformat()}:{index}"
        request = events_by_request.setdefault(
            request_id, {"observed": observed, "updates": {}}
        )
        request["observed"] = min(request["observed"], observed)
        request["updates"][window] = (utilization, reset)
        if window == "7d" and reset:
            seven_day_samples.append((observed, utilization, reset))

    state: dict[str, tuple[float, int]] = {}
    paired = []
    for request in sorted(events_by_request.values(), key=lambda item: item["observed"]):
        state.update(request["updates"])
        if "5h" in state and "7d" in state:
            paired.append(
                {
                    "observed": request["observed"],
                    "u5": state["5h"][0],
                    "r5": state["5h"][1],
                    "u7": state["7d"][0],
                    "r7": state["7d"][1],
                }
            )

    by_reset: dict[int, list[tuple[dt.datetime, float]]] = defaultdict(list)
    for observed, utilization, reset in seven_day_samples:
        by_reset[reset].append((observed, utilization))
    for samples in by_reset.values():
        samples.sort(key=lambda item: item[0])
    return paired, by_reset


def quota_ratio_samples(paired: list[dict]) -> list[float]:
    """Learn weekly-percent points per 5h-percent point from closed 5h spans."""
    groups: dict[tuple[int, int], list[dict]] = defaultdict(list)
    for row in paired:
        if row["r5"] and row["r7"]:
            groups[(row["r5"], row["r7"])].append(row)

    ratios = []
    for rows in groups.values():
        rows.sort(key=lambda row: row["observed"])
        if len(rows) < 2:
            continue
        consumed_5h = rows[-1]["u5"] - rows[0]["u5"]
        consumed_7d = rows[-1]["u7"] - rows[0]["u7"]
        if consumed_5h >= 0.05 and consumed_7d >= 0:
            ratios.append(consumed_7d / consumed_5h)
    return ratios


def value_at(samples: list[tuple[dt.datetime, float]], moment: dt.datetime) -> float | None:
    before = None
    after = None
    for sample in samples:
        if sample[0] <= moment:
            before = sample
        if sample[0] >= moment:
            after = sample
            break
    if before is None or after is None:
        return None
    if before[0] == after[0]:
        return before[1]
    interval = (after[0] - before[0]).total_seconds()
    if interval <= 0:
        return before[1]
    fraction = (moment - before[0]).total_seconds() / interval
    return before[1] + (after[1] - before[1]) * fraction


def typical_daily_deltas(
    history_by_reset: dict[int, list[tuple[dt.datetime, float]]],
    now: dt.datetime,
    reset: int,
) -> list[float]:
    reset_local = dt.datetime.fromtimestamp(reset).astimezone()
    horizon = reset_local.replace(tzinfo=None) - now.replace(tzinfo=None)
    if horizon.total_seconds() <= 0 or horizon.total_seconds() > 24 * 3600:
        return []

    current_is_weekday = now.weekday() < 5
    deltas = []
    for days_ago in range(1, HISTORY_DAYS + 1):
        day = now.date() - dt.timedelta(days=days_ago)
        if (day.weekday() < 5) != current_is_weekday:
            continue
        start_naive = dt.datetime.combine(day, now.timetz().replace(tzinfo=None))
        end_naive = start_naive + horizon
        start = start_naive.astimezone()
        end = end_naive.astimezone()
        if end > now or end <= start:
            continue
        for period_reset, samples in history_by_reset.items():
            period_start = period_reset - WINDOW_SECONDS["7d"]
            if start.timestamp() < period_start or end.timestamp() > period_reset:
                continue
            start_value = value_at(samples, start)
            end_value = value_at(samples, end)
            if start_value is not None and end_value is not None:
                deltas.append(max(0.0, end_value - start_value) * 100)
                break
    return deltas


def render(windows: dict[str, dict[str, float]], log_path: str) -> str:
    if not any(name in windows for name in ("5h", "7d")):
        return ""
    now_epoch = time.time()
    now = dt.datetime.fromtimestamp(now_epoch).astimezone()
    seven_day = windows.get("7d", {})
    util7 = seven_day.get("utilization")
    reset7 = seven_day.get("reset_seconds")
    if util7 is not None and reset7:
        paired, history_by_reset = read_logged_samples(log_path)
    else:
        paired, history_by_reset = [], {}
    ratio_samples = quota_ratio_samples(paired)
    output = []

    current_5h_pace = None
    five_hour = windows.get("5h", {})
    util5 = five_hour.get("utilization")
    reset5 = five_hour.get("reset_seconds")
    if util5 is not None and reset5:
        elapsed5 = WINDOW_SECONDS["5h"] - (reset5 - now_epoch)
        text = f"5h {util5 * 100:.0f}%"
        if 0.15 * WINDOW_SECONDS["5h"] <= elapsed5 <= WINDOW_SECONDS["5h"]:
            current_5h_pace = util5 * 100 / (elapsed5 / 3600)
            output.append(f"{text}→{percent(util5 * 100 / (elapsed5 / WINDOW_SECONDS['5h']))}")
        else:
            output.append(text)

    if util7 is not None and reset7:
        text = f"7d {util7 * 100:.0f}%"
        remaining = reset7 - now_epoch
        if 0 < remaining <= 24 * 3600:
            history = typical_daily_deltas(history_by_reset, now, int(reset7))
            if len(history) >= 3:
                projected_deltas = list(history)
            if (
                len(history) >= 3
                and current_5h_pace is not None
                and len(ratio_samples) >= 5
            ):
                ratio = statistics.median(ratio_samples)
                projected_deltas.append(
                    current_5h_pace * (remaining / 3600) * ratio
                )

            if len(history) >= 3:
                forecast = util7 * 100 + statistics.median(projected_deltas)
                output.append(f"{text}→{percent(forecast)}")
            else:
                output.append(text)
        else:
            output.append(text)

    return " · ".join(output)


if __name__ == "__main__":
    log_path = sys.argv[1] if len(sys.argv) > 1 else os.path.expanduser("~/headroom-proxy.log")
    print(render(parse_metrics(sys.stdin), log_path))
