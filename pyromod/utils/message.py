"""Command message helpers shared by the two native SDK adapters."""

from io import BytesIO


def text_attachment(text):
    document = BytesIO(text.encode("utf-8"))
    document.name = "output.log"
    return document


def command_result(original, result):
    if result is None or isinstance(result, bool):
        return original
    result.parameter = getattr(original, "parameter", [])
    result.arguments = getattr(original, "arguments", "")
    return result
