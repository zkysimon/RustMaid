from pagermaid.utils import lang


def clean_name(name):
    return name.replace("\u2060", "")


def yes_no(value):
    return lang("profile_yes" if value else "profile_no")


def profile_error(key):
    return f"{lang('error_prefix')}{lang(key)}"
