#!/usr/bin/env python3
"""Classify every network destination in strace output (strict private mode check).

Destinations are taken only from the destination argument of connect(), sendto() and
sendmsg()/sendmmsg() msg_name (never from control messages such as IP_PKTINFO).

Verdicts:
  loopback     127.0.0.0/8, ::1, ::ffff:127.*                       -> allowed
  route-probe  UDP connect() to 10.254.254.254:1 or fdff:...:ffff:1 with NO data written or
               sent on that socket before it was closed (default-route discovery done by
               the `netdev` crate inside Iroh; a UDP connect transmits no packet)  -> allowed
  anything else                                                       -> violation
Exit status 1 on any violation.
"""
import re
import sys
from collections import Counter

PROBES = {("10.254.254.254", 1), ("fdff:ffff:ffff:ffff:ffff:ffff:ffff:ffff", 1)}
LINE = re.compile(r"^(?P<tid>\d+)\s+(?P<call>\w+)\((?P<fd>\d+)(?P<rest>[,)].*)$")
ADDR4 = r"sin_port=htons\((?P<port>\d+)\), sin_addr=inet_addr\(\"(?P<ip>[^\"]+)\"\)"
ADDR6 = r"sin6_port=htons\((?P<port>\d+)\),.*?inet_pton\(AF_INET6, \"(?P<ip>[^\"]+)\""


def dest(call, rest):
    if call == "connect":
        seg = rest.split("}", 1)[0]
    elif call in ("sendmsg", "sendmmsg"):
        m = re.search(r"msg_name=\{(.*?)\}", rest)
        if not m:
            return None
        seg = m.group(1)
    elif call == "sendto":
        # sendto(fd, buf, len, flags, {sockaddr}, addrlen)
        m = re.search(r"\{(sa_family=AF_INET6?[^}]*)\}, \d+\)", rest)
        if not m:
            return None
        seg = m.group(1)
    else:
        return None
    for pat in (ADDR6, ADDR4):
        m = re.search(pat, seg)
        if m:
            return m.group("ip"), int(m.group("port"))
    return None


def loopback(ip):
    return ip.startswith("127.") or ip == "::1" or ip.startswith("::ffff:127.")


def main(paths):
    verdicts = Counter()
    violations = []
    for path in paths:
        open_probes = {}  # fd -> (ip, port)
        for raw in open(path, errors="replace"):
            m = LINE.match(raw)
            if not m:
                continue
            call, fd, rest = m.group("call"), int(m.group("fd")), m.group("rest")
            if call == "close":
                open_probes.pop(fd, None)
                continue
            if call == "write" or (call in ("sendto", "sendmsg", "sendmmsg") and fd in open_probes):
                if fd in open_probes:
                    violations.append(f"{path}: data sent on route-probe socket {open_probes[fd]}: {raw.strip()[:120]}")
                if call == "write":
                    continue
            d = dest(call, rest)
            if d is None:
                continue
            ip, port = d
            if loopback(ip):
                verdicts["loopback"] += 1
            elif call == "connect" and (ip, port) in PROBES:
                verdicts["route-probe"] += 1
                open_probes[fd] = (ip, port)
            else:
                violations.append(f"{path}: {call} to {ip}:{port}: {raw.strip()[:120]}")
    for k, v in sorted(verdicts.items()):
        print(f"  {k:12} {v}")
    if violations:
        print("VIOLATIONS:")
        for v in violations[:20]:
            print("  " + v)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
