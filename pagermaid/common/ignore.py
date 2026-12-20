import json

from pyrogram.enums import ChatType
from pyrogram.utils import get_raw_peer_id

from pagermaid.services import bot, sqlite
from pagermaid.utils import Sub


class _IgnoredGroups(Sub):
    def get_subs(self):
        saved = super().get_subs()
        # Some older Web clients posted string IDs to the untyped JSON endpoint.
        for index, uid in enumerate(saved):
            if isinstance(uid, str):
                try:
                    saved[index] = int(uid)
                except ValueError:
                    continue
        return saved

    def check_id(self, uid: int) -> bool:
        saved = self.get_subs()
        if uid in saved:
            return True
        # Modify's dashboard saved entity.id. Both dispatchers receive marked chat IDs.
        bare = get_raw_peer_id(uid) if isinstance(uid, int) and uid < 0 else None
        return bare is not None and bare in saved

    async def set_status(self, uid: int, enabled: bool):
        bare = get_raw_peer_id(uid)
        if bare is None:
            raise ValueError("无效的群组 ID")
        if uid < 0 and bare not in self.get_subs():
            if enabled:
                self.add_id(uid)
            else:
                self.del_id(uid)
            return

        known = [row["id"] for row in await get_group_list()]
        # Re-read after awaiting Telegram so overlapping requests preserve each other's changes.
        saved = self.get_subs()
        matches = {
            peer
            for peer in (*known, *saved)
            if isinstance(peer, int) and peer < 0 and get_raw_peer_id(peer) == bare
        }
        if uid > 0 and len(matches) > 1:
            raise ValueError("多个群组使用此 ID，请指定群组列表中的完整 ID")
        target = next(iter(matches), uid) if uid > 0 else uid
        ids = dict.fromkeys(saved)
        if target < 0 and bare in ids:
            # One old record can represent a basic group and a supergroup. Preserve the
            # other group's setting when the administrator selects a specific signed ID.
            del ids[bare]
            ids.update(dict.fromkeys(sorted(matches)))
        if enabled:
            ids[target] = None
        else:
            ids.pop(target, None)
        updated = list(ids)
        if updated != saved:
            sqlite[f"{self.name}.sub"] = updated


ignore_groups_manager = _IgnoredGroups("ignore_groups")


async def get_group_list():
    try:
        groups = []
        for dialog in await bot.get_dialogs_list():
            chat = dialog.chat
            if chat and chat.type in (ChatType.GROUP, ChatType.SUPERGROUP):
                groups.append(json.loads(str(chat)))
        return groups
    except BaseException:  # noqa: BLE001 - keep the upstream empty-list fallback
        return []
