import pyromod.listen
from pyrogram import Client

from pagermaid.config import Config
from pagermaid.utils import SessionFileManager
from pagermaid.version import pgm_version
from pagermaid_compat.session import client_session

bot = Client(
    **client_session(Config, SessionFileManager),
    api_id=Config.API_ID,
    api_hash=Config.API_HASH,
    ipv6=Config.IPV6,
    proxy=Config.PROXY,
    app_version=f"PagerMaid {pgm_version}",
)
