# nvreo: the camera bridge's helper

A small program that logs in to one Reolink camera through Reolink's UID relay (the only way to reach a Reolink
camera on a cellular SIM), stays logged in without pulling video, and hands the camera's video to a local viewer
the moment one connects. It does the protocol and nothing else: no RTSP, no transcoding, no storage.

It links `neolink_core` from [neolink](https://github.com/QuantumEntangledAndy/neolink) (AGPL-3.0-or-later) at a
pinned commit, with one patch (`neolink-core-idle.patch`: fewer packets while idle), so this program is
AGPL-3.0-or-later too and its source is public. Whatever runs it talks to it over stdin and a loopback socket and
is a separate program.

## Build

```sh
./build.sh patched        # clones neolink at the pinned commit, applies the patch, cargo build --release
```

`NVREO_TARGET=<dir>` says where the build goes. Needs cargo and git.

## Run

```sh
printf '%s\n' "$PASSWORD" | nvreo <UID> <port> [user=admin]
```

* The password is one line on stdin and is never printed.
* stderr, one line per event: `<ms since start> <event> key=value ...`. `connected` (the relay answered), `ready`
  (logged in), `viewer`, `keyframe`, `viewer_done`, and before a non-zero exit one of `bind_failed`,
  `connect_failed`, `login_failed`, `camera_gone`.
* It exits 1 when the session is lost and never reconnects by itself: an open session costs the camera's data
  plan (about 9 MB an hour with no video), so whoever runs it decides when it runs.
* While logged in it sends the camera one small request every 15 s; without one the camera ends the session after
  about 30 s.

## A viewer

A TCP connection to `127.0.0.1:<port>`. It may send one line within 300 ms: `sub` (the default, the camera's low
stream) or `main`. It then receives frames, starting at a keyframe, until it closes the connection:

```
kind (1 byte) | microseconds (u32, big endian: the camera's clock, wraps) | length (u32, big endian) | payload
```

| kind | payload |
|---|---|
| `0x01` | H.264 keyframe, an Annex-B access unit (SPS, PPS, IDR) |
| `0x00` | H.264 frame, Annex-B |
| `0x11`, `0x10` | H.265 keyframe, frame (the high stream) |
| `0x20` | AAC, one ADTS frame (microseconds is 0) |

The camera's stream starts when a viewer connects (about one round trip to the camera) and is stopped when the
viewer leaves. Each viewer connection is its own stream request: a program with several watchers should open one
connection and share it.
