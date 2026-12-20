from bisect import bisect_right


class HandlerList(list):
    """Telethon event registrations ordered by priority, then by insertion order."""

    PRIORITY_KEY = "_priority"
    DEFAULT_PRIORITY = 50

    def _priority(self, entry):
        _, callback = entry
        return getattr(callback, self.PRIORITY_KEY, self.DEFAULT_PRIORITY)

    def append(self, __object):  # noqa: PYI063 - preserve the original parameter.
        index = bisect_right(self, self._priority(__object), key=self._priority)
        self.insert(index, __object)
