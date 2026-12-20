from typing import Dict, Optional  # noqa: UP035 - legacy annotations.

from pagermaid.inject import bind_message

from . import enums, services
from ._dispatch_backend import MESSAGE_PARAMETER_NAMES


def inject(message: enums.Message, function, **data) -> Optional[Dict]:  # noqa: UP006, UP045
    """Bind Modify parameters to the Telethon event and shared services."""
    return bind_message(message, function, data, services, MESSAGE_PARAMETER_NAMES)
