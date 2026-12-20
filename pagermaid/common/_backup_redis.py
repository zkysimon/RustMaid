"""Modify's optional, user-requested Redis string backup."""

import json
from itertools import islice
from pathlib import Path

SNAPSHOT = Path("data/redis.json")
_OPTIONS = ("host", "port", "db", "password")


def configured():
    from pagermaid.config import config

    return config.get("redis") is not None


def live_client():
    from pagermaid._legacy_storage import get_legacy_storage

    client = get_legacy_storage("redis")
    if client is None:
        raise RuntimeError(
            "Configured Redis is unavailable; install requirements-legacy-redis.txt"
        )
    return client


def export_snapshot(destination):
    client = live_client()
    data = {}
    keys = iter(client.scan_iter(count=512))
    while batch := list(islice(keys, 512)):
        # MGET returns nil for a non-string or a key that expired during SCAN.
        for key, value in zip(batch, client.mget(batch)):
            if value is not None:
                data[key.decode("utf-8")] = value.decode("utf-8")
    destination.write_text(json.dumps(data, indent=4), encoding="utf-8")


def _unique(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError("Duplicate key in Redis backup")
        result[key] = value
    return result


def read_snapshot(path):
    with path.open(encoding="utf-8") as source:
        data = json.load(source, object_pairs_hook=_unique)
    if not isinstance(data, dict) or any(not isinstance(v, str) for v in data.values()):
        raise ValueError("Expected a JSON object of Redis string keys and values")
    for key, value in data.items():
        # Reject lone surrogates before touching any local or external state.
        key.encode("utf-8")
        value.encode("utf-8")
    return data


def binding(client):
    options = client.connection_pool.connection_kwargs
    return {name: options[name] for name in _OPTIONS}


def replay_client(options):
    # Only locally generated transaction metadata supplies connection options.
    # The archived config may point to a completely different server.
    if not isinstance(options, dict) or set(options) != set(_OPTIONS):
        raise ValueError("Invalid Redis recovery binding")
    from redis import StrictRedis
    from redis.backoff import NoBackoff
    from redis.retry import Retry

    return StrictRedis(
        **options, protocol=2, decode_responses=False, retry=Retry(NoBackoff(), 0)
    )


def restore_strings(client, values):
    # One idempotent command. A lost reply can be retried from the same journal.
    if client.mset(values) is not True:
        raise RuntimeError("Redis did not acknowledge the backup")
