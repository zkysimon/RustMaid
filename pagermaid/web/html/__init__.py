from pathlib import Path

PRODUCT_NAME = "PagerMaid"
html_base_path = Path(__file__).parent


def get_html(path: Path) -> str:
    """获取 HTML 模板。"""
    return Path(path).read_text(encoding="utf-8")


def get_logo() -> str:
    return get_html(html_base_path / "logo.html")


def get_github_logo() -> str:
    return get_html(html_base_path / "github_logo.html")


def get_footer() -> str:
    return get_html(html_base_path / "footer.html")


def get_web_login_html() -> str:
    return get_html(html_base_path / "web_login.html")


def get_web_login_passkey_html() -> str:
    return get_html(html_base_path / "web_login_passkey.html")
