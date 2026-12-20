"""Read redirected file ranges with Pyrogram's native CDN download/verification."""

from pyrogram import Client, raw
from pyrogram.file_id import FileId, FileType, ThumbnailSource
from telethon import types, utils
from telethon.client.downloads import _DirectDownloadIter, _GenericDownloadIter

from ._tl import to_pyrogram

_PYRO_CHUNK = 1024 * 1024


async def _file_id(client, location, dc_id):
    if isinstance(location, (types.InputPhotoFileLocation, types.InputDocumentFileLocation)):
        photo = isinstance(location, types.InputPhotoFileLocation)
        return FileId(
            file_type=FileType.PHOTO if photo else FileType.DOCUMENT,
            dc_id=dc_id, media_id=location.id, access_hash=location.access_hash,
            file_reference=location.file_reference, thumbnail_size=location.thumb_size,
        )
    if isinstance(location, types.InputPeerPhotoFileLocation):
        peer = location.peer
        if isinstance(peer, types.InputPeerSelf):
            peer = await client.get_me(input_peer=True)
        return FileId(
            file_type=FileType.CHAT_PHOTO, dc_id=dc_id, media_id=location.photo_id,
            chat_id=utils.get_peer_id(peer), chat_access_hash=getattr(peer, "access_hash", 0),
            thumbnail_source=ThumbnailSource.CHAT_PHOTO_BIG if location.big else ThumbnailSource.CHAT_PHOTO_SMALL,
        )
    raise NotImplementedError(
        f"Pyrogram's CDN downloader cannot represent {type(location).__name__}"
    )


class CdnDownload:
    """Give Kurigram's verified get_file iterator its origin and CDN RPC routes."""

    locations = (types.InputDocumentFileLocation, types.InputPhotoFileLocation, types.InputPeerPhotoFileLocation)

    def __init__(self, client, origin, file_id, redirect):
        self.client = client
        self.origin = origin
        self.file_id = file_id
        self.redirect = to_pyrogram(redirect)
        self.get_file_semaphore = client._primary.get_file_semaphore
        self.executor = client._primary.executor
        self.block_index = None
        self.block = b""
        self.stream = None

    @classmethod
    async def for_request(cls, client, sender, request, redirect):
        dc_id = getattr(sender.endpoint, "dc_id", None) or client.session.dc_id
        file_id = await _file_id(client, request.location, dc_id)
        return cls(client, sender.endpoint, file_id, redirect)

    async def get_session(self, dc_id, *, is_media=False, is_cdn=False, temporary=False):
        if is_cdn:
            # The pinned downloader passes the origin DC here. The actual CDN
            # is named in the authenticated redirect and uses no account export.
            return await self.client._get_cdn_client(self.redirect)
        return self

    async def invoke(self, query, **options):
        if isinstance(query, raw.functions.upload.GetFile):
            # This file already has an authenticated redirect from the origin.
            return self.redirect
        # Hashes and reupload requests always go back to the authenticated DC.
        return await self.origin.invoke(query, **options)

    async def close(self):
        stream, self.stream = self.stream, None
        if stream is not None:
            await stream.aclose()

    async def read(self, offset, limit):
        # Keep the SDK stream for contiguous blocks, including small reads
        # within a block. Seeking restarts it at the requested block offset.
        first, start = divmod(offset, _PYRO_CHUNK)
        last = (offset + limit - 1) // _PYRO_CHUNK
        parts = []
        for index in range(first, last + 1):
            if self.block_index != index:
                if self.block_index is not None and index != self.block_index + 1:
                    await self.close()
                if self.stream is None:
                    self.stream = Client.get_file(self, self.file_id, offset=index)
                block = await anext(self.stream, b"")
                self.block_index, self.block = index, block
                if len(block) < _PYRO_CHUNK:
                    await self.close()
            parts.append(self.block)
            if len(self.block) < _PYRO_CHUNK:
                break
        data = b"".join(parts)[start:start + limit]
        return types.upload.File(types.storage.FileUnknown(), 0, data)


async def close_cdn(request):
    transfer = getattr(request, "_pagermaid_cdn", None)
    if transfer is not None:
        request._pagermaid_cdn = None
        await transfer.close()


class _CloseCdnStream:
    async def _init(self, **kwargs):
        await close_cdn(getattr(self, "request", None))
        return await super()._init(**kwargs)

    async def __anext__(self):
        try:
            chunk = await super().__anext__()
        except BaseException:
            await self.close()
            raise
        if self.left <= 0:
            await self.close()
        return chunk

    async def close(self):
        try:
            await close_cdn(getattr(self, "request", None))
        finally:
            if getattr(self, "_sender", None) is not None:
                await super().close()


class _DirectFileIter(_CloseCdnStream, _DirectDownloadIter):
    pass


class _GenericFileIter(_CloseCdnStream, _GenericDownloadIter):
    pass


def managed_file_iterator(iterator):
    # The SDK has already chosen the iterator and normalized offsets, strides
    # and limits. Its lazy _init has not opened a sender or read a single byte.
    cls = _GenericFileIter if isinstance(iterator, _GenericDownloadIter) else _DirectFileIter
    return cls(iterator.client, iterator.limit, reverse=iterator.reverse,
               wait_time=iterator.wait_time, **iterator.kwargs)
