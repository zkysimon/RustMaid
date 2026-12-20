"""Bound transient Telethon metadata. The durable peer database belongs to Pyrogram."""

from collections import OrderedDict
from collections.abc import MutableSet

from telethon import utils
from telethon._updates.entitycache import EntityCache
from telethon.tl.types import PeerChannel, PeerChat, PeerUser


class Recent(OrderedDict):
    def __init__(self, limit, pinned=lambda: None):
        super().__init__()
        self.limit = limit
        self.pinned = pinned

    def __setitem__(self, key, value):
        super().__setitem__(key, value)
        self.move_to_end(key)
        if len(self) > self.limit:
            oldest = next(iter(self))
            if oldest == self.pinned():
                self.move_to_end(oldest)
            self.popitem(last=False)

    def update(self, items=(), **values):
        for key, value in items.items() if hasattr(items, "items") else items:
            self[key] = value
        for key, value in values.items():
            self[key] = value


class EntityRows(MutableSet):
    """Keep just the newest username, name and access hash for a marked peer ID."""

    def __init__(self, limit):
        self.rows = Recent(limit)

    def __len__(self):
        return len(self.rows)

    def __iter__(self):
        return iter(self.rows.values())

    def __contains__(self, row):
        return self.rows.get(row[0]) == row

    def add(self, row):
        self.rows[row[0]] = row

    def discard(self, row):
        if row in self:
            del self.rows[row[0]]

    def by_id(self, id, exact=True):
        ids = (
            (id,)
            if exact
            else (
                utils.get_peer_id(PeerUser(id)),
                utils.get_peer_id(PeerChat(id)),
                utils.get_peer_id(PeerChannel(id)),
            )
        )
        for marked in ids:
            row = self.rows.get(marked)
            if row is not None:
                self.rows.move_to_end(marked)
                return row[0], row[1]
        return None


class UpdateEntities(EntityCache):
    def __init__(self, limit):
        self.limit = limit
        super().__init__(hash_map=Recent(limit, self._pinned_id))

    def _pinned_id(self):
        return self.self_id

    def retain(self, filter):
        for key in tuple(self.hash_map):
            if not filter(key):
                del self.hash_map[key]


def initialize_caches(client):
    # Use Telethon's own entity_cache_limit (5,000 by default). Its normal
    # update loop flushes the cache; that loop is deliberately absent here.
    limit = max(2, client._entity_cache_limit)
    client._mb_entity_cache = UpdateEntities(limit)
    session = client.session
    session._entities = EntityRows(limit)
    session.get_entity_rows_by_id = session._entities.by_id
    session._files = Recent(limit)
