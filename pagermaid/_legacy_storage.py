"""Storage objects used by pre-v1.5 plugins."""

from logging import getLogger
from threading import Lock

# Modify shared this dictionary across plugins for the lifetime of the process.
_persistent_vars = {}
_unset = object()
_redis = _unset
_redis_lock = Lock()


def _create_redis():
    from .config import config

    settings = config.get("redis")
    if settings is None:
        return None
    if not isinstance(settings, dict):
        raise TypeError("Expected a mapping for redis in data/config.yml")

    try:
        from redis import StrictRedis
    except ModuleNotFoundError as exc:
        if exc.name != "redis":
            raise
        getLogger(__name__).warning(
            "Legacy Redis is configured but redis-py is missing. Run "
            "python -m pip install -r requirements-legacy-redis.txt and restart PagerMaid."
        )
        return None

    from redis.backoff import NoBackoff
    from redis.retry import Retry

    # The old StrictRedis client did not replay writes after a connection failure.
    return StrictRedis(
        host=settings.get("host", "localhost"),
        port=settings.get("port", 6379),
        db=settings.get("db", 14),
        password=settings.get("password", ""),
        protocol=2,
        decode_responses=False,
        retry=Retry(NoBackoff(), 0),
    )


def _get_redis():
    global _redis
    with _redis_lock:
        if _redis is _unset:
            _redis = _create_redis()
        return _redis


def redis_status():
    """Probe the configured client on every call, including after an outage."""
    client = _get_redis()
    if client is None:
        return False
    try:
        client.ping()
    except Exception:  # noqa: BLE001 - any failed PING reports the service offline
        return False
    return True


def get_legacy_storage(name: str):
    if name == "persistent_vars":
        return _persistent_vars
    if name == "redis":
        return _get_redis()
    if name == "redis_status":
        return redis_status
    if name == "sqlite":
        from .dependence import sqlite

        return sqlite
    raise AttributeError(name)
