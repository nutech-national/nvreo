# nvreo: the camera bridge's helper

A small program that logs in to one Reolink camera through Reolink's UID relay (the only way to reach a Reolink
camera on a cellular SIM), stays logged in without pulling video, and hands the camera's video to a local viewer
the moment one connects. It does the protocol and nothing else: no RTSP, no transcoding, no storage.

It links `neolink_core` from [neolink](https://github.com/QuantumEntangledAndy/neolink) (AGPL-3.0-or-later) at a
pinned commit, with three patches (`neolink-core-idle.patch`: fewer packets while idle;
`neolink-core-recordings.patch`: the SD card's recordings, below; `neolink-core-settings.patch`: the settings
"First-time setup" reads, the encoder's among them), so this program is AGPL-3.0-or-later too and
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
| `time` | one text frame (`0x30`): `local=<s> west=<s>` (out of message 104; while the camera is in daylight-saving time `west` is an hour less than its zone's, so the sum is UTC all year). `local` is the camera's wall clock as if it were UTC, in seconds; `west` is how far west of UTC the camera is set (18000 = UTC-5). UTC = local + west |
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

## The battery

A connection whose first line is `battery` gets one text frame (`0x30`), or a refusal (`0x3f`) from a camera that has
none (message 253):

    percent=100 charge=none adapter=none low=0 mv=8272 ma=-238 temp=18

`charge` (none, charging, chargeComplete) and `adapter` (none, adapter, solarPanel) are the camera's own words;
`ma` is below zero while the battery is being used. A helper that answers this says `asks battery` before `ready`:
an older one takes the word for a viewer and starts the video.

## Pan and tilt

A connection whose first line is one of these gets one text frame (`0x30`, `ok`) or a refusal (`0x3f`), then closes:

    ptz <left|right|up|down|leftUp|leftDown|rightUp|rightDown> <speed 1-64>
    ptz stop

The camera turns from a move until it is told to stop: it has no timeout of its own. So a turn lasts only while it
is repeated. The same move again within 1.5 s keeps it going (the camera hears nothing more); 1.5 s after the last
one the helper sends the stop itself, three tries. It also stops a turning camera before it exits on SIGTERM.
`ptz stop` is always sent to the camera, whatever the helper believes. A move or stop takes about a second on a
cellular link and a few hundred bytes; it needs no video.

## First-time setup

With a word in place of the port the helper does one job and exits: no socket, no video.

```sh
printf '%s\n' "$NEW_PASSWORD" | nvreo <UID> setup            # a factory-fresh camera
printf '%s\n' "$PASSWORD"     | nvreo <UID> settings [user]  # a camera that is set up: the settings only
printf '%s\n' "$PASSWORD"     | nvreo <UID> check [user]     # reads only
```

After those words, in any order and each optional: `name=<text>` (the camera's name: the device's and the one
drawn on its picture; 1 to 31 letters, digits, spaces and `-_.`), `zone=<seconds west of UTC>` (18000 = UTC-5:
west is positive, as the camera counts), `dst=us|off` (the United States' daylight-saving rule, or none) and
`date=mdy|dmy|ymd` (the date on the picture) and
`turn=180|0` (the picture turned in the camera, for one that hangs upside down: the camera draws the time and its
name after the turn). What is not named is left as the camera has it.

A factory-fresh Reolink camera has the user `admin` with an empty password, and nothing in the protocol says "not
set up yet" except that this login is accepted.

* **`setup`** logs in as `admin` with the empty password, **once**. A camera that refuses it has a password
  already: it is left alone (`setup_refused why=has_password`, exit 3; no second try, no other message). Otherwise
  it reads the users (message 58), writes `admin` back with the new password (59, `userSetState` `modify`), ends
  the session and **logs in again with the new password: only that counts** (`password_set verified=1`). The
  library does not wait for the camera's answer to the write, so the write alone proves nothing; when the new login
  is refused the helper says `setup_failed step=verify ... state=unknown`, exits 1 and touches no setting. Run
  `setup` again to find out: a camera that now refuses the empty password took the new one. A camera that answers
  the write with a refusal is left there (`setup_failed step=password why=refused`), with no login after it. The
  session is ended without the protocol's logout, which would send a password again.
* **The settings**, each read first and written only when it differs, then read again: recording on (81, written
  with 82), the FTP upload off (70, 71) and email off (217, 216). One line each:
  `setting name=record enable=1 wanted=1 changed=1`. Only the setting's own `<enable>` counts, never a schedule
  entry's. A setting the camera refuses to read (`unread=1 code=...`: a battery model may have no record
  schedule) is skipped. One that gets no answer or an answer in an unknown shape (`read_failed=1`), or that does
  not keep the write (`write_failed=1`), makes the exit code 4: the session ending early is never "done".
* **The low stream** (message 56, written with 57: the camera's own XML back with two numbers changed) is set to
  10 frames a second and 192 kbit/s, what a metered SIM can carry; the high stream is left as it is.
  `stream name=sub size=896x512 frame=10 kbit=192 ... changed=1`. A camera takes only the values its own menu
  offers: when it keeps others the line says `write_failed=1` with what it holds (exit 4).
* **The clock, the zone and the name** come from the camera's general settings (message 104, written with 105:
  its own XML back with fields changed) and its daylight-saving rule (106, 107, written first: the camera then says
  itself whether its wall clock is an hour ahead). A clock more than 5 s from the caller's is set, asked or not.
  `dst enable=1 us_rule=1 wanted=us changed=1`,
  `clock west=18000 off_secs=-1 date="MDY" wanted_west=18000 wanted_date=MDY changed=1`,
  `name device="..." wanted="..." changed=1`. The name drawn on the picture is message 44 (written with 45),
  `name_on_picture is="..."`; a camera may change it by itself when its device name changes.
* **The picture's turn** (message 26, written with 25: the camera's own XML back with `mirror` and `flip` changed):
  `turn mirror=1 flip=1 wanted=180 changed=1`. Nothing is written without `turn=`.
* **The lock after wrong logins** is in the same general settings: `setting name=lockout enable=1 tries=10
  secs=300 wanted=1 changed=0`. It is turned on when it is off; `unknown=1` is a camera that does not say.
* **`nvreo <UID> format-card [user]`** is a job of its own and ERASES the camera's SD card (message 103, a quick
  format). It is done when the camera said yes and the card reads formatted, mounted and at least four fifths
  free; a camera can go on telling the session that asked the card's old figure, so after 180 s of that one new
  login asks again (`format_recheck`). With no answer and no change it ends `format_failed
  why=no_answer_state_unknown`.
* **The SD card** is otherwise said and never changed (message 102): `card present=1 format=1 mount=1 size_mb=... free_mb=...`.
  A card with no free space that lists no recordings is full of something else, and the camera records nothing.
* **The password** is one whole line on stdin (a line cut off before its newline is refused), never an argument
  and never printed: 8 to 31 characters (31 is the
  protocol's field) of letters, digits and `-_.!@#$%^*+=`, with a letter and a digit.
* Exit codes: 0 done, 1 failed, 2 usage, 3 the camera already has a password, 4 a setting was not written.
* **Tests** (`./build.sh patched test`) run against a fake camera: loopback TCP, the protocol's framing. All
  three commands have also run against a real cellular camera through the relay, `setup` on one fresh from a
  factory reset: the empty-password login and message 59 worked there as they are reported to on a LAN.
