#!/usr/bin/env python3
"""Offline warmed real-plugin reload benchmark for a genuine managed SDK layer.

Usage, INSIDE a non-networked filesystem sandbox with the original pinned
pgm_plugins corpus and the complete managed version directory mounted read-only:

  RUSTMAID_OFFLINE_SANDBOX=1 python3 managed-sdk-reload.py CORPUS \
      /.../.rustmaid-updates/versions/COMMIT/bin/pagermaid-legacy-host

Optionally pass --app /absolute/path/rustmaid for a different compatible
replay client; otherwise use the worker's managed sibling app. Source bytes
and release layout are checked. No executable is copied, unwrapped or invoked
outside that layout, and normal host SDK verification remains in force.

The marker above is a required caller attestation, not a sandbox implementation:
use an OCI Linux container with no network and read-only mounts for SDK and
sources (writable TMPDIR only), or an equivalent network-denied environment.
No actual account, credentials or Telegram responses are used.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import selectors
import statistics
import subprocess
import tempfile
import time

CORPUS_SHA256 = "f796e21aa06c6e61a8cb739324f6b0057f383050842c3249caf5df7613ca3915"
RAW_ERROR = "offline: no Telegram RPC available"
PROGRESS = "Reloading plugins…"


def sha(path):
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def verified_corpus(root):
    sources = {}
    h = hashlib.sha256()
    for path in sorted(root.glob("*/main.py")):
        assert path.is_file() and not path.is_symlink(), path
        name = path.parent.name
        assert re.fullmatch(r"[a-z0-9_]+", name), name
        value = path.read_bytes()
        h.update(name.encode("utf-8") + b"\0" + hashlib.sha256(value).digest())
        sources[name] = value
    assert len(sources) == 28 and h.hexdigest() == CORPUS_SHA256, (
        "use the exact pinned 28 archived main.py sources", len(sources), h.hexdigest())
    return sources


def managed_worker(path):
    path = path.resolve(strict=True)
    commit = path.parent.parent.name
    assert path.is_file() and os.access(path, os.X_OK), path
    assert (path.name == "pagermaid-legacy-host" and path.parent.name == "bin"
            and re.fullmatch(r"[0-9a-f]{40}", commit)
            and path.parent.parent.parent.name == "versions"
            and path.parent.parent.parent.parent.name == ".rustmaid-updates"), (
                "worker must be the real executable within a managed version directory", path)
    return path


def assert_health(text, expected_names):
    # English is deliberately set for stable parser/benchmark outputs.
    lines = dict(line.split(": ", 1) for line in text.splitlines() if ": " in line)
    found = set(lines.get("running", "").split(", "))
    assert found == expected_names, ("expected precisely the 28 active plugins", text)
    assert lines.get("disabled") == "Plugins that are not disabled", text
    assert lines.get("failed to load") == "No failed plugins loaded", text


class MemorySampler:
    """Optional Linux process-tree sampling; no process env/input is inspected."""
    def __init__(self, host):
        self.host = host
        self.peak_worker_count = 0
        self.peak_worker_sum = {"Pss": 0, "Rss": 0}
        self.peak_app_and_worker_sum = {"Pss": 0, "Rss": 0}
        self.worker_peaks = {}
        self.status_samples = {}
        self.worker_identification = set()
        self.inaccessible_worker_memory = set()
        self.host_stat = host.stat()

    @staticmethod
    def children(pid):
        found, visited, queue = set(), set(), [pid]
        while queue:
            current = queue.pop()
            if current in visited:
                continue
            visited.add(current)
            try:
                tasks = list(Path(f"/proc/{current}/task").iterdir())
            except (FileNotFoundError, ProcessLookupError, PermissionError):
                continue
            for task in tasks:
                try:
                    children = (task / "children").read_text().split()
                except (FileNotFoundError, ProcessLookupError, PermissionError):
                    # Threads can disappear between listing and the read; still
                    # inspect the rest of the known parent's task directories.
                    continue
                for child in children:
                    value = int(child)
                    if value not in found:
                        found.add(value)
                        queue.append(value)
        return found

    @staticmethod
    def memory(pid):
        try:
            result = {}
            for line in Path(f"/proc/{pid}/smaps_rollup").read_text().splitlines():
                if line.startswith(("Pss:", "Rss:")):
                    name, value = line.split(":", 1)
                    result[name] = int(value.split()[0])
            return result
        except (FileNotFoundError, ProcessLookupError, PermissionError):
            return {}

    def sample(self, pid, status_id=None):
        workers = {}
        descendants = self.children(pid)
        for child in descendants:
            try:
                try:
                    exe = os.stat(f"/proc/{child}/exe")
                    if (exe.st_dev, exe.st_ino) != (self.host_stat.st_dev, self.host_stat.st_ino):
                        continue
                    method = "executable_inode"
                except PermissionError:
                    # Some closed /proc mounts deny executable links even to an
                    # ancestor. Only then use Linux's fixed-width comm among
                    # descendants of this exact replay process.
                    comm = Path(f"/proc/{child}/comm").read_text().strip()
                    if comm != self.host.name[:15]:
                        continue
                    method = "descendant_comm"
                self.worker_identification.add(method)
                values = self.memory(child)
                if not values:
                    self.inaccessible_worker_memory.add(str(child))
                    continue
            except (FileNotFoundError, ProcessLookupError, PermissionError):
                continue
            workers[str(child)] = values
            peak = self.worker_peaks.setdefault(str(child), {"Pss": 0, "Rss": 0})
            for key in peak:
                peak[key] = max(peak[key], values.get(key, 0))
        self.peak_worker_count = max(self.peak_worker_count, len(workers))
        parent = self.memory(pid)
        for key in self.peak_worker_sum:
            total = sum(v.get(key, 0) for v in workers.values())
            self.peak_worker_sum[key] = max(self.peak_worker_sum[key], total)
            self.peak_app_and_worker_sum[key] = max(self.peak_app_and_worker_sum[key],
                                                   total + parent.get(key, 0))
        if status_id is not None:
            self.status_samples[str(status_id)] = dict(workers=workers, app=parent,
                                                     descendant_pids=sorted(descendants))

    def result(self):
        available = bool(self.worker_peaks)
        return dict(available=available, worker_identification=sorted(self.worker_identification),
                    inaccessible_worker_memory=sorted(self.inaccessible_worker_memory),
                    estimated_peak_worker_count=self.peak_worker_count if available else None,
                    peak_worker_sum_kib=self.peak_worker_sum if available else None,
                    peak_app_and_worker_sum_kib=self.peak_app_and_worker_sum if available else None,
                    per_worker_peaks_kib=self.worker_peaks,
                    status_samples_kib=self.status_samples)


def replay(app, host, corpus, count, expected_handlers, sample_memory=False):
    with tempfile.TemporaryDirectory(prefix="managed-sdk-bench-") as tmp:
        root = Path(tmp)
        for directory in ("plugins", "data", "home"):
            (root / directory).mkdir()
        for name, payload in corpus.items():
            (root / "plugins" / (name + ".py")).write_bytes(payload)
        (root / "data/plugin_dialects.json").write_text(json.dumps(dict.fromkeys(corpus, "modify")))
        (root / "data/config.yml").write_text("git_source: 'http://127.0.0.1:9/'\n")
        commands = ["-apt status", "-reload"] * count + ["-apt status"]
        events = [
            dict(id=i, sender_id=101, chat_id=101, outgoing=True, text=command)
            for i, command in enumerate(commands, 1)
        ]
        (root / "events.ndjson").write_text("".join(json.dumps(e) + "\n" for e in events))
        # One real startup-hook RPC per full reload is expected, denied by
        # synthetic transport. This is mandatory: no sleeping, mock reload,
        # omitted callback or merely timing a progress acknowledgement.
        receipts = []
        for i in range(1, count * 2, 2):
            receipts.extend([
                {"expect": {"op": "edit", "message_id": i}},
                {"expect": {"op": "edit", "message_id": i + 1, "text": PROGRESS}, "optional": True},
                {"expect": {"op": "edit", "message_id": i + 1}},
                {"expect": {"op": "raw"}, "error": RAW_ERROR},
            ])
        receipts.append({"expect": {"op": "edit", "message_id": count * 2 + 1}})
        (root / "responses.ndjson").write_text("".join(json.dumps(e) + "\n" for e in receipts))
        # Keep the caller's verified interpreter + optional dependency mount
        # settings but drop unrelated environment, proxies and account secrets.
        keep = {"PATH", "PYTHONHOME", "PYTHONPATH", "LD_LIBRARY_PATH", "VIRTUAL_ENV",
                "LANG", "LC_ALL", "TMPDIR"}
        env = {k: v for k, v in os.environ.items() if k in keep}
        env.update(HOME=str(root / "home"), PGM_LANGUAGE="en", PIP_NO_INDEX="1",
                   PYTHONDONTWRITEBYTECODE="1", NO_PROXY="*")
        command = [app, "--root", root, "--legacy-host", host,
                   "replay", root / "events.ndjson", "--responses", root / "responses.ndjson"]
        edits = {}
        raw_count = 0
        sampler = MemorySampler(host) if sample_memory else None
        last_sample = 0.0
        start = time.monotonic_ns()
        with tempfile.TemporaryFile(mode="w+b") as stderr:
            with subprocess.Popen(command, cwd=root, env=env, stdin=subprocess.DEVNULL,
                                  stdout=subprocess.PIPE, stderr=stderr) as proc:
                selector = selectors.DefaultSelector()
                selector.register(proc.stdout, selectors.EVENT_READ)
                buffer = b""
                deadline = time.monotonic() + max(90, 20 * count)
                try:
                    while True:
                        remaining = deadline - time.monotonic()
                        if remaining <= 0:
                            raise TimeoutError("replay did not finish")
                        ready = selector.select(timeout=min(remaining, 0.05) if sampler else remaining)
                        now = time.monotonic()
                        if sampler and now - last_sample >= 0.045:
                            sampler.sample(proc.pid)
                            last_sample = now
                        if not ready:
                            if sampler:
                                continue
                            raise TimeoutError("replay did not produce output")
                        chunk = os.read(proc.stdout.fileno(), 65536)
                        if not chunk:
                            break
                        buffer += chunk
                        while b"\n" in buffer:
                            line, buffer = buffer.split(b"\n", 1)
                            if not line:
                                continue
                            stamp = time.monotonic_ns()
                            action = json.loads(line)["action"]
                            if action["op"] == "edit":
                                edits.setdefault(action["message_id"], []).append((stamp, action["text"]))
                                if sampler and action["message_id"] % 2 == 1:
                                    sampler.sample(proc.pid, action["message_id"])
                            elif action["op"] == "raw":
                                raw_count += 1
                            else:
                                raise AssertionError(("unexpected replay action", action["op"]))
                    assert not buffer.strip(), "unterminated action frame"
                    ret = proc.wait(timeout=5)
                    stderr.seek(0)
                    assert ret == 0, ("replay exited", ret, stderr.read()[-1200:].decode(errors="replace"))
                finally:
                    selector.close()
                    if proc.poll() is None:
                        proc.kill()
                        proc.wait()
        assert raw_count == count, ("startup-hook raw RPC count", raw_count, count)
        assert set(edits) == set(range(1, count * 2 + 2)), ("missing final receipts", sorted(edits))
        times = []
        final = f"Reloaded {expected_handlers} handlers."
        for i in range(1, count * 2 + 1, 2):
            assert len(edits[i]) == 1, ("ambiguous status", edits[i])
            assert_health(edits[i][0][1], set(corpus))
            replies = edits[i + 1]
            assert [text for _, text in replies] in ([final], [PROGRESS, final]), (
                "reload not confirmed", i + 1, replies)
            times.append(round((replies[-1][0] - edits[i][0][0]) / 1_000_000, 2))
        assert len(edits[count * 2 + 1]) == 1
        assert_health(edits[count * 2 + 1][0][1], set(corpus))
        result = dict(samples_ms=times, warm_median_ms=statistics.median(times[1:] or times),
                      elapsed_ms=round((time.monotonic_ns() - start) / 1_000_000, 2),
                      confirmed_reloads=count, healthy_plugins=len(corpus),
                      raw_rpc_offline_errors=raw_count, final_reply=final)
        if sampler:
            result["memory_sampled_approximate"] = sampler.result()
        return result


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("corpus", type=Path, help="read-only pinned archive with NAME/main.py directories")
    p.add_argument("worker", type=Path, help="managed version worker executable")
    p.add_argument("--app", type=Path, help="compatible external app; default managed sibling rustmaid")
    p.add_argument("--samples", type=int, default=8, help="reloads; first omitted from median")
    p.add_argument("--expected-handlers", type=int, default=150,
                   help="expected exact confirmed handler count for the specified app snapshot")
    p.add_argument("--sample-memory", action="store_true",
                   help="optional approx. Linux PSS/RSS; may perturb latency measurements")
    a = p.parse_args()
    assert os.environ.get("RUSTMAID_OFFLINE_SANDBOX") == "1", (
        "run inside an independently network-disabled filesystem sandbox")
    assert 2 <= a.samples <= 30 and a.expected_handlers > 0
    worker = managed_worker(a.worker)
    app = (a.app or worker.with_name("rustmaid")).resolve(strict=True)
    assert app.is_file() and os.access(app, os.X_OK), app
    sources = verified_corpus(a.corpus.resolve(strict=True))
    identity = (sha(app), sha(worker))
    result = replay(app, worker, sources, a.samples, a.expected_handlers, a.sample_memory)
    assert identity == (sha(app), sha(worker)), "benchmark executables changed during replay"
    print(json.dumps(dict(app_sha256=identity[0], worker_sha256=identity[1],
                          corpus_sha256=CORPUS_SHA256, managed_commit=worker.parent.parent.name,
                          **result), ensure_ascii=False))


if __name__ == "__main__":
    main()
