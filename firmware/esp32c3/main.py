# Signal Light traffic-lamp firmware for ESP32-C3 SuperMini (MicroPython).
#
# Line protocol, served over BOTH transports simultaneously:
#   - native USB Serial/JTAG console (always on)
#   - TCP on <port> when wifi.json is present and WiFi is up (optional)
#   R<0-100> Y<0-100> G<0-100>   set channel brightness percent, e.g. "R100Y0G0"
#   PING                         responds "PONG <version>"
# Every valid command is answered with "OK"; malformed input gets "ERR".
# Values are absolute and idempotent so dropped or repeated lines are harmless.
#
# wifi.json (optional, keep out of git):
#   {"ssid": "...", "password": "...", "hostname": "signal-light", "port": 3888}
# With WiFi up the lamp announces <hostname>.local via mDNS, so hosts can
# reach it without knowing its IP even across DHCP renewals.
#
# Wiring (vendor "Mini_Traffic_Light" board): red=GPIO1, yellow=GPIO2,
# green=GPIO3, all active LOW (low-side lit).

import json
import select
import socket
import sys
import time
from machine import Pin, PWM

VERSION = "signal-light-esp32 v3"
ACTIVE_LOW = True

OFF_DUTY = 65535 if ACTIVE_LOW else 0

CHANNELS = {
    "R": PWM(Pin(1), freq=1000, duty_u16=OFF_DUTY),
    "Y": PWM(Pin(2), freq=1000, duty_u16=OFF_DUTY),
    "G": PWM(Pin(3), freq=1000, duty_u16=OFF_DUTY),
}


def set_level(channel, percent):
    percent = max(0, min(100, percent))
    duty = percent * 65535 // 100
    if ACTIVE_LOW:
        duty = 65535 - duty
    CHANNELS[channel].duty_u16(duty)


def self_test():
    for channel in ("R", "Y", "G"):
        set_level(channel, 100)
        time.sleep_ms(300)
        set_level(channel, 0)


def apply_line(line):
    applied = False
    index = 0
    while index < len(line):
        channel = line[index]
        if channel in CHANNELS:
            end = index + 1
            while end < len(line) and line[end].isdigit():
                end += 1
            if end > index + 1:
                set_level(channel, int(line[index + 1 : end]))
                applied = True
                index = end
                continue
        index += 1
    return applied


def respond(line):
    line = line.strip().upper()
    if not line:
        return None
    if line == "PING":
        return "PONG " + VERSION
    try:
        return "OK" if apply_line(line) else "ERR"
    except Exception:
        return "ERR"


# --- optional WiFi + TCP transport ---

def load_wifi_config():
    try:
        with open("wifi.json") as f:
            return json.load(f)
    except Exception:
        return None


WIFI = load_wifi_config()
wlan = None
if WIFI:
    import network

    network.hostname(WIFI.get("hostname", "signal-light"))
    wlan = network.WLAN(network.STA_IF)
    wlan.active(True)
    try:
        # Modem sleep drops multicast (breaks mDNS) and adds 200ms+ latency.
        wlan.config(pm=wlan.PM_NONE)
    except (ValueError, AttributeError):
        pass

TCP_PORT = (WIFI or {}).get("port", 3888)

poller = select.poll()
server_sock = None
client_sock = None
client_buf = b""
last_wifi_kick = -10_000


def kick_wifi():
    # (Re)start the association without ever blocking the command loop.
    global last_wifi_kick
    if wlan is None or wlan.isconnected():
        return
    now = time.ticks_ms()
    if time.ticks_diff(now, last_wifi_kick) < 10_000:
        return
    last_wifi_kick = now
    try:
        wlan.connect(WIFI["ssid"], WIFI["password"])
    except OSError:
        pass


def ensure_server():
    global server_sock
    if wlan is None or server_sock is not None or not wlan.isconnected():
        return
    sock = socket.socket()
    sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    sock.bind(("0.0.0.0", TCP_PORT))
    sock.listen(1)
    sock.setblocking(False)
    poller.register(sock, select.POLLIN)
    server_sock = sock


def drop_client():
    global client_sock, client_buf
    if client_sock:
        try:
            poller.unregister(client_sock)
        except (OSError, KeyError):
            pass
        try:
            client_sock.close()
        except OSError:
            pass
    client_sock = None
    client_buf = b""


def accept_client():
    global client_sock, client_buf
    try:
        sock, _addr = server_sock.accept()
    except OSError:
        return
    drop_client()  # newest connection wins
    sock.setblocking(False)
    poller.register(sock, select.POLLIN)
    client_sock = sock
    client_buf = b""


def service_client():
    global client_buf
    try:
        data = client_sock.recv(256)
    except OSError:
        return
    if not data:
        drop_client()
        return
    client_buf += data
    while b"\n" in client_buf:
        line, client_buf = client_buf.split(b"\n", 1)
        reply = respond(line.decode())
        if reply:
            try:
                client_sock.send(reply.encode() + b"\n")
            except OSError:
                drop_client()
                return


self_test()
poller.register(sys.stdin, select.POLLIN)

while True:
    kick_wifi()
    ensure_server()

    for obj, event in poller.poll(1000):
        # With no host attached the USB console reports POLLHUP; treating
        # that as readable would park the whole loop inside readline().
        if not event & select.POLLIN:
            if client_sock is not None and obj is client_sock:
                drop_client()
            continue
        if obj is sys.stdin:
            reply = respond(sys.stdin.readline())
            if reply:
                print(reply)
        elif server_sock is not None and obj is server_sock:
            accept_client()
        elif client_sock is not None and obj is client_sock:
            service_client()
