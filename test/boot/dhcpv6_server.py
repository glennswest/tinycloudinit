#!/usr/bin/env python3
"""The far end of the wire of the boot test's third card: a DHCPv6 server, and a
router that says so in VLAN 5.

QEMU passes the card's Ethernet frames as UDP datagrams. This answers DHCPv6
in the VLAN that a question came in, and prints what it was asked. A lease is
valid for 20 seconds, so that the boot test sees whether it is renewed.
"""
import socket
import struct
import sys

NAMES = {1: "solicit", 3: "request", 5: "renew", 6: "rebind", 9: "decline", 11: "information-request"}
SERVER_MAC = bytes.fromhex("525400000099")
SERVER_IP = socket.inet_pton(socket.AF_INET6, "fe80::5054:ff:fe00:99")


def option(code, data):
    return struct.pack("!HH", code, len(data)) + data


def options(data):
    found = {}
    while len(data) >= 4:
        code, length = struct.unpack("!HH", data[:4])
        found[code] = data[4 : 4 + length]
        data = data[4 + length :]
    return found


def checksum(data):
    data += b"\0" * (len(data) % 2)
    total = sum(struct.unpack(f"!{len(data) // 2}H", data))
    while total >> 16:
        total = (total & 0xFFFF) + (total >> 16)
    return (~total & 0xFFFF) or 0xFFFF


def advertisement(client, vlan):
    """The router's answer: addresses (VLAN 5) and name servers are DHCPv6's."""
    flags = 0xC0 if vlan == 5 else 0x40
    body = struct.pack("!BBHBBHII", 134, 0, 0, 64, flags, 1800, 0, 0)
    pseudo = SERVER_IP + client + struct.pack("!II", len(body), 58)
    body = body[:2] + struct.pack("!H", checksum(pseudo + body)) + body[4:]
    return struct.pack("!IHBB", 6 << 28, len(body), 58, 255) + SERVER_IP + client + body


def answer(message):
    kind, transaction, asked = message[0], message[1:4], options(message[4:])
    out = option(1, asked[1]) + option(2, b"\0\3\0\1" + SERVER_MAC)
    if 3 in asked and kind != 9:
        address = socket.inet_pton(socket.AF_INET6, "fd00:5::77")
        lease = option(5, address + struct.pack("!II", 15, 20))
        out += option(3, asked[3][:4] + struct.pack("!II", 5, 10) + lease)
    out += option(23, socket.inet_pton(socket.AF_INET6, "fd00:5::53"))
    out += option(24, b"\3six\7example\0")
    return bytes([2 if kind == 1 else 7]) + transaction + out


wire = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
wire.bind(("127.0.0.1", int(sys.argv[1])))
while True:
    frame, qemu = wire.recvfrom(65536)
    tag, vlan, packet = b"", 0, frame[14:]
    kind = frame[12:14]
    if kind == b"\x81\0":
        tag, kind, packet = frame[12:16], frame[16:18], frame[18:]
        vlan = struct.unpack("!H", tag[2:])[0] & 0xFFF
    if kind != b"\x86\xdd":
        continue
    client = packet[8:24]
    head = frame[6:12] + SERVER_MAC + tag + b"\x86\xdd"
    if packet[6] == 58 and packet[40] == 133 and any(client):
        wire.sendto(head + advertisement(client, vlan), qemu)
        continue
    if packet[6] != 17:
        continue
    source, target, length = struct.unpack("!HHH", packet[40:46])
    if (source, target) != (546, 547):
        continue
    message = packet[48 : 40 + length]
    print(NAMES.get(message[0], message[0]), f"vlan={vlan}", flush=True)
    body = answer(message)
    pseudo = SERVER_IP + client + struct.pack("!II", 8 + len(body), 17)
    udp = struct.pack("!HHH", 547, 546, 8 + len(body))
    udp += struct.pack("!H", checksum(pseudo + udp + b"\0\0" + body)) + body
    ip = struct.pack("!IHBB", 6 << 28, len(udp), 17, 64) + SERVER_IP + client
    wire.sendto(head + ip + udp, qemu)
