// nvreo: log in to one Reolink camera over Reolink's UID relay, stay logged in WITHOUT pulling video, and hand a
// viewer the camera's video the moment one connects. The camera bridge's helper: see ../README.md for the wire
// format and why this is a program of its own (it links neolink_core, AGPL-3.0-or-later, and so is AGPL too).
//
//   printf '%s\n' "$PASSWORD" | nvreo <UID> <port> [user=admin]
//
// The password is read from stdin and never printed. stderr: "<ms since start> <event> key=value ...";
// "ready" = logged in. It exits (1) when the camera or the relay drops the session: whoever runs it starts it
// again when it is next wanted. It never reconnects by itself: a session costs the camera's data plan.
//
// A viewer is a TCP connection to 127.0.0.1:<port>. Its first line (optional, 300 ms) is "sub" (default) or
// "main". It then gets frames, from the first keyframe on, until it hangs up; each frame is
//   kind u8 | microseconds u32 BE (the camera's clock, wraps) | length u32 BE | payload
//   kind: 0x01 H.264 keyframe, 0x00 H.264 other, 0x11 H.265 keyframe, 0x10 H.265 other (Annex-B access units),
//         0x20 AAC (ADTS)
// The camera's stream runs only while at least one viewer of it is connected.
//
// The SD card (README "The SD card"): the first line may instead be "time", "days sub <from> <to>",
// "files sub|main <from> <to>" (text frames, 0x30) or "play sub|main <from> <to>" (a recording's frames, with
// 0x31 before each keyframe: the camera's clock at it). <from>/<to> are YYYYMMDDHHMMSS on the camera's clock.
// 0x3f is a refusal. The camera sends one recording at a time.
//
// The battery (README "The battery"): "battery" gets one text frame, or 0x3f from a camera without one.
//
// Pan and tilt (README "Pan and tilt"): "ptz <left|right|up|down|leftUp|leftDown|rightUp|rightDown> <speed 1-64>"
// starts the camera turning, "ptz stop" stops it; the answer is one text frame "ok" (or 0x3f). THE CAMERA TURNS
// UNTIL IT IS TOLD TO STOP, so a turn is kept only while it is repeated: PTZ_KEEP_MS after the last "ptz <dir>"
// the helper sends the stop itself, and again before it exits on a signal.
//
// First-time setup (README "First-time setup", setup.rs): with "setup", "settings" or "check" in place of the
// port the helper does that one job and exits: no socket, no video.
//   printf '%s\n' "$NEW_PASSWORD" | nvreo <UID> setup

mod setup;

use neolink_core::bc_protocol::{
    BcCamera, BcCameraOpt, ConnectionProtocol, Credentials, DiscoveryMethods, StreamKind,
};
use neolink_core::bc::model::{MSG_ID_PTZ_CONTROL, MSG_ID_REC_DAYS, MSG_ID_REC_FILES_CLOSE, MSG_ID_REC_FILES_NEXT, MSG_ID_REC_FILES_OPEN};
use neolink_core::bcmedia::model::{BcMedia, VideoType};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};

const PING_SECS: u64 = 15; // an idle session with no request is dropped by the camera after about 30 s
const MSG_BATTERY: u32 = 253;
const PTZ_KEEP_MS: u64 = 1500; // a turn nobody repeats for this long is stopped by the helper
const PTZ_SEND_SECS: u64 = 5; // one move or stop: the camera's answer (measured: well under a second)
const PTZ_DIRS: [&str; 8] = ["left", "right", "up", "down", "leftUp", "leftDown", "rightUp", "rightDown"];

// The turn the camera was last told to make, and when it ends unless repeated. None: it is not turning (as far
// as this helper knows). Held across every move and stop sent, so a stop never overtakes the move before it.
struct Turn {
    dir: String,
    speed: u8,
    until: Instant,
}
type Turning = Arc<tokio::sync::Mutex<Option<Turn>>>;

// "ptz <dir> <speed>" or "ptz stop" -> (the camera's command, its speed); None when it is neither.
fn ptz_words(words: &[&str]) -> Option<(String, u8)> {
    match (words.get(1).copied(), words.get(2).copied(), words.len()) {
        (Some("stop"), None, 2) => Some(("stop".to_string(), 1)),
        (Some(d), Some(n), 3) if PTZ_DIRS.contains(&d) => {
            let speed = n.parse::<u8>().ok().filter(|v| (1..=64).contains(v) && n.bytes().all(|b| b.is_ascii_digit()) && !n.starts_with('0'))?;
            Some((d.to_string(), speed))
        }
        _ => None,
    }
}

async fn ptz_send(camera: &BcCamera, cmd: &str, speed: u8) -> Result<(), String> {
    let body = format!(
        "{XML}<body><PtzControl version=\"1.1\"><channelId>0</channelId><speed>{speed}</speed><command>{cmd}</command></PtzControl></body>"
    );
    match tokio::time::timeout(Duration::from_secs(PTZ_SEND_SECS), camera.raw_request(MSG_ID_PTZ_CONTROL, Some(body.into_bytes()))).await {
        Ok(Ok((200, _))) => Ok(()),
        Ok(Ok((code, _))) => Err(format!("code={}", code)),
        Ok(Err(e)) => Err(format!("error={:?}", e)),
        Err(_) => Err("timeout".to_string()),
    }
}

// Stop the camera, trying a few times; the turn is forgotten only once the camera took the stop.
async fn ptz_stop(t0: Instant, camera: &BcCamera, turn: &mut Option<Turn>, why: &str) -> Result<(), String> {
    let mut last = Ok(());
    for _ in 0..3 {
        last = ptz_send(camera, "stop", 1).await;
        if last.is_ok() {
            *turn = None;
            break;
        }
    }
    log(t0, &format!("ptz_stop why={} ok={}", why, last.is_ok()));
    last
}

async fn ptz(t0: Instant, n: u32, camera: &BcCamera, turning: &Turning, words: &[&str], wr: &mut OwnedWriteHalf) {
    let Some((cmd, speed)) = ptz_words(words) else {
        put(wr, 0x3f, 0, b"bad_request").await;
        return;
    };
    let mut turn = turning.lock().await;
    let done = if cmd == "stop" {
        // always sent, whatever this helper believes: stopping is the safe direction
        let r = ptz_stop(t0, camera, &mut turn, "asked").await;
        if r.is_err() && turn.is_some() {
            // the watcher tries again at once
            if let Some(t) = turn.as_mut() {
                t.until = Instant::now();
            }
        }
        r
    } else {
        let until = Instant::now() + Duration::from_millis(PTZ_KEEP_MS);
        match turn.as_mut() {
            // the same turn again: it is kept, and the camera hears nothing (it is still turning)
            Some(t) if t.dir == cmd && t.speed == speed => {
                t.until = until;
                Ok(())
            }
            _ => {
                log(t0, &format!("ptz n={} dir={} speed={}", n, cmd, speed));
                // remembered BEFORE it is sent: if the answer is lost the camera may be turning all the same
                *turn = Some(Turn { dir: cmd.clone(), speed, until });
                let r = ptz_send(camera, &cmd, speed).await;
                if let Some(t) = turn.as_mut() {
                    if r.is_ok() {
                        // counted from the camera's answer (about a second on a cell link)
                        t.until = Instant::now() + Duration::from_millis(PTZ_KEEP_MS);
                    } else {
                        // unsure whether the camera turns: the watcher stops it now, and no repeat keeps it
                        // (a repeat of this move is sent to the camera again)
                        t.dir.clear();
                        t.until = Instant::now();
                    }
                }
                r
            }
        }
    };
    drop(turn);
    match done {
        Ok(()) => put(wr, 0x30, 0, b"ok").await,
        Err(e) => put(wr, 0x3f, 0, e.as_bytes()).await,
    };
}

fn log(t0: Instant, what: &str) {
    eprintln!("{} {}", t0.elapsed().as_millis(), what);
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let port: Option<u16> = args.get(2).and_then(|p| p.parse().ok());
    let job = args.get(2).map(|j| j.as_str()).filter(|j| ["setup", "settings", "check", "format-card"].contains(j));
    // A job's words after it: [user] (not for "setup": always admin, the only user a factory-fresh camera has),
    // then name=<text> zone=<seconds west of UTC> dst=us|off date=mdy|dmy|ymd turn=180|0 in any order (setup.rs `wants`).
    let rest: &[String] = if args.len() > 3 { &args[3..] } else { &[] };
    let has_user = job.is_some() && job != Some("setup") && rest.first().is_some_and(|w| !w.contains('='));
    let want = if job.is_some() { setup::wants(&rest[usize::from(has_user)..]) } else { Ok(setup::Want::default()) };
    let bad = match job {
        None => args.len() < 3 || args.len() > 4 || port.is_none(),
        // erasing a card takes no wishes: the user at most
        Some("format-card") => rest.len() > usize::from(has_user),
        Some(_) => want.is_err(),
    };
    if bad {
        if let Err(why) = &want {
            eprintln!("{}", why);
        }
        eprintln!("usage: printf '%s\\n' \"$PASSWORD\" | nvreo <UID> <port> [user]");
        eprintln!("       printf '%s\\n' \"$NEW_PASSWORD\" | nvreo <UID> setup [name=<text>] [zone=<seconds west of UTC>] [dst=us|off] [date=mdy|dmy|ymd] [turn=180|0]");
        eprintln!("       printf '%s\\n' \"$PASSWORD\" | nvreo <UID> settings|check [user] [name=...] [zone=...] [dst=...] [date=...] [turn=...]");
        eprintln!("       printf '%s\\n' \"$PASSWORD\" | nvreo <UID> format-card [user]      ERASES the camera's SD card");
        std::process::exit(2);
    }
    let mut want = want.unwrap_or_default();
    want.now = Some(setup::utc_now);
    // The cheap idle (neolink-core-idle.patch reads these): acknowledge when there is something to acknowledge
    // or every 5 s, a heartbeat every 5 s, and 65 s without a packet before the session counts as lost. Set
    // before any thread exists.
    for (k, v) in [("NV_BC_ACK_IDLE_MS", "5000"), ("NV_BC_HB_MS", "5000"), ("NV_BC_RECV_TIMEOUT_S", "65")] {
        if std::env::var_os(k).is_none() {
            std::env::set_var(k, v);
        }
    }
    // the UID goes into the camera's XML as it is: letters and digits only
    if args[1].is_empty() || args[1].len() > 32 || !args[1].bytes().all(|b| b.is_ascii_alphanumeric()) {
        eprintln!("the UID is letters and digits");
        std::process::exit(2);
    }
    let user = if job.is_none() || has_user { args.get(3).cloned() } else { None }.unwrap_or_else(|| "admin".to_string());
    let mut password = String::new();
    if std::io::stdin().read_line(&mut password).is_err() {
        eprintln!("no password on stdin");
        std::process::exit(2);
    }
    // a setup job takes a whole line only: a line cut off before its end must never become a camera's password
    if job.is_some() && !password.ends_with('\n') {
        eprintln!("no whole password line on stdin");
        std::process::exit(2);
    }
    let password = password.trim_end_matches(['\r', '\n']).to_string();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().expect("runtime");
    if let Some(job) = job {
        let t0 = Instant::now();
        let uid = args[1].clone();
        let dial = move |user: &str, password: Option<String>| camera_opt(&uid, user, password);
        let say = move |line: &str| log(t0, line);
        let code = rt.block_on(async {
            match job {
                "setup" => setup::setup(&dial, &say, &password, &want).await,
                "format-card" => setup::format_card(&dial, &say, &user, &password).await,
                _ => setup::review(&dial, &say, &user, &password, job == "settings", &want).await,
            }
        });
        std::process::exit(code);
    }
    rt.block_on(run(args[1].clone(), port.unwrap_or(0), user, password));
}

// The camera, found by its UID through the relay (the only road to one on a SIM). Never an address or TCP here:
// the library's TCP check sends a login of its own (a wrong one) on every connect.
fn camera_opt(uid: &str, user: &str, password: Option<String>) -> BcCameraOpt {
    BcCameraOpt {
        name: "cam".to_string(),
        channel_id: 0,
        addrs: vec![],
        uid: Some(uid.to_string()),
        port: None,
        protocol: ConnectionProtocol::Udp,
        discovery: DiscoveryMethods::Cellular,
        max_discovery_retries: 30,
        credentials: Credentials { username: user.to_string(), password },
        debug: false,
    }
}

async fn run(uid: String, port: u16, user: String, password: String) {
    let t0 = Instant::now();
    // bind first: a port in use must fail before the camera is touched
    let listener = match TcpListener::bind(("127.0.0.1", port)).await {
        Ok(l) => l,
        Err(e) => {
            log(t0, &format!("bind_failed err={:?}", e.kind()));
            std::process::exit(1);
        }
    };
    let opt = camera_opt(&uid, &user, Some(password));
    let camera = match BcCamera::new(&opt).await {
        Ok(c) => c,
        Err(e) => {
            log(t0, &format!("connect_failed err={:?}", e));
            std::process::exit(1);
        }
    };
    log(t0, "connected");
    if let Err(e) = camera.login().await {
        log(t0, &format!("login_failed err={:?}", e));
        std::process::exit(1);
    }
    log(t0, "asks battery"); // what this version answers beyond 0.5.0's words (an older one starts video for it)
    log(t0, "ready");
    let camera = Arc::new(camera);
    let uid = Arc::new(uid);
    // The camera sends one recording at a time (a second download stalls the first): plays take turns.
    let card = Arc::new(tokio::sync::Mutex::new(()));
    let turning: Turning = Arc::new(tokio::sync::Mutex::new(None));

    // A turn nobody repeated is stopped here (the page went away, the bridge died, a repeat was lost).
    let (watch_cam, watch_turn) = (camera.clone(), turning.clone());
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(200));
        loop {
            tick.tick().await;
            let mut turn = watch_turn.lock().await;
            if matches!(turn.as_ref(), Some(t) if Instant::now() >= t.until) {
                let _ = ptz_stop(t0, &watch_cam, &mut turn, "not_repeated").await;
            }
        }
    });
    // Told to go (the bridge stops a helper with SIGTERM): a camera still turning is stopped first.
    let (term_cam, term_turn) = (camera.clone(), turning.clone());
    tokio::spawn(async move {
        let Ok(mut term) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) else { return };
        term.recv().await;
        let mut turn = term_turn.lock().await;
        if turn.is_some() {
            let _ = ptz_stop(t0, &term_cam, &mut turn, "exit").await;
        }
        std::process::exit(0);
    });

    let pinger = camera.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(PING_SECS));
        let mut failed = 0;
        loop {
            tick.tick().await;
            match tokio::time::timeout(Duration::from_secs(10), pinger.ping()).await {
                Ok(Ok(())) => failed = 0,
                _ => {
                    failed += 1;
                    log(t0, &format!("ping_failed n={}", failed));
                    if failed >= 3 {
                        log(t0, "camera_gone err=no_ping_reply");
                        std::process::exit(1);
                    }
                }
            }
        }
    });

    let mut n = 0u32;
    loop {
        tokio::select! {
            r = camera.join() => {
                log(t0, &format!("camera_gone err={:?}", r.err()));
                std::process::exit(1);
            }
            a = listener.accept() => {
                let Ok((sock, _)) = a else { continue };
                n += 1;
                let cam = camera.clone();
                let uid = uid.clone();
                let card = card.clone();
                let turning = turning.clone();
                tokio::spawn(async move { viewer(t0, n, cam, uid, card, turning, sock).await });
            }
        }
    }
}

// One frame on a viewer's socket.
async fn put(wr: &mut OwnedWriteHalf, code: u8, micros: u32, data: &[u8]) -> bool {
    let mut head = [0u8; 9];
    head[0] = code;
    head[1..5].copy_from_slice(&micros.to_be_bytes());
    head[5..9].copy_from_slice(&(data.len() as u32).to_be_bytes());
    // a viewer that takes nothing for 10 s is let go: nothing here may wait on it without a limit
    let write = async { wr.write_all(&head).await.is_ok() && wr.write_all(data).await.is_ok() };
    tokio::time::timeout(Duration::from_secs(10), write).await.unwrap_or(false)
}

// "YYYYMMDDHHMMSS" (the camera's own clock) as the protocol's <tag> block.
fn when(tag: &str, t: &str) -> Option<String> {
    if t.len() != 14 || !t.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n = |a: usize, b: usize| t[a..b].parse::<u32>().unwrap_or(0);
    if !(1..=12).contains(&n(4, 6)) || !(1..=31).contains(&n(6, 8)) || n(8, 10) > 23 || n(10, 12) > 59 || n(12, 14) > 59 {
        return None;
    }
    Some(format!(
        "<{tag}><year>{}</year><month>{}</month><day>{}</day><hour>{}</hour><minute>{}</minute><second>{}</second></{tag}>",
        n(0, 4),
        n(4, 6),
        n(6, 8),
        n(8, 10),
        n(10, 12),
        n(12, 14)
    ))
}

fn range(words: &[&str]) -> Option<String> {
    let a = words.get(2).and_then(|t| when("startTime", t))?;
    let b = words.get(3).and_then(|t| when("endTime", t))?;
    Some(format!("{}{}", a, b))
}

fn stream_name(words: &[&str]) -> &'static str {
    if words.get(1) == Some(&"main") {
        "mainStream"
    } else {
        "subStream"
    }
}

// Does this page of the camera's file list name a file? (<FileInfo>, not the <FileInfoList> around it)
fn has_files(xml: &[u8]) -> bool {
    let text = String::from_utf8_lossy(xml);
    text.contains("<FileInfo>") || text.contains("<FileInfo ")
}

const XML: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" ?>\n";
const RECORD_TYPES: &str = "manual, sched, io, md, people, face, vehicle, dog_cat, visitor, other, package, crossline, intrusion, loitering, legacy, loss";

// What the SD card holds, and the camera's clock. Each reply is one text frame (0x30); a refusal is 0x3f.
async fn ask(t0: Instant, n: u32, camera: &BcCamera, uid: &str, words: &[&str], wr: &mut OwnedWriteHalf) {
    log(t0, &format!("ask n={} what={}", n, words[0]));
    match (words[0], range(words)) {
        ("time", _) => {
            // The camera gives its wall clock and how far west of UTC its zone is, in seconds (18000 = UTC-5).
            // local = the wall clock as if it were UTC, in seconds; UTC = local + west. In daylight-saving time
            // the wall clock is an hour ahead of the zone, so west is then an hour less (setup::clock_to_utc).
            match camera.raw_request(setup::MSG_GENERAL_GET, None).await {
                Ok((200, Some(xml))) => match setup::clock_to_utc(&String::from_utf8_lossy(&xml)) {
                    Some((local, west)) => put(wr, 0x30, 0, format!("local={} west={}", local, west).as_bytes()).await,
                    None => put(wr, 0x3f, 0, b"code=200 no_clock").await,
                },
                Ok((code, _)) => put(wr, 0x3f, 0, format!("code={}", code).as_bytes()).await,
                Err(e) => put(wr, 0x3f, 0, format!("error={:?}", e).as_bytes()).await,
            };
        }
        ("battery", _) => {
            match camera.raw_request(MSG_BATTERY, None).await {
                Ok((200, Some(xml))) => match setup::battery_line(&String::from_utf8_lossy(&xml)) {
                    Some(line) => put(wr, 0x30, 0, line.as_bytes()).await,
                    None => put(wr, 0x3f, 0, b"code=200 no_battery").await,
                },
                Ok((code, _)) => put(wr, 0x3f, 0, format!("code={}", code).as_bytes()).await,
                Err(e) => put(wr, 0x3f, 0, format!("error={:?}", e).as_bytes()).await,
            };
        }
        ("days", Some(range)) => {
            let body = format!(
                "{XML}<body><DayRecords version=\"1.1\">{range}<DayRecordList><DayRecord><index>0</index><channelId>0</channelId><uid>{uid}</uid></DayRecord></DayRecordList></DayRecords></body>"
            );
            match camera.raw_request(MSG_ID_REC_DAYS, Some(body.into_bytes())).await {
                Ok((200, Some(xml))) => put(wr, 0x30, 0, &xml).await,
                Ok((code, _)) => put(wr, 0x3f, 0, format!("code={}", code).as_bytes()).await,
                Err(e) => put(wr, 0x3f, 0, format!("error={:?}", e).as_bytes()).await,
            };
        }
        ("files", Some(range)) => {
            let stream = stream_name(words);
            let open = format!(
                "{XML}<body><FileInfoList version=\"1.1\"><FileInfo><uid>{uid}</uid><searchAITrack>1</searchAITrack><channelId>0</channelId><logicChnBitmap>255</logicChnBitmap><streamType>{stream}</streamType><recordType>{RECORD_TYPES}</recordType>{range}</FileInfo></FileInfoList></body>"
            );
            let handle = match camera.raw_request(MSG_ID_REC_FILES_OPEN, Some(open.into_bytes())).await {
                Ok((200, Some(xml))) => {
                    let text = String::from_utf8_lossy(&xml).to_string();
                    let found = text.split("<handle>").nth(1).and_then(|r| r.split("</handle>").next()).map(|h| h.trim().to_string());
                    match found {
                        Some(h) if !h.is_empty() && h.bytes().all(|b| b.is_ascii_digit() || b == b'-') => h,
                        _ => {
                            put(wr, 0x3f, 0, b"code=200 no_handle").await;
                            return;
                        }
                    }
                }
                Ok((code, _)) => {
                    put(wr, 0x3f, 0, format!("code={}", code).as_bytes()).await;
                    return;
                }
                Err(e) => {
                    put(wr, 0x3f, 0, format!("error={:?}", e).as_bytes()).await;
                    return;
                }
            };
            let page = format!(
                "{XML}<body><FileInfoList version=\"1.1\"><FileInfo><channelId>0</channelId><uid>{uid}</uid><searchAITrack>1</searchAITrack><handle>{handle}</handle></FileInfo></FileInfoList></body>"
            );
            for _ in 0..100 {
                match camera.raw_request(MSG_ID_REC_FILES_NEXT, Some(page.clone().into_bytes())).await {
                    Ok((200, Some(xml))) if has_files(&xml) => {
                        if !put(wr, 0x30, 0, &xml).await {
                            break;
                        }
                    }
                    _ => break, // a page with no files, or a refusal, ends the list
                }
            }
            // always close: the camera allows only a few open searches
            let _ = camera.raw_request(MSG_ID_REC_FILES_CLOSE, Some(page.into_bytes())).await;
        }
        _ => {
            put(wr, 0x3f, 0, b"bad_request").await;
        }
    }
}

// Play a time range of a recording from the SD card: frames as for live, then the connection closes.
async fn play(t0: Instant, n: u32, camera: Arc<BcCamera>, uid: &str, words: &[&str], mut rd: BufReader<OwnedReadHalf>, mut wr: OwnedWriteHalf) {
    let t = Instant::now();
    let stream = stream_name(words);
    let Some(range) = range(words) else {
        put(&mut wr, 0x3f, 0, b"bad_request").await;
        return;
    };
    log(t0, &format!("play n={} stream={} from={} to={}", n, stream, words[2], words[3]));
    let sub = if stream == "subStream" { 1 } else { 0 };
    let body = format!(
        "{XML}<body><FileInfoList version=\"1.1\"><FileInfo><uid>{uid}</uid><logicChnBitmap>255</logicChnBitmap><channelId>0</channelId><supportSub>{sub}</supportSub><streamType>{stream}</streamType>{range}</FileInfo></FileInfoList></body>"
    );
    let (tx, mut rx) = tokio::sync::mpsc::channel(400);
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let cam = camera.clone();
    let mut job = tokio::spawn(async move { cam.download_recording(body.into_bytes(), tx, stop_rx).await });
    let (mut key, mut bytes, mut frames, mut sound) = (false, 0usize, 0u32, 0usize);
    let mut hangup = String::new();
    let mut left = false;
    loop {
        let media = tokio::select! {
            m = rx.recv() => match m {
                Some(m) => m,
                None => break, // the range is over (or the camera refused: the job says which)
            },
            _ = rd.read_line(&mut hangup) => {
                left = true;
                break;
            }
        };
        let (code, micros, data) = match media {
            BcMedia::Iframe(f) => {
                if !key {
                    key = true;
                    log(t0, &format!("keyframe n={} ms={} codec={:?} bytes={} time={:?}", n, t.elapsed().as_millis(), f.video_type, f.data.len(), f.time));
                }
                if let Some(at) = f.time {
                    // the camera's clock at this keyframe, in seconds
                    if !put(&mut wr, 0x31, 0, &at.to_be_bytes()).await {
                        left = true;
                        break;
                    }
                }
                (if matches!(f.video_type, VideoType::H265) { 0x11u8 } else { 0x01 }, f.microseconds, f.data)
            }
            BcMedia::Pframe(f) => {
                if !key {
                    continue;
                }
                (if matches!(f.video_type, VideoType::H265) { 0x10u8 } else { 0x00 }, f.microseconds, f.data)
            }
            BcMedia::Aac(a) => {
                if !key {
                    continue;
                }
                sound += a.data.len();
                (0x20u8, 0, a.data)
            }
            _ => continue,
        };
        if code != 0x20 {
            bytes += data.len();
            frames += 1;
        }
        if !put(&mut wr, code, micros, &data).await {
            left = true;
            break;
        }
    }
    drop(rx);
    if left {
        let _ = stop_tx.send(()); // the camera is told to stop sending
    }
    // the download ends by itself (it tells the camera to stop, 2 s at most); one that does not is ended here,
    // so the next play never starts beside it
    let code = match tokio::time::timeout(Duration::from_secs(8), &mut job).await {
        Ok(Ok(Ok(code))) => code,
        Ok(_) => 0,
        Err(_) => {
            job.abort();
            log(t0, &format!("play_stuck n={}", n));
            0
        }
    };
    if code != 200 && !left {
        put(&mut wr, 0x3f, 0, format!("code={}", code).as_bytes()).await;
    }
    log(
        t0,
        &format!("play_done n={} secs={:.1} frames={} bytes={} sound_bytes={} code={} left={}", n, t.elapsed().as_secs_f32(), frames, bytes, sound, code, left),
    );
}

async fn viewer(t0: Instant, n: u32, camera: Arc<BcCamera>, uid: Arc<String>, card: Arc<tokio::sync::Mutex<()>>, turning: Turning, sock: TcpStream) {
    let t = Instant::now();
    let _ = sock.set_nodelay(true);
    let (rd, mut wr) = sock.into_split();
    let mut rd = BufReader::new(rd);
    let mut line = String::new();
    let _ = tokio::time::timeout(Duration::from_millis(300), rd.read_line(&mut line)).await;
    let words: Vec<&str> = line.split_whitespace().collect();
    match words.first().copied() {
        Some("time") | Some("battery") | Some("days") | Some("files") => return ask(t0, n, &camera, &uid, &words, &mut wr).await,
        Some("ptz") => return ptz(t0, n, &camera, &turning, &words, &mut wr).await,
        Some("play") => {
            // waits for the play before it to have stopped at the camera; a caller that hangs up meanwhile
            // goes, and the camera is never asked
            let mut hangup = String::new();
            let _turn = tokio::select! {
                turn = card.lock() => turn,
                _ = rd.read_line(&mut hangup) => return,
            };
            return play(t0, n, camera, &uid, &words, rd, wr).await;
        }
        _ => {}
    }
    let kind = if line.trim() == "main" { StreamKind::Main } else { StreamKind::Sub };
    log(t0, &format!("viewer n={} stream={}", n, kind));
    let mut stream = match camera.start_video(kind, 0, false).await {
        Ok(s) => s,
        Err(e) => {
            log(t0, &format!("start_failed n={} err={:?}", n, e));
            return;
        }
    };
    let (mut key, mut bytes, mut frames, mut sound) = (false, 0usize, 0u32, 0usize);
    let mut hangup = String::new();
    loop {
        let media = tokio::select! {
            m = stream.get_data() => match m {
                Ok(Ok(m)) => m,
                Ok(Err(_)) => continue, // one unreadable packet
                Err(e) => {
                    log(t0, &format!("stream_ended n={} err={:?}", n, e));
                    break;
                }
            },
            // the viewer hung up (or said something: nothing is expected): stop now, not at the next frame
            _ = rd.read_line(&mut hangup) => break,
        };
        let (code, micros, data) = match media {
            BcMedia::Iframe(f) => {
                if !key {
                    key = true;
                    log(t0, &format!("keyframe n={} ms={} codec={:?} bytes={}", n, t.elapsed().as_millis(), f.video_type, f.data.len()));
                }
                (if matches!(f.video_type, VideoType::H265) { 0x11u8 } else { 0x01 }, f.microseconds, f.data)
            }
            BcMedia::Pframe(f) => {
                if !key {
                    continue; // nothing decodes before the first keyframe
                }
                (if matches!(f.video_type, VideoType::H265) { 0x10u8 } else { 0x00 }, f.microseconds, f.data)
            }
            BcMedia::Aac(a) => {
                if !key {
                    continue;
                }
                sound += a.data.len();
                (0x20u8, 0, a.data)
            }
            _ => continue, // stream info, ADPCM
        };
        if code != 0x20 {
            bytes += data.len();
            frames += 1;
        }
        if !put(&mut wr, code, micros, &data).await {
            break; // the viewer hung up
        }
    }
    let _ = stream.shutdown().await; // sends the camera its stop
    log(t0, &format!("viewer_done n={} secs={:.1} frames={} bytes={} sound_bytes={}", n, t.elapsed().as_secs_f32(), frames, bytes, sound));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_is_fourteen_digits_of_a_real_clock() {
        let got = when("startTime", "20261204085154").unwrap();
        assert_eq!(got, "<startTime><year>2026</year><month>12</month><day>4</day><hour>8</hour><minute>51</minute><second>54</second></startTime>");
        for bad in ["2026120408515", "202612040851540", "2026120408515x", "20261304085154", "20261200085154", "20261204245154", "20261204086054", "20261204085160", ""] {
            assert!(when("startTime", bad).is_none(), "{}", bad);
        }
        assert!(range(&["play", "sub", "20261204085154", "20261204085219"]).is_some());
        assert!(range(&["play", "sub", "20261204085154"]).is_none());
    }

    #[test]
    fn a_turn_is_a_known_direction_and_a_speed() {
        assert_eq!(ptz_words(&["ptz", "left", "10"]), Some(("left".to_string(), 10)));
        assert_eq!(ptz_words(&["ptz", "rightDown", "64"]), Some(("rightDown".to_string(), 64)));
        assert_eq!(ptz_words(&["ptz", "stop"]), Some(("stop".to_string(), 1)));
        for bad in [
            vec!["ptz"],
            vec!["ptz", "left"],
            vec!["ptz", "left", "0"],
            vec!["ptz", "left", "65"],
            vec!["ptz", "left", "010"],
            vec!["ptz", "left", "+5"],
            vec!["ptz", "left", "1x"],
            vec!["ptz", "stop", "1"],
            vec!["ptz", "LEFT", "10"],
            vec!["ptz", "left</command><command>x", "10"],
            vec!["ptz", "left", "10", "more"],
        ] {
            assert!(ptz_words(&bad).is_none(), "{:?}", bad);
        }
    }

    #[test]
    fn a_page_with_no_file_ends_the_list() {
        assert!(has_files(b"<body><FileInfoList version=\"1.1\"><FileInfo><name>a</name></FileInfo></FileInfoList></body>"));
        assert!(has_files(b"<FileInfoList><FileInfo version=\"1.1\"></FileInfo></FileInfoList>"));
        assert!(!has_files(b"<body><FileInfoList version=\"1.1\"></FileInfoList></body>"));
        assert_eq!(stream_name(&["files", "main"]), "mainStream");
        assert_eq!(stream_name(&["files"]), "subStream");
    }
}
