import asyncio

from uvicorn import Server


class EmbeddedServer(Server):
    """Share shutdown between the serving task and the Telegram runner."""

    def __init__(self, config):
        super().__init__(config)
        self.servers = []
        self._closing = None

    async def shutdown(self, sockets=None):
        self.should_exit = True
        if self._closing is None:
            self._closing = asyncio.create_task(super().shutdown(sockets=sockets))
        await asyncio.shield(self._closing)
