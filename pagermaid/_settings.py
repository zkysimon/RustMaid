"""Resolve one deployment's YAML and environment into the public Config attributes."""

from pagermaid_compat.health_settings import parse_health

from urllib.parse import urlsplit

OFFICIAL_PLUGIN_SOURCES = {
    "pyro": "https://v2.xtaolabs.com/",
    "modify": "https://v1.xtaolabs.com/",
}


def plugin_source_dialect(url):
    """Recognize both hosted indexes and the original GitHub/GitLab raw URLs."""
    parts = urlsplit(url.lower())
    if parts.hostname == "v1.xtaolabs.com":
        return "modify"
    if parts.hostname == "v2.xtaolabs.com":
        return "pyro"
    path = parts.path.strip("/").split("/")
    if "pagermaid_plugins_pyro" in path:
        return "pyro"
    if "pagermaid_plugins" in path:
        return "pyro" if "v2" in path else "modify"
    return None


class Config:
    # Keep the same class across config reloads: plugins commonly import it by name.
    DEFAULT_API_ID = 21724
    DEFAULT_API_HASH = "3e0cb5efcd52300aec5994fdfc5bdc16"


def strtobool(val, default=False):
    """Return 1 or 0 for a recognized setting, otherwise return its declared default."""
    if val is None:
        return default
    val = str(val).lower()
    if val in ("y", "yes", "t", "true", "on", "1"):
        return 1
    if val in ("n", "no", "f", "false", "off", "0"):
        return 0
    print(f"[Degrade] invalid truth value {val!r}")
    return default


_REQUIRED = object()


def _resolve(raw, environ, *, pyro):
    def option(env, key, default=_REQUIRED):
        if env in environ:
            return environ[env]
        if default is _REQUIRED:
            return raw[key]
        return raw.get(key, default)

    try:
        api_id = int(option("API_ID", "api_id"))
        api_hash = option("API_HASH", "api_hash")
    except (KeyError, TypeError, ValueError):
        print("[Error] API_ID or API_HASH is invalid, use the default value.")
        api_id, api_hash = Config.DEFAULT_API_ID, Config.DEFAULT_API_HASH

    socks_address = option("PGM_PROXY_ADDRESS", "proxy_addr")
    socks_port = option("PGM_PROXY_PORT", "proxy_port")
    http_address = option("PGM_PROXY_HTTP_ADDRESS", "http_addr")
    http_port = option("PGM_PROXY_HTTP_PORT", "http_port")
    proxy = None
    for scheme, host, port in (
        ("socks5", socks_address, socks_port),
        ("http", http_address, http_port),
    ):
        if host and port:
            if pyro:
                proxy = {"scheme": scheme, "hostname": host, "port": int(port)}
            else:
                url = f"{scheme}://{host}:{port}"
                proxy = {"http": url, "https": url}
            break

    source = option("PGM_GIT_SOURCE", "git_source", OFFICIAL_PLUGIN_SOURCES["pyro"])
    # Some Pyro deployments configured the Modify repository and relied on a
    # historical string rewrite to reach its Pyro sibling. Retain that effective
    # source and the original Modify URL when the old checkout identifies itself.
    legacy_repo = str(raw.get("git_ssh", "")).lower().rstrip("/").removesuffix(".git")
    default_dialect = "modify" if legacy_repo.endswith("/pagermaid-modify") else "pyro"
    migrated_source = None
    rewritten = source.replace("TeamPGM/PagerMaid_Plugins/", "TeamPGM/PagerMaid_Plugins_Pyro/")
    if rewritten != source:
        if legacy_repo.endswith("/pagermaid-pyro"):
            migrated_source, source = source, rewritten
        elif not legacy_repo.endswith("/pagermaid-modify"):
            # A fork or a YAML without git_ssh may have used either layout.
            migrated_source = rewritten
    mirrors = dict(OFFICIAL_PLUGIN_SOURCES)
    mirrors.update(raw.get("plugin_sources") or {})
    mixpanel = "c79162511383b0fa1e9c062a2a86c855" if pyro else "459938db79c5a7e24508c16d90605fca"
    web = raw.get("web_interface") or {}

    return {
        "HEALTH": parse_health(raw.get("health")),
        "API_ID": api_id,
        "API_HASH": api_hash,
        "QRCODE_LOGIN": strtobool(option("QRCODE_LOGIN", "qrcode_login", "false")),
        "WEB_LOGIN": strtobool(option("WEB_LOGIN", "web_login", "false")),
        "STRING_SESSION": environ.get("STRING_SESSION"),
        "DEBUG": strtobool(option("PGM_DEBUG", "debug")),
        "ERROR_REPORT": strtobool(option("PGM_ERROR_REPORT", "error_report"), True),
        "LANGUAGE": option("PGM_LANGUAGE", "application_language"),
        "REGION": option("PGM_REGION", "application_region"),
        "TIME_ZONE": option("PGM_TIME_ZONE", "timezone", "Asia/Shanghai"),
        "TTS": option("PGM_TTS", "application_tts"),
        "LOG": strtobool(option("PGM_LOG", "log")),
        "LOG_ID": option("PGM_LOG_ID", "log_chatid"),
        "IPV6": strtobool(option("PGM_IPV6", "ipv6")),
        "ALLOW_ANALYTIC": strtobool(option("PGM_ALLOW_ANALYTIC", "allow_analytic"), True),
        "SENTRY_API": option("SENTRY_API", "sentry_api", "")
        or "https://79584904859c93d48dbc71d73e76a51a@o416616.ingest.sentry.io/4506478732443653",
        "MIXPANEL_API": option("MIXPANEL_API", "mixpanel_api", "") or mixpanel,
        "TIME_FORM": option("PGM_TIME_FORM", "time_form"),
        "DATE_FORM": option("PGM_DATE_FORM", "date_form"),
        "START_FORM": option("PGM_START_FORM", "start_form"),
        # This double PGM prefix is the historical environment variable.
        "SILENT": strtobool(option("PGM_PGM_SILENT", "silent"), True),
        "PROXY_ADDRESS": socks_address,
        "PROXY_PORT": socks_port,
        "PROXY_HTTP_ADDRESS": http_address,
        "PROXY_HTTP_PORT": http_port,
        "PROXY": proxy,
        "GIT_SOURCE": source,
        "PLUGIN_SOURCES": mirrors,
        "PLUGIN_MIGRATED_SOURCE": migrated_source,
        "PLUGIN_DEFAULT_DIALECT": default_dialect,
        "PLUGIN_DIALECTS": raw.get("plugin_dialects") or {},
        "web_interface": web,
        "WEB_ENABLE": strtobool(environ.get("WEB_ENABLE", web.get("enable", "False"))),
        "WEB_SECRET_KEY": environ.get("WEB_SECRET_KEY", web.get("secret_key", "secret_key")),
        "WEB_HOST": environ.get("WEB_HOST", web.get("host", "127.0.0.1")),
        "WEB_PORT": int(environ.get("WEB_PORT", web.get("port", 3333))),
        "WEB_ORIGINS": web.get("origins", ["*"]),
        "USE_PB": strtobool(option("PGM_USE_PB", "use_pb", None), True),
    }
