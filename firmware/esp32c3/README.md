# ESP32-C3 Traffic Lamp Firmware

MicroPython firmware for the vendor "Mini_Traffic_Light" board (ESP32-C3
SuperMini, native USB Serial/JTAG). Pairs with the host-side
`esp32-serial` driver (`SIGNAL_LIGHT_DRIVER=esp32-serial`).

## Wiring facts (verified 2026-07 on real hardware)

| Channel | Pin    | Polarity              |
|---------|--------|-----------------------|
| Red     | GPIO1  | active LOW (low lit)  |
| Yellow  | GPIO2  | active LOW (low lit)  |
| Green   | GPIO3  | active LOW (low lit)  |

Note the polarity: the vendor docs claim active HIGH, which is wrong for
this board. Always verify with a lamp test sequence after flashing —
one unit also shipped with a dead green LED (exchanged under warranty),
so never assume the vendor description matches your unit.

## Serial protocol (115200-agnostic USB CDC, line-based)

- `R<0-100>Y<0-100>G<0-100>` — absolute brightness percent per channel,
  idempotent, e.g. `R100Y0G0`. Tokens are order-independent and optional.
- `PING` — answers `PONG <version>`.
- Replies: `OK` (something applied) / `ERR` (nothing applied).
- Power-on self test: red, yellow, green each 300 ms.

Brightness uses the LEDC hardware PWM (1 kHz), so host-side timing is
never needed and the `ACTIVE_LOW` inversion lives entirely on the board.

## Flashing

```bash
# One-time: flash MicroPython (ESP32_GENERIC_C3), then deploy main.py
esptool --chip esp32c3 --port /dev/cu.usbmodem* erase-flash
esptool --chip esp32c3 --port /dev/cu.usbmodem* write-flash -z 0x0 ESP32_GENERIC_C3-*.bin
mpremote connect /dev/cu.usbmodem* fs cp firmware/esp32c3/main.py :main.py
mpremote connect /dev/cu.usbmodem* reset
```

The factory firmware (Arduino-based, WiFi AP `Mini_Traffic_Light_2F90`
with a web dashboard; silent on the serial port) was backed up before
the first flash and can be restored with
`esptool write-flash 0x0 <backup>.bin`.
