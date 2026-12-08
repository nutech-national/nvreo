// nvreo's first-time setup of a camera (README "First-time setup"): three commands that run once and exit.
//
//   printf '%s\n' "$NEW_PASSWORD" | nvreo <UID> setup            a factory-fresh camera
//   printf '%s\n' "$PASSWORD"     | nvreo <UID> settings [user]  a camera that is set up: the settings only
//   printf '%s\n' "$PASSWORD"     | nvreo <UID> check [user]     reads only
//
// A factory-fresh Reolink camera has the user "admin" with an empty password. `setup` logs in that way, ONCE,
// and does nothing at all to a camera that refuses it (it has a password: exit 3). Otherwise it writes admin's
// password (message 59) and then proves it with a new login: the library does not wait for the camera's answer
// to that write, so nothing but a login with the new password counts as "set". Then the settings: recording to
// the SD card on, FTP upload and email off, the low stream's frame rate and bitrate, each read first and written
// only when it differs.
//
// No password is ever part of an event, an error or an argument.

use neolink_core::bc_protocol::{BcCamera, BcCameraOpt};
use neolink_core::Error;
use std::time::Duration;

pub const EXIT_OK: i32 = 0;
pub const EXIT_FAILED: i32 = 1;
pub const EXIT_HAS_PASSWORD: i32 = 3; // `setup`: the camera refused the blank login and was left alone
pub const EXIT_SETTINGS: i32 = 4; // the password is set (or was), but a setting could not be written

const LOGIN_SECS: u64 = 60;
const STEP_SECS: u64 = 25;
const VERIFY_CONNECTS: u32 = 3; // finding the camera again for the proof: the relay can be slow right after a session
const PASSWORD_CHARS: &str = "-_.!@#$%^*+=";

/// Builds the camera to connect to for a user and a password (None: the blank one).
pub type Dial = dyn Fn(&str, Option<String>) -> BcCameraOpt + Send + Sync;
/// One event line (the caller adds the time and prints it).
pub type Say = dyn Fn(&str) + Send + Sync;

/// A setting of the camera: where it is read, where it is written, and the value it should have.
struct Knob {
    name: &'static str,
    read: u32,
    write: u32,
    want: &'static str,
    // true: write the camera's own XML back with <enable> changed; false: the short <Record> body
    echo: bool,
}

const KNOBS: [Knob; 3] = [
    Knob { name: "record", read: 81, write: 82, want: "1", echo: false },
    Knob { name: "ftp", read: 70, write: 71, want: "0", echo: true },
    Knob { name: "email", read: 217, write: 216, want: "0", echo: true },
];

// The low ("sub", Fluent) stream a cellular camera is watched on: what a metered SIM can carry.
const SUB_FRAME: &str = "10"; // frames a second
const SUB_KBIT: &str = "192"; // kbit/s
const MSG_ENC_GET: u32 = 56;
const MSG_ENC_SET: u32 = 57;

/// 8 to 31 characters (31: the protocol's own field) of letters, digits and a few signs. No quote, backslash,
/// space or XML character: the password goes into the camera's XML and into config files as it is.
pub fn password_ok(p: &str) -> Result<(), &'static str> {
    if p.len() < 8 {
        return Err("the password is shorter than 8 characters");
    }
    if p.len() > 31 {
        return Err("the password is longer than 31 characters");
    }
    if !p.bytes().all(|b| b.is_ascii_alphanumeric() || PASSWORD_CHARS.as_bytes().contains(&b)) {
        return Err("the password may hold letters, digits and -_.!@#$%^*+= only");
    }
    if !p.bytes().any(|b| b.is_ascii_alphabetic()) || !p.bytes().any(|b| b.is_ascii_digit()) {
        return Err("the password needs a letter and a digit");
    }
    Ok(())
}

/// The text of the first <name>...</name> in the XML.
#[cfg(test)]
pub fn tag<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    let (open, close) = (format!("<{}>", name), format!("</{}>", name));
    let from = xml.find(&open)? + open.len();
    let len = xml[from..].find(&close)?;
    Some(xml[from..from + len].trim())
}

/// Where the setting's own <enable> is: (start, length) of its text. Only an <enable> directly inside the
/// setting's element counts (body > setting > enable), never one of a schedule entry further in.
pub fn own_enable(xml: &str) -> Option<(usize, usize)> {
    let mut depth = 0i32;
    let mut at = 0usize;
    while let Some(lt) = xml[at..].find('<') {
        let from = at + lt;
        let end = from + xml[from..].find('>')?;
        let inner = &xml[from + 1..end];
        at = end + 1;
        if inner.starts_with('?') || inner.starts_with('!') || inner.ends_with('/') {
            continue;
        }
        if inner.starts_with('/') {
            depth -= 1;
            continue;
        }
        if depth == 2 && inner == "enable" {
            let len = xml[at..].find("</enable>")?;
            return Some((at, len));
        }
        depth += 1;
    }
    None
}

/// Where a field of the low stream is in the encoder settings (message 56): (start, length) of the text of
/// <name> inside <subStream>.
pub fn sub_field(xml: &str, name: &str) -> Option<(usize, usize)> {
    let from = xml.find("<subStream>")?;
    let end = from + xml[from..].find("</subStream>")?;
    let open = format!("<{}>", name);
    let at = from + xml[from..end].find(&open)? + open.len();
    let len = xml[at..end].find(&format!("</{}>", name))?;
    Some((at, len))
}

// The low stream's frame rate and bitrate: read; with `apply`, written when they differ and read again. Returns
// how many failed (0 or 1). A camera that refuses the read has no such setting.
async fn low_stream(camera: &BcCamera, say: &Say, apply: bool) -> u32 {
    async fn read(camera: &BcCamera) -> Result<String, u16> {
        match tokio::time::timeout(Duration::from_secs(STEP_SECS), camera.raw_request(MSG_ENC_GET, None)).await {
            Ok(Ok((200, Some(xml)))) => String::from_utf8(xml).map_err(|_| 200),
            Ok(Ok((code, _))) => Err(code),
            _ => Err(0),
        }
    }
    fn field(xml: &str, name: &str) -> Option<String> {
        let v = sub_field(xml, name).map(|(at, len)| xml[at..at + len].trim().to_string())?;
        // digits only (a size may also hold "*"): what is read here is printed
        (!v.is_empty() && v.len() <= 12 && v.bytes().all(|b| b.is_ascii_digit())).then_some(v)
    }
    let xml = match read(camera).await {
        Ok(xml) => xml,
        Err(code) if code != 0 && code != 200 => {
            say(&format!("stream name=sub unread=1 code={}", code));
            return 0;
        }
        Err(code) => {
            say(&format!("stream name=sub read_failed=1 code={}", code));
            return 1;
        }
    };
    let (Some(frame), Some(kbit)) = (field(&xml, "frame"), field(&xml, "bitRate")) else {
        say("stream name=sub read_failed=1 code=200");
        return 1;
    };
    let size = format!("{}x{}", field(&xml, "width").unwrap_or_default(), field(&xml, "height").unwrap_or_default());
    if (frame == SUB_FRAME && kbit == SUB_KBIT) || !apply {
        say(&format!("stream name=sub size={} frame={} kbit={} wanted_frame={} wanted_kbit={} changed=0", size, frame, kbit, SUB_FRAME, SUB_KBIT));
        return 0;
    }
    // the camera's own XML back, with the two numbers changed (the later field first: the earlier one's place holds)
    let mut body = xml.clone();
    let mut spots = [(sub_field(&xml, "frame"), SUB_FRAME), (sub_field(&xml, "bitRate"), SUB_KBIT)];
    spots.sort_by_key(|(spot, _)| std::cmp::Reverse(spot.map(|s| s.0)));
    for (spot, value) in spots {
        if let Some((at, len)) = spot {
            body.replace_range(at..at + len, value);
        }
    }
    let code = match tokio::time::timeout(Duration::from_secs(STEP_SECS), camera.raw_request(MSG_ENC_SET, Some(body.into_bytes()))).await {
        Ok(Ok((code, _))) => code,
        _ => 0,
    };
    let after = read(camera).await.ok();
    let (now_frame, now_kbit) = match after.as_deref() {
        Some(x) => (field(x, "frame").unwrap_or_default(), field(x, "bitRate").unwrap_or_default()),
        None => (String::new(), String::new()),
    };
    if code == 200 && now_frame == SUB_FRAME && now_kbit == SUB_KBIT {
        say(&format!("stream name=sub size={} frame={} kbit={} wanted_frame={} wanted_kbit={} changed=1", size, now_frame, now_kbit, SUB_FRAME, SUB_KBIT));
        0
    } else {
        // a camera takes only the values its own menu offers: what it holds now is said, not guessed
        say(&format!("stream name=sub write_failed=1 code={} frame={} kbit={} wanted_frame={} wanted_kbit={}", code, now_frame, now_kbit, SUB_FRAME, SUB_KBIT));
        1
    }
}

enum Open {
    In(BcCamera),
    Refused, // the camera answered and said no to this login
    Failed,  // no camera, or no answer
}

// Find the camera and log in, ONE login try (a wrong password counts towards the camera's lockout).
async fn open(dial: &Dial, say: &Say, user: &str, password: Option<String>, connects: u32) -> Open {
    let mut camera = None;
    for n in 1..=connects {
        match BcCamera::new(&dial(user, password.clone())).await {
            Ok(c) => {
                camera = Some(c);
                break;
            }
            Err(e) => {
                say(&format!("connect_failed try={} err={:?}", n, e));
                if n < connects {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            }
        }
    }
    let Some(camera) = camera else { return Open::Failed };
    say("connected");
    match tokio::time::timeout(Duration::from_secs(LOGIN_SECS), camera.login()).await {
        Ok(Ok(_)) => Open::In(camera),
        Ok(Err(Error::CameraLoginFail)) | Ok(Err(Error::AuthFailed)) => {
            close(&camera).await;
            Open::Refused
        }
        Ok(Err(e)) => {
            say(&format!("login_failed err={:?}", e));
            close(&camera).await;
            Open::Failed
        }
        Err(_) => {
            say("login_failed err=timeout");
            close(&camera).await;
            Open::Failed
        }
    }
}

// End the session. Never the protocol's logout: the library's sends the password again, and after the password
// was changed it would send the old one.
async fn close(camera: &BcCamera) {
    let _ = tokio::time::timeout(Duration::from_secs(5), camera.shutdown()).await;
}

enum Read {
    Is(String, String), // its <enable> ("0" or "1"), the camera's XML
    Refused(u16),       // the camera said no: this model has no such setting
    Lost(u16),          // no answer (0), or an answer in a shape this does not know (200): never written to
}

// What a setting is now.
async fn read_knob(camera: &BcCamera, knob: &Knob) -> Read {
    match tokio::time::timeout(Duration::from_secs(STEP_SECS), camera.raw_request(knob.read, None)).await {
        Ok(Ok((200, Some(xml)))) => {
            let Ok(text) = String::from_utf8(xml) else { return Read::Lost(200) };
            match own_enable(&text).map(|(from, len)| text[from..from + len].trim().to_string()) {
                Some(v) if v == "0" || v == "1" => Read::Is(v, text),
                _ => Read::Lost(200),
            }
        }
        Ok(Ok((200, None))) => Read::Lost(200),
        Ok(Ok((0, _))) => Read::Lost(0),
        Ok(Ok((code, _))) => Read::Refused(code),
        _ => Read::Lost(0),
    }
}

// Read every setting; with `apply`, write the ones that differ. Returns how many writes failed.
async fn settings(camera: &BcCamera, say: &Say, apply: bool) -> u32 {
    let mut failed = 0;
    for (i, knob) in KNOBS.iter().enumerate() {
        let (now, xml) = match read_knob(camera, knob).await {
            Read::Is(now, xml) => (now, xml),
            Read::Refused(code) => {
                // a model without this setting (a battery camera and the record schedule, say): not a failure
                say(&format!("setting name={} unread=1 code={}", knob.name, code));
                continue;
            }
            Read::Lost(code) => {
                // the session died, or the answer is not understood: the setting is NOT known to be right
                failed += 1;
                say(&format!("setting name={} read_failed=1 code={}", knob.name, code));
                if code == 0 {
                    // no answer at all: the session is gone, and each further ask would only wait out its time
                    failed += (KNOBS.len() - i - 1) as u32 + 1; // and the low stream
                    say("settings_stopped why=no_answer");
                    say("setting name=lockout unknown=1");
                    return failed;
                }
                continue;
            }
        };
        if now == knob.want || !apply {
            say(&format!("setting name={} enable={} wanted={} changed=0", knob.name, now, knob.want));
            continue;
        }
        let body = if knob.echo {
            let (from, len) = own_enable(&xml).unwrap_or((0, 0)); // there: read_knob found it
            format!("{}{}{}", &xml[..from], knob.want, &xml[from + len..])
        } else {
            format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\" ?>\n<body>\n<Record version=\"1.1\">\n<channelId>0</channelId>\n<enable>{}</enable>\n</Record>\n</body>\n",
                knob.want
            )
        };
        let wrote = tokio::time::timeout(Duration::from_secs(STEP_SECS), camera.raw_request(knob.write, Some(body.into_bytes()))).await;
        let code = match wrote {
            Ok(Ok((code, _))) => code,
            _ => 0,
        };
        // the write counts only when the camera then reads back as wanted
        let after = match read_knob(camera, knob).await {
            Read::Is(v, _) if code == 200 => Some(v),
            _ => None,
        };
        if after.as_deref() == Some(knob.want) {
            say(&format!("setting name={} enable={} wanted={} changed=1", knob.name, knob.want, knob.want));
        } else {
            failed += 1;
            say(&format!("setting name={} write_failed=1 code={} enable={}", knob.name, code, after.unwrap_or(now)));
        }
    }
    failed += low_stream(camera, say, apply).await;
    // No message of this protocol is known to read or set the illegal login lockout.
    say("setting name=lockout unknown=1");
    failed
}

/// `setup`: a factory-fresh camera gets admin's password and the settings. The exit code.
pub async fn setup(dial: &Dial, say: &Say, new_password: &str) -> i32 {
    if let Err(why) = password_ok(new_password) {
        say(&format!("setup_failed step=password why=\"{}\"", why));
        return EXIT_FAILED;
    }
    let camera = match open(dial, say, "admin", None, 1).await {
        Open::In(c) => c,
        Open::Refused => {
            // It has a password. Nothing more is tried, and nothing was changed.
            say("setup_refused why=has_password");
            return EXIT_HAS_PASSWORD;
        }
        Open::Failed => return EXIT_FAILED,
    };
    say("blank_login ok=1");
    let users = tokio::time::timeout(Duration::from_secs(STEP_SECS), camera.get_users()).await;
    let names: Vec<String> = match users {
        Ok(Ok(list)) => list.user_list.unwrap_or_default().into_iter().map(|u| u.user_name).collect(),
        other => {
            say(&format!("setup_failed step=users err={}", if other.is_err() { "timeout" } else { "refused" }));
            close(&camera).await;
            return EXIT_FAILED;
        }
    };
    say(&format!("users n={}", names.len()));
    if !names.iter().any(|n| n == "admin") {
        say("setup_failed step=users why=no_admin");
        close(&camera).await;
        return EXIT_FAILED;
    }
    let wrote = tokio::time::timeout(Duration::from_secs(STEP_SECS), camera.modify_user("admin".to_string(), new_password.to_string())).await;
    match wrote {
        Ok(Ok(())) => say("password_sent"),
        Ok(Err(Error::CameraServiceUnavailable { code, .. })) => {
            // the camera answered no: it kept its empty password, and a login with the new one would be a wrong one
            say(&format!("setup_failed step=password why=refused code={}", code));
            close(&camera).await;
            return EXIT_FAILED;
        }
        // no answer either way: whether it took the password is not known until a login says
        _ => say("password_write err=lost"),
    }
    // one small request after the write, so the write has reached the camera before the session ends
    let _ = tokio::time::timeout(Duration::from_secs(STEP_SECS), camera.ping()).await;
    close(&camera).await;

    // The proof: a new session with the new password.
    let camera = match open(dial, say, "admin", Some(new_password.to_string()), VERIFY_CONNECTS).await {
        Open::In(c) => c,
        Open::Refused => {
            say("setup_failed step=verify why=login_refused state=unknown");
            return EXIT_FAILED;
        }
        Open::Failed => {
            say("setup_failed step=verify why=no_session state=unknown");
            return EXIT_FAILED;
        }
    };
    say("password_set verified=1");
    let failed = settings(&camera, say, true).await;
    close(&camera).await;
    finish(say, failed)
}

/// `settings` (apply) and `check` (reads only) on a camera that is set up. The exit code.
pub async fn review(dial: &Dial, say: &Say, user: &str, password: &str, apply: bool) -> i32 {
    let password = if password.is_empty() { None } else { Some(password.to_string()) };
    let camera = match open(dial, say, user, password, 1).await {
        Open::In(c) => c,
        Open::Refused => {
            say("login_refused");
            return EXIT_FAILED;
        }
        Open::Failed => return EXIT_FAILED,
    };
    say("ready");
    if let Ok(Ok(list)) = tokio::time::timeout(Duration::from_secs(STEP_SECS), camera.get_users()).await {
        say(&format!("users n={}", list.user_list.map(|l| l.len()).unwrap_or(0)));
    } else {
        say("users unread=1");
    }
    let failed = settings(&camera, say, apply).await;
    close(&camera).await;
    finish(say, failed)
}

fn finish(say: &Say, failed: u32) -> i32 {
    if failed == 0 {
        say("done");
        EXIT_OK
    } else {
        say(&format!("settings_incomplete failed={}", failed));
        EXIT_SETTINGS
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neolink_core::bc_protocol::{ConnectionProtocol, Credentials, DiscoveryMethods};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    const NONCE: &str = "0-AhnEZyUg6eKrJFIWgXPF";
    const XML: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" ?>\n";
    const GOOD: &str = "Correct-Horse-9";

    // What the fake camera does with message 59.
    #[derive(Clone, Copy, PartialEq)]
    enum Write59 {
        Take,   // sets the password, answers 200
        Silent, // sets the password, answers nothing (some cameras)
        Ignore, // answers nothing and changes nothing
        Refuse, // answers 400
    }

    struct Cam {
        password: String,
        enable: HashMap<u32, String>, // read id -> its <enable>; a missing id is refused (400)
        stuck: Vec<u32>,              // write ids the camera answers 200 to and then ignores
        hangup: Vec<u32>,             // ids at which the camera drops the session (the link died)
        enc: Option<(String, String)>, // the low stream's (frame, bitRate); None: refused (400)
        enc_only: Vec<String>,         // frame rates the camera takes ([]: any)
        nested: bool,                 // the settings' XML holds a schedule's <enable> and none of its own
        on59: Write59,
        seen: Vec<u32>,  // every message id received, in order
        logins: u32,     // modern logins tried
        wire: Vec<u8>,   // every byte received
    }

    type Shared = Arc<Mutex<Cam>>;

    fn cam(password: &str, record: &str, ftp: &str, email: &str) -> Shared {
        let enable = [(81u32, record), (70, ftp), (217, email)].into_iter().filter(|(_, v)| !v.is_empty()).map(|(k, v)| (k, v.to_string())).collect();
        Arc::new(Mutex::new(Cam { password: password.to_string(), enable, stuck: vec![], hangup: vec![], enc: Some(("15".to_string(), "512".to_string())), enc_only: vec![], nested: false, on59: Write59::Take, seen: vec![], logins: 0, wire: vec![] }))
    }

    fn md5_31(text: &str) -> String {
        let mut hex = format!("{:X}", md5::compute(text));
        hex.truncate(31);
        hex
    }

    fn frame(msg_id: u32, msg_num: u16, code: u16, class: u16, body: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&0x0abcdef0u32.to_le_bytes());
        out.extend_from_slice(&msg_id.to_le_bytes());
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(&msg_num.to_le_bytes());
        out.extend_from_slice(&code.to_le_bytes());
        out.extend_from_slice(&class.to_le_bytes());
        if class == 0x0000 || class == 0x6414 {
            out.extend_from_slice(&0u32.to_le_bytes());
        }
        out.extend_from_slice(body);
        out
    }

    fn enc_xml(frame: &str, kbit: &str) -> String {
        format!("{XML}<body>\n<Compression version=\"1.1\">\n<channelId>0</channelId>\n<mainStream>\n<audio>1</audio>\n<width>2560</width>\n<height>1440</height>\n<frame>25</frame>\n<bitRate>4096</bitRate>\n</mainStream>\n<subStream>\n<audio>1</audio>\n<resolutionName>896*512</resolutionName>\n<width>896</width>\n<height>512</height>\n<encoderType>vbr</encoderType>\n<frame>{frame}</frame>\n<bitRate>{kbit}</bitRate>\n</subStream>\n</Compression>\n</body>\n")
    }

    fn knob_xml(id: u32, enable: &str, nested: bool) -> String {
        let name = match id {
            81 => "Record",
            70 => "FtpTask",
            _ => "EmailTask",
        };
        if nested {
            // a firmware whose schedule comes first: its <enable> is not the setting's
            return format!("{XML}<body>\n<{name} version=\"1.1\">\n<ScheduleList><Schedule><enable>{enable}</enable></Schedule></ScheduleList>\n<channelId>0</channelId>\n</{name}>\n</body>\n");
        }
        format!("{XML}<body>\n<{name} version=\"1.1\">\n<channelId>0</channelId>\n<enable>{enable}</enable>\n<ScheduleList><Schedule><enable>1</enable></Schedule></ScheduleList>\n</{name}>\n</body>\n")
    }

    // One connection of the fake camera: Baichuan's framing, unencrypted (the camera picks the encryption).
    async fn serve(mut sock: TcpStream, state: Shared) {
        let mut authed = false;
        loop {
            let mut head = [0u8; 20];
            if sock.read_exact(&mut head).await.is_err() {
                return;
            }
            let msg_id = u32::from_le_bytes(head[4..8].try_into().unwrap());
            let len = u32::from_le_bytes(head[8..12].try_into().unwrap()) as usize;
            let msg_num = u16::from_le_bytes(head[14..16].try_into().unwrap());
            let class = u16::from_le_bytes(head[18..20].try_into().unwrap());
            let mut offset = 0usize;
            if class == 0x6414 || class == 0x0000 {
                let mut more = [0u8; 4];
                if sock.read_exact(&mut more).await.is_err() {
                    return;
                }
                offset = u32::from_le_bytes(more) as usize;
            }
            let mut body = vec![0u8; len];
            if sock.read_exact(&mut body).await.is_err() {
                return;
            }
            let payload = String::from_utf8_lossy(&body[offset.min(len)..]).to_string();
            let reply: Option<Vec<u8>> = {
                let mut cam = state.lock().unwrap();
                cam.wire.extend_from_slice(&head);
                cam.wire.extend_from_slice(&body);
                let ok = |xml: String| Some(frame(msg_id, msg_num, 200, 0x0000, xml.as_bytes()));
                let code = |c: u16| Some(frame(msg_id, msg_num, c, 0x0000, b""));
                if msg_id == 1 && class == 0x6514 {
                    // the legacy login (the library's TCP check sends one too): answered with the nonce
                    let xml = format!("{XML}<body>\n<Encryption version=\"1.1\">\n<type>md5</type>\n<nonce>{NONCE}</nonce>\n</Encryption>\n</body>\n");
                    Some(frame(1, msg_num, 0xdd00, 0x6614, xml.as_bytes()))
                } else if msg_id == 1 {
                    cam.seen.push(1);
                    cam.logins += 1;
                    let right = tag(&payload, "userName") == Some(md5_31(&format!("admin{NONCE}")).as_str())
                        && tag(&payload, "password") == Some(md5_31(&format!("{}{NONCE}", cam.password)).as_str());
                    authed = right;
                    if right {
                        ok(format!("{XML}<body>\n<DeviceInfo version=\"1.1\">\n</DeviceInfo>\n</body>\n"))
                    } else {
                        code(401)
                    }
                } else if !authed {
                    cam.seen.push(msg_id);
                    code(401)
                } else if cam.hangup.contains(&msg_id) {
                    cam.seen.push(msg_id);
                    return;
                } else {
                    cam.seen.push(msg_id);
                    match msg_id {
                        151 => ok(format!("{XML}<body>\n<AbilityInfo version=\"1.1\">\n<userName>admin</userName>\n</AbilityInfo>\n</body>\n")),
                        58 => ok(format!(
                            "{XML}<body>\n<UserList version=\"1.1\">\n<User>\n<userId>0</userId>\n<userName>admin</userName>\n<password></password>\n<userLevel>1</userLevel>\n<loginState>1</loginState>\n<userSetState>none</userSetState>\n</User>\n</UserList>\n</body>\n"
                        )),
                        59 => {
                            let sane = tag(&payload, "userName") == Some("admin") && tag(&payload, "userSetState") == Some("modify");
                            match cam.on59 {
                                Write59::Refuse => code(400),
                                Write59::Ignore => None,
                                _ if !sane => code(400),
                                how => {
                                    cam.password = tag(&payload, "password").unwrap_or("").to_string();
                                    if how == Write59::Take { code(200) } else { None }
                                }
                            }
                        }
                        56 => match &cam.enc {
                            Some((frame, kbit)) => ok(enc_xml(frame, kbit)),
                            None => code(400),
                        },
                        57 => {
                            let get = |name: &str| sub_field(&payload, name).map(|(at, len)| payload[at..at + len].to_string());
                            // the high stream must come back as it was sent
                            let main_kept = payload.contains("<mainStream>\n<audio>1</audio>\n<width>2560</width>\n<height>1440</height>\n<frame>25</frame>\n<bitRate>4096</bitRate>\n</mainStream>");
                            match (get("frame"), get("bitRate")) {
                                (Some(f), Some(k)) if cam.enc.is_some() && main_kept => {
                                    if cam.enc_only.is_empty() || cam.enc_only.contains(&f) {
                                        cam.enc = Some((f, k));
                                    }
                                    code(200)
                                }
                                _ => code(400),
                            }
                        }
                        81 | 70 | 217 => match cam.enable.get(&msg_id) {
                            Some(v) => ok(knob_xml(msg_id, v, cam.nested)),
                            None => code(400),
                        },
                        82 | 71 | 216 => {
                            let read = match msg_id {
                                82 => 81,
                                71 => 70,
                                _ => 217,
                            };
                            match own_enable(&payload).map(|(from, len)| payload[from..from + len].trim()) {
                                Some(v) if cam.enable.contains_key(&read) => {
                                    if !cam.stuck.contains(&msg_id) {
                                        cam.enable.insert(read, v.to_string());
                                    }
                                    code(200)
                                }
                                _ => code(400),
                            }
                        }
                        2 | 93 => code(200),
                        _ => code(400),
                    }
                }
            };
            if let Some(bytes) = reply {
                if sock.write_all(&bytes).await.is_err() {
                    return;
                }
            }
        }
    }

    struct Rig {
        state: Shared,
        said: Arc<Mutex<Vec<String>>>,
        port: u16,
    }

    impl Rig {
        async fn new(state: Shared) -> Rig {
            let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let cams = state.clone();
            tokio::spawn(async move {
                while let Ok((sock, _)) = listener.accept().await {
                    tokio::spawn(serve(sock, cams.clone()));
                }
            });
            Rig { state, said: Arc::new(Mutex::new(vec![])), port }
        }

        fn dial(&self) -> Box<Dial> {
            let port = self.port;
            Box::new(move |user: &str, password: Option<String>| BcCameraOpt {
                name: "cam".to_string(),
                channel_id: 0,
                addrs: vec!["127.0.0.1".parse().unwrap()],
                uid: None,
                port: Some(port),
                protocol: ConnectionProtocol::Tcp,
                discovery: DiscoveryMethods::None,
                max_discovery_retries: 1,
                credentials: Credentials { username: user.to_string(), password },
                debug: false,
            })
        }

        fn say(&self) -> Box<Say> {
            let said = self.said.clone();
            Box::new(move |line: &str| said.lock().unwrap().push(line.to_string()))
        }

        fn said(&self) -> String {
            self.said.lock().unwrap().join("\n")
        }

        fn seen(&self) -> Vec<u32> {
            self.state.lock().unwrap().seen.clone()
        }

        fn enc(&self) -> (String, String) {
            self.state.lock().unwrap().enc.clone().unwrap_or_default()
        }

        fn enable(&self, id: u32) -> String {
            self.state.lock().unwrap().enable.get(&id).cloned().unwrap_or_default()
        }

        // every message that changes the camera
        fn writes(&self) -> Vec<u32> {
            self.seen().into_iter().filter(|id| [59, 82, 71, 216, 57].contains(id)).collect()
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_fresh_camera_gets_its_password_and_its_settings() {
        let rig = Rig::new(cam("", "0", "1", "1")).await;
        let code = setup(&*rig.dial(), &*rig.say(), GOOD).await;
        assert_eq!(code, EXIT_OK, "{}", rig.said());
        assert_eq!(rig.state.lock().unwrap().password, GOOD);
        assert_eq!((rig.enable(81), rig.enable(70), rig.enable(217)), ("1".to_string(), "0".to_string(), "0".to_string()));
        let said = rig.said();
        assert_eq!(rig.enc(), ("10".to_string(), "192".to_string()));
        for want in ["blank_login ok=1", "password_set verified=1", "stream name=sub size=896x512 frame=10 kbit=192 wanted_frame=10 wanted_kbit=192 changed=1", "setting name=record enable=1 wanted=1 changed=1", "setting name=ftp enable=0 wanted=0 changed=1", "setting name=email enable=0 wanted=0 changed=1", "setting name=lockout unknown=1", "done"] {
            assert!(said.contains(want), "{} missing in:\n{}", want, said);
        }
        // the blank login, then the proof with the new password: two logins, never a third
        assert_eq!(rig.state.lock().unwrap().logins, 2);
        // the password is set before any setting is touched, and only after the users were read
        let seen = rig.seen();
        let at = |id: u32| seen.iter().position(|m| *m == id).unwrap();
        assert!(at(58) < at(59) && at(59) < at(82) && at(59) < at(71) && at(59) < at(216) && at(59) < at(57), "{:?}", seen);
        assert!(!said.contains(GOOD), "the password is in an event");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_camera_that_has_a_password_is_left_alone_after_one_try() {
        let rig = Rig::new(cam("Somebody-Elses-1", "0", "1", "1")).await;
        let code = setup(&*rig.dial(), &*rig.say(), GOOD).await;
        assert_eq!(code, EXIT_HAS_PASSWORD, "{}", rig.said());
        assert!(rig.said().contains("setup_refused why=has_password"));
        assert_eq!(rig.state.lock().unwrap().logins, 1);
        assert_eq!(rig.seen(), vec![1], "nothing but the one login reaches the camera");
        assert_eq!(rig.state.lock().unwrap().password, "Somebody-Elses-1");
        assert_eq!((rig.enable(81), rig.enable(70)), ("0".to_string(), "1".to_string()));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_camera_that_answers_nothing_to_the_write_is_still_proved_by_a_login() {
        let rig = Rig::new(cam("", "1", "0", "0")).await;
        rig.state.lock().unwrap().on59 = Write59::Silent;
        rig.state.lock().unwrap().enc = Some(("10".to_string(), "192".to_string()));
        assert_eq!(setup(&*rig.dial(), &*rig.say(), GOOD).await, EXIT_OK, "{}", rig.said());
        assert_eq!(rig.state.lock().unwrap().password, GOOD);
        // settings that are already right are read and never written
        assert_eq!(rig.writes(), vec![59]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_write_the_camera_did_not_take_is_never_called_set() {
        // the camera says nothing and changes nothing: the new login is refused, and that is the answer
        let rig = Rig::new(cam("", "0", "1", "1")).await;
        rig.state.lock().unwrap().on59 = Write59::Ignore;
        let code = setup(&*rig.dial(), &*rig.say(), GOOD).await;
        let said = rig.said();
        assert_eq!(code, EXIT_FAILED, "{}", said);
        assert!(said.contains("setup_failed step=verify why=login_refused state=unknown"), "{}", said);
        assert!(!said.contains("password_set"), "{}", said);
        // no setting is touched on a camera whose password is not proved
        assert_eq!(rig.writes(), vec![59]);
        assert_eq!(rig.state.lock().unwrap().logins, 2);
        assert!(!said.contains(GOOD));

        // the camera answers no: it stops there, without a login that would be a wrong one
        let rig = Rig::new(cam("", "0", "1", "1")).await;
        rig.state.lock().unwrap().on59 = Write59::Refuse;
        let code = setup(&*rig.dial(), &*rig.say(), GOOD).await;
        let said = rig.said();
        assert_eq!(code, EXIT_FAILED, "{}", said);
        assert!(said.contains("setup_failed step=password why=refused code=400") && !said.contains("password_set"), "{}", said);
        assert_eq!((rig.writes(), rig.state.lock().unwrap().logins), (vec![59], 1));
        assert_eq!(rig.state.lock().unwrap().password, "");
        assert!(!said.contains(GOOD));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_session_that_dies_after_the_password_is_never_called_done() {
        let rig = Rig::new(cam("", "0", "1", "1")).await;
        rig.state.lock().unwrap().hangup = vec![81];
        let code = setup(&*rig.dial(), &*rig.say(), GOOD).await;
        let said = rig.said();
        assert_eq!(code, EXIT_SETTINGS, "{}", said);
        assert!(said.contains("password_set verified=1") && said.contains("setting name=record read_failed=1 code=0"), "{}", said);
        assert!(said.contains("settings_stopped why=no_answer") && said.contains("settings_incomplete failed=4") && !said.contains("\ndone"), "{}", said);
        assert!(!rig.seen().contains(&70) && !rig.seen().contains(&217) && !rig.seen().contains(&56), "{:?}", rig.seen());
        assert_eq!(rig.writes(), vec![59]);
        assert_eq!((rig.enable(81), rig.enable(70)), ("0".to_string(), "1".to_string()));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_enable_that_is_not_the_settings_own_is_never_read_or_written() {
        let rig = Rig::new(cam(GOOD, "0", "1", "1")).await;
        rig.state.lock().unwrap().nested = true;
        let code = review(&*rig.dial(), &*rig.say(), "admin", GOOD, true).await;
        let said = rig.said();
        assert_eq!(code, EXIT_SETTINGS, "{}", said);
        assert!(said.contains("setting name=ftp read_failed=1 code=200") && said.contains("settings_incomplete failed=3"), "{}", said);
        assert_eq!(rig.writes(), vec![57], "{:?}", rig.seen());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_setting_the_camera_does_not_have_is_reported_and_the_rest_go_on() {
        // no record schedule (a battery camera)
        let rig = Rig::new(cam("", "", "1", "1")).await;
        assert_eq!(setup(&*rig.dial(), &*rig.say(), GOOD).await, EXIT_OK, "{}", rig.said());
        assert!(rig.said().contains("setting name=record unread=1 code=400"), "{}", rig.said());
        assert_eq!((rig.enable(70), rig.enable(217)), ("0".to_string(), "0".to_string()));
        assert!(!rig.seen().contains(&82));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_setting_that_does_not_stick_is_a_failure_of_its_own() {
        let rig = Rig::new(cam("", "0", "1", "0")).await;
        rig.state.lock().unwrap().stuck = vec![71];
        let code = setup(&*rig.dial(), &*rig.say(), GOOD).await;
        let said = rig.said();
        assert_eq!(code, EXIT_SETTINGS, "{}", said);
        assert!(said.contains("password_set verified=1") && said.contains("setting name=ftp write_failed=1 code=200 enable=1"), "{}", said);
        assert!(said.contains("setting name=record enable=1 wanted=1 changed=1") && said.contains("settings_incomplete failed=1"), "{}", said);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn check_reads_and_settings_writes_on_a_camera_that_is_set_up() {
        let rig = Rig::new(cam(GOOD, "0", "1", "0")).await;
        assert_eq!(review(&*rig.dial(), &*rig.say(), "admin", GOOD, false).await, EXIT_OK, "{}", rig.said());
        assert!(rig.writes().is_empty(), "check wrote: {:?}", rig.seen());
        let said = rig.said();
        assert!(said.contains("stream name=sub size=896x512 frame=15 kbit=512 wanted_frame=10 wanted_kbit=192 changed=0"), "{}", said);
        assert_eq!(rig.enc(), ("15".to_string(), "512".to_string()));
        assert!(said.contains("users n=1") && said.contains("setting name=record enable=0 wanted=1 changed=0") && said.contains("setting name=ftp enable=1 wanted=0 changed=0"), "{}", said);
        assert_eq!((rig.enable(81), rig.enable(70)), ("0".to_string(), "1".to_string()));

        assert_eq!(review(&*rig.dial(), &*rig.say(), "admin", GOOD, true).await, EXIT_OK, "{}", rig.said());
        assert_eq!(rig.writes(), vec![82, 71, 57]); // never the password, never a setting that was right
        assert_eq!(rig.enc(), ("10".to_string(), "192".to_string()));
        assert_eq!((rig.enable(81), rig.enable(70), rig.enable(217)), ("1".to_string(), "0".to_string(), "0".to_string()));

        // a wrong password: one try, nothing else
        let rig = Rig::new(cam(GOOD, "0", "1", "0")).await;
        assert_eq!(review(&*rig.dial(), &*rig.say(), "admin", "Not-The-One-7", true).await, EXIT_FAILED);
        assert_eq!(rig.seen(), vec![1]);
        assert!(rig.said().contains("login_refused") && !rig.said().contains("Not-The-One-7"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_bad_password_never_reaches_a_camera() {
        let rig = Rig::new(cam("", "0", "1", "1")).await;
        for bad in ["short1A", "has space 12", "quote\"12345", "back\\slash1", "<tag>12345", "amp&ersand1", "nodigitshere", "1234567890", "x234567890123456789012345678901234"] {
            assert_eq!(setup(&*rig.dial(), &*rig.say(), bad).await, EXIT_FAILED, "{}", bad);
            assert!(!rig.said().contains(bad), "{}", bad);
        }
        assert!(rig.seen().is_empty() && rig.state.lock().unwrap().wire.is_empty());
        assert!(password_ok(GOOD).is_ok() && password_ok("a2345678").is_ok() && password_ok("a234567890123456789012345678901").is_ok());
    }

    #[test]
    fn the_first_tag_is_read() {
        let xml = "<body><FtpTask><channelId>0</channelId><enable> 1 </enable><Schedule><enable>1</enable></Schedule></FtpTask></body>";
        assert_eq!(tag(xml, "enable"), Some("1"));
        assert_eq!(tag(xml, "channelId"), Some("0"));
        assert_eq!(tag(xml, "missing"), None);
        assert_eq!(tag("<enable>1", "enable"), None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_low_stream_the_camera_will_not_take_or_does_not_have() {
        // a camera whose menu has no 10 frames a second: said as it is, exit 4
        let rig = Rig::new(cam(GOOD, "1", "0", "0")).await;
        rig.state.lock().unwrap().enc_only = vec!["15".to_string()];
        let code = review(&*rig.dial(), &*rig.say(), "admin", GOOD, true).await;
        assert_eq!(code, EXIT_SETTINGS, "{}", rig.said());
        assert!(rig.said().contains("stream name=sub write_failed=1 code=200 frame=15 kbit=512 wanted_frame=10 wanted_kbit=192"), "{}", rig.said());
        // a camera without the message: skipped
        let rig = Rig::new(cam(GOOD, "1", "0", "0")).await;
        rig.state.lock().unwrap().enc = None;
        assert_eq!(review(&*rig.dial(), &*rig.say(), "admin", GOOD, true).await, EXIT_OK, "{}", rig.said());
        assert!(rig.said().contains("stream name=sub unread=1 code=400") && rig.writes().is_empty(), "{}", rig.said());
    }

    #[test]
    fn a_field_of_the_low_stream_is_found_inside_it_only() {
        let xml = enc_xml("15", "512");
        let get = |name: &str| sub_field(&xml, name).map(|(at, len)| xml[at..at + len].to_string());
        assert_eq!((get("frame").as_deref(), get("bitRate").as_deref(), get("width").as_deref()), (Some("15"), Some("512"), Some("896")));
        assert_eq!(get("missing"), None);
        assert_eq!(sub_field("<mainStream><frame>25</frame></mainStream>", "frame"), None);
        assert_eq!(sub_field("<subStream><audio>1</audio></subStream><frame>25</frame>", "frame"), None);
    }

    #[test]
    fn only_the_settings_own_enable_counts() {
        let own = |xml: &str| own_enable(xml).map(|(from, len)| xml[from..from + len].to_string());
        let head = "<?xml version=\"1.0\" encoding=\"UTF-8\" ?>\n";
        assert_eq!(own(&format!("{head}<body>\n<FtpTask version=\"1.1\">\n<channelId>0</channelId>\n<enable> 1 </enable>\n<ScheduleList><Schedule><enable>0</enable></Schedule></ScheduleList>\n</FtpTask>\n</body>")).as_deref(), Some(" 1 "));
        // a schedule's own comes first: skipped, the setting's is found after it
        assert_eq!(own("<body><T><L><S><enable>0</enable></S></L><empty/><enable>1</enable></T></body>").as_deref(), Some("1"));
        // none of its own
        assert_eq!(own("<body><T><L><S><enable>1</enable></S></L></T></body>"), None);
        assert_eq!(own("<body><enable>1</enable></body>"), None);
        assert_eq!(own("<body><T><enable>1"), None);
        assert_eq!(own(""), None);
    }
}
