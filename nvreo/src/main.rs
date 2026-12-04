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

use neolink_core::bc_protocol::{
    BcCamera, BcCameraOpt, ConnectionProtocol, Credentials, DiscoveryMethods, StreamKind,
};
use neolink_core::bcmedia::model::{BcMedia, VideoType};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

const PING_SECS: u64 = 15; // an idle session with no request is dropped by the camera after about 30 s

fn log(t0: Instant, what: &str) {
    eprintln!("{} {}", t0.elapsed().as_millis(), what);
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let port: Option<u16> = args.get(2).and_then(|p| p.parse().ok());
    if args.len() < 3 || args.len() > 4 || port.is_none() {
        eprintln!("usage: printf '%s\\n' \"$PASSWORD\" | nvreo <UID> <port> [user]");
        std::process::exit(2);
    }
    // The cheap idle (neolink-core-idle.patch reads these): acknowledge when there is something to acknowledge
    // or every 5 s, a heartbeat every 5 s, and 65 s without a packet before the session counts as lost. Set
    // before any thread exists.
    for (k, v) in [("NV_BC_ACK_IDLE_MS", "5000"), ("NV_BC_HB_MS", "5000"), ("NV_BC_RECV_TIMEOUT_S", "65")] {
        if std::env::var_os(k).is_none() {
            std::env::set_var(k, v);
        }
    }
    let user = args.get(3).cloned().unwrap_or_else(|| "admin".to_string());
    let mut password = String::new();
    if std::io::stdin().read_line(&mut password).is_err() {
        eprintln!("no password on stdin");
        std::process::exit(2);
    }
    let password = password.trim_end_matches(['\r', '\n']).to_string();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().expect("runtime");
    rt.block_on(run(args[1].clone(), port.unwrap_or(0), user, password));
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
    let opt = BcCameraOpt {
        name: "cam".to_string(),
        channel_id: 0,
        addrs: vec![],
        uid: Some(uid),
        port: None,
        protocol: ConnectionProtocol::Udp,
        discovery: DiscoveryMethods::Cellular,
        max_discovery_retries: 30,
        credentials: Credentials { username: user, password: Some(password) },
        debug: false,
    };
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
    log(t0, "ready");
    let camera = Arc::new(camera);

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
                tokio::spawn(async move { viewer(t0, n, cam, sock).await });
            }
        }
    }
}

async fn viewer(t0: Instant, n: u32, camera: Arc<BcCamera>, sock: TcpStream) {
    let t = Instant::now();
    let _ = sock.set_nodelay(true);
    let (rd, mut wr) = sock.into_split();
    let mut rd = BufReader::new(rd);
    let mut line = String::new();
    let _ = tokio::time::timeout(Duration::from_millis(300), rd.read_line(&mut line)).await;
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
        let mut head = [0u8; 9];
        head[0] = code;
        head[1..5].copy_from_slice(&micros.to_be_bytes());
        head[5..9].copy_from_slice(&(data.len() as u32).to_be_bytes());
        if wr.write_all(&head).await.is_err() || wr.write_all(&data).await.is_err() {
            break; // the viewer hung up
        }
    }
    let _ = stream.shutdown().await; // sends the camera its stop
    log(t0, &format!("viewer_done n={} secs={:.1} frames={} bytes={} sound_bytes={}", n, t.elapsed().as_secs_f32(), frames, bytes, sound));
}
