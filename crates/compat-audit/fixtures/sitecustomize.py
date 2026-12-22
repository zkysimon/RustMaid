"""Test-only startup hook for the isolated CPython worker."""
import os
import socket
import sys

blocked_file = os.path.join(os.path.dirname(__file__), "blocked-events.txt")
network = {
    "socket.bind", "socket.connect", "socket.sendto", "socket.sendmsg",
    "socket.getaddrinfo", "socket.gethostbyname", "socket.gethostbyaddr", "socket.getnameinfo",
}
process = {"os.system", "os.exec", "os.posix_spawn", "os.spawn", "subprocess.Popen"}
inspecting = False


def guard(event, args):
    if event in network:
        address = args[1] if event in {"socket.bind", "socket.connect"} else None
        caller = sys._getframe(1).f_code
        # Windows implements asyncio's private socketpair with authenticated
        # loopback sockets. urllib3 probes IPv6 by binding ::1 to port zero.
        if isinstance(address, tuple) and address[0] in {"127.0.0.1", "::1"}:
            if caller is getattr(socket.socketpair, "__code__", None):
                return
            if event == "socket.bind" and address[1] == 0 and caller.co_name == "_has_ipv6":
                return
    elif event in {"open", "sqlite3.connect"}:
        if not args or isinstance(args[0], int):
            return
        name = os.path.basename(os.fsdecode(args[0])).lower()
        if ".session" not in name:
            return
    elif not (inspecting and event in process):
        return
    with open(blocked_file, "a", encoding="utf-8") as log:
        log.write(event + "\n")
    raise PermissionError(f"offline compatibility fixture blocked {event}")


sys.addaudithook(guard)
active = True
