from pagermaid.config import Config


def lang(text: str) -> str:
    """Look up a message in the selected language, then in English."""
    if text in Config.lang_dict:
        return Config.lang_dict[text]
    return Config.lang_default_dict.get(text, text)


def alias_command(command: str, disallow_alias: bool = False) -> str:
    """Resolve a command name using the current alias mapping."""
    if disallow_alias:
        return command
    return Config.alias_dict.get(command, command)
