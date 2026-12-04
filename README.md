# nvreo: the camera bridge's helper

A small program that logs in to one Reolink camera through Reolink's UID relay (the only way to reach a Reolink
camera on a cellular SIM), stays logged in without pulling video, and hands the camera's video to a local viewer
the moment one connects. It does the protocol and nothing else: no RTSP, no transcoding, no storage.

It links `neolink_core` from [neolink](https://github.com/QuantumEntangledAndy/neolink) (AGPL-3.0-or-later) at a
pinned commit, with two patches (`neolink-core-idle.patch`: fewer packets while idle;
`neolink-core-recordings.patch`: the SD card's recordings, below), so this program is AGPL-3.0-or-later too and
its source is public. Whatever runs it talks to it over stdin and a loopback socket and
is a separate program.

## Build

```sh
./build.sh patched        # clones neolink at the pinned commit, applies the patches, cargo build --release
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

## The SD card

Instead of `sub` or `main`, a connection's first line may ask about the camera's SD card. Times are
`YYYYMMDDHHMMSS` on the camera's own clock.

| first line | what comes back |
|---|---|
| `time` | one text frame (`0x30`): `local=<s> west=<s>`. `local` is the camera's wall clock as if it were UTC, in seconds; `west` is how far west of UTC the camera is set (18000 = UTC-5). UTC = local + west |
| `days sub <from> <to>` | one text frame: the camera's XML naming the days of that range that have recordings (`<dayType><index>`: 0 is the range's month's first day). Ask one calendar month at a time |
| `files sub\|main <from> <to>` | one text frame per page of the camera's file list (`<FileInfo>` with `startTime`, `endTime`, `recordType`), none when there is nothing. Ask within one day: a range across midnight returns nothing on some cameras |
| `play sub\|main <from> <to>` | the recording's frames, as for live, from the first keyframe at or after `<from>` to `<to>` or the end of the recording; before each keyframe a `0x31` frame holds the camera's clock at it (u32, big endian, seconds, as `local` above). Then the connection closes |

* `0x3f` is a refusal, with a short text: `code=400` from `play` means the card has nothing in that range.
* Hanging up during `play` tells the camera to stop sending.
* The camera sends one recording at a time: a second `play` waits for the first to have stopped.
* A recording arrives as fast as the camera's uplink carries it (measured on a cellular camera: 0.9 to 1.5
  times real time for the low stream), sound included; the reader paces it.
* In the library these are message 142 (days), 14, 15, 16 (the file search), 143 and 144 (download a time range,
  stop). `neolink-core-recordings.patch` adds them, passes their XML through untyped, and fixes the library's
  reading of a partly encrypted media message (it cut the payload at the encrypted length, which loses most of
  every downloaded frame).

## Pan and tilt

A connection whose first line is one of these gets one text frame (`0x30`, `ok`) or a refusal (`0x3f`), then closes:

    ptz <left|right|up|down|leftUp|leftDown|rightUp|rightDown> <speed 1-64>
    ptz stop

The camera turns from a move until it is told to stop: it has no timeout of its own. So a turn lasts only while it
is repeated. The same move again within 1.5 s keeps it going (the camera hears nothing more); 1.5 s after the last
one the helper sends the stop itself, three tries. It also stops a turning camera before it exits on SIGTERM.
`ptz stop` is always sent to the camera, whatever the helper believes. A move or stop takes about a second on a
cellular link and a few hundred bytes; it needs no video.

