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
// only when it differs. Then the camera's own clock, and what the caller asked for with name=, zone= and dst=: its
// name (the device's and the one drawn on the picture), its time zone and its daylight-saving rule.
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
pub const MSG_GENERAL_GET: u32 = 104;
const MSG_GENERAL_SET: u32 = 105;
const MSG_DST_GET: u32 = 106;
const MSG_DST_SET: u32 = 107;
const MSG_OSD_GET: u32 = 44;
const MSG_OSD_SET: u32 = 45;
const MSG_PICTURE_GET: u32 = 26;
const MSG_PICTURE_SET: u32 = 25;
const CLOCK_SLACK: i64 = 5; // seconds a camera's clock may be off before it is set

/// What the caller asked for beyond the fixed settings. None: leave it as the camera has it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Want {
    /// The camera's name: the device's, and the one drawn on the picture.
    pub name: Option<String>,
    /// Its time zone, in seconds WEST of UTC as the camera counts (18000 = UTC-5).
    pub west: Option<i64>,
    /// Daylight saving: true = the United States' rule (second Sunday of March to first Sunday of November,
    /// 02:00, one hour), false = off.
    pub dst_us: Option<bool>,
    /// How the date is written on the picture: "MDY", "DMY" or "YMD".
    pub date: Option<String>,
    /// The picture turned by 180 degrees in the camera (hung upside down): true = turned, false = not. The
    /// camera draws the time and its name after the turn, so they stay the right way up.
    pub turned: Option<bool>,
    /// The caller's clock (UTC seconds). With it a camera's clock that is off by more than a few seconds is set.
    pub now: Option<fn() -> i64>,
}

/// The caller's clock: UTC, in seconds.
pub fn utc_now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// The words after a job: name=<text> zone=<seconds west of UTC> dst=us|off date=mdy|dmy|ymd turn=180|0, each at most once.
pub fn wants(words: &[String]) -> Result<Want, String> {
    let mut want = Want::default();
    for word in words {
        let Some((key, value)) = word.split_once('=') else { return Err(format!("not understood: {:?}", word)) };
        match key {
            "name" if want.name.is_none() => {
                // drawn on the picture and put into the camera's XML as it is
                let ok = !value.is_empty()
                    && value.len() <= 31
                    && value.trim() == value
                    && value.bytes().all(|b| b.is_ascii_alphanumeric() || b" -_.".contains(&b));
                if !ok {
                    return Err("name= is 1 to 31 letters, digits, spaces and -_. (no space at an end)".to_string());
                }
                want.name = Some(value.to_string());
            }
            "zone" if want.west.is_none() => {
                let west = value.parse::<i64>().ok().filter(|w| (-14 * 3600..=12 * 3600).contains(w) && w % 900 == 0);
                want.west = Some(west.ok_or("zone= is seconds west of UTC in quarter hours (18000 = UTC-5)")?);
            }
            "dst" if want.dst_us.is_none() => {
                want.dst_us = Some(match value {
                    "us" => true,
                    "off" => false,
                    _ => return Err("dst= is us or off".to_string()),
                });
            }
            "date" if want.date.is_none() => {
                want.date = Some(match value {
                    "mdy" => "MDY",
                    "dmy" => "DMY",
                    "ymd" => "YMD",
                    _ => return Err("date= is mdy, dmy or ymd".to_string()),
                }
                .to_string());
            }
            "turn" if want.turned.is_none() => {
                want.turned = Some(match value {
                    "180" => true,
                    "0" => false,
                    _ => return Err("turn= is 180 or 0".to_string()),
                });
            }
            _ => return Err(format!("not understood: {:?}", word)),
        }
    }
    Ok(want)
}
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

/// Days from 1970-01-01 to a date of the civil calendar.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// The camera's clock out of its general settings (message 104): (its wall clock as if it were UTC, in seconds;
/// how far west of UTC its zone is, in seconds: 18000 = UTC-5). UTC = the first + the second. None when the XML
/// lacks a field, holds a date that is none, or the camera has no time set (before 2019).
pub fn clock(xml: &str) -> Option<(i64, i64)> {
    clock_from(xml, 2019)
}

// The same for a camera whose clock may never have been set (a date long past): the settings then set it.
fn clock_from(xml: &str, first_year: i64) -> Option<(i64, i64)> {
    let n = |name: &str| tag(xml, name)?.parse::<i64>().ok();
    let (west, y, mo, d, h, mi, s) = (n("timeZone")?, n("year")?, n("month")?, n("day")?, n("hour")?, n("minute")?, n("second")?);
    if y < first_year || y > 2200 || !(1..=12).contains(&mo) || !(1..=31).contains(&d) || !(0..=23).contains(&h) || !(0..=59).contains(&mi) || !(0..=60).contains(&s) || west.abs() > 14 * 3600 {
        return None;
    }
    Some((days_from_civil(y, mo, d) * 86400 + h * 3600 + mi * 60 + s, west))
}

// How far ahead of its zone the camera's wall clock runs now, in seconds: an hour in daylight-saving time.
fn dst_ahead(xml: &str) -> i64 {
    if tag(xml, "isDst") == Some("1") {
        3600
    } else {
        0
    }
}

/// What the `time` ask answers out of message 104: (the wall clock as if it were UTC; the seconds to add to it
/// for UTC). The second is the zone's west offset, less an hour while the camera is in daylight-saving time: its
/// wall clock is then an hour ahead of its zone, and the recordings are named by the wall clock.
pub fn clock_to_utc(xml: &str) -> Option<(i64, i64)> {
    let (local, west) = clock(xml)?;
    Some((local, west - dst_ahead(xml)))
}

/// The text of the first <name>...</name> in the XML.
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

/// The date of the civil calendar that is `days` after 1970-01-01: (year, month, day).
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, doy - (153 * mp + 2) / 5 + 1)
}

/// Where the text of <name> is inside the first <section ...>...</section>: (start, length).
pub fn field_in(xml: &str, section: &str, name: &str) -> Option<(usize, usize)> {
    let open = format!("<{}", section);
    let mut at = 0;
    let from = loop {
        let hit = at + xml[at..].find(&open)?;
        let after = hit + open.len();
        match xml.as_bytes().get(after) {
            Some(b'>') => break after + 1,
            Some(b' ') => break after + xml[after..].find('>')? + 1,
            _ => at = after, // a longer tag that starts the same
        }
    };
    let end = from + xml[from..].find(&format!("</{}>", section))?;
    let open = format!("<{}>", name);
    let at = from + xml[from..end].find(&open)? + open.len();
    let len = xml[at..end].find(&format!("</{}>", name))?;
    Some((at, len))
}

/// The text of <name> inside <section>, trimmed.
fn text_in(xml: &str, section: &str, name: &str) -> Option<String> {
    field_in(xml, section, name).map(|(at, len)| xml[at..at + len].trim().to_string())
}

/// The XML with fields of <section> replaced; None when one of them is not there.
fn with_fields(xml: &str, section: &str, fields: &[(&str, String)]) -> Option<String> {
    let mut spots = Vec::new();
    for (name, value) in fields {
        spots.push((field_in(xml, section, name)?, value));
    }
    spots.sort_by_key(|(spot, _)| std::cmp::Reverse(spot.0)); // from the end: the earlier places hold
    let mut out = xml.to_string();
    for ((at, len), value) in spots {
        out.replace_range(at..at + len, value);
    }
    Some(out)
}

/// Where a field of the low stream is in the encoder settings (message 56): (start, length) of the text of
/// <name> inside <subStream>.
pub fn sub_field(xml: &str, name: &str) -> Option<(usize, usize)> {
    field_in(xml, "subStream", name)
}

// One request for a setting's XML: Ok(the XML), or Err(the camera's code; 0 = no answer, 200 = no text).
async fn read_xml(camera: &BcCamera, msg_id: u32) -> Result<String, u16> {
    match tokio::time::timeout(Duration::from_secs(STEP_SECS), camera.raw_request(msg_id, None)).await {
        Ok(Ok((200, Some(xml)))) => String::from_utf8(xml).map_err(|_| 200),
        Ok(Ok((code, _))) => Err(code),
        _ => Err(0),
    }
}

async fn write_xml(camera: &BcCamera, msg_id: u32, body: String) -> u16 {
    match tokio::time::timeout(Duration::from_secs(STEP_SECS), camera.raw_request(msg_id, Some(body.into_bytes()))).await {
        Ok(Ok((code, _))) => code,
        _ => 0,
    }
}

// A read that failed, said the way the other settings say it. Returns 0 when the camera refused (a model without
// the setting) and 1 when there was no answer or one this does not understand.
fn unread(say: &Say, what: &str, code: u16) -> u32 {
    if code != 0 && code != 200 {
        say(&format!("{} unread=1 code={}", what, code));
        0
    } else {
        say(&format!("{} read_failed=1 code={}", what, code));
        1
    }
}

// What a camera holds goes into an event line: letters, digits and a few signs only, never a line break.
fn shown(text: &str) -> String {
    let clean: String = text.chars().take(40).map(|c| if c.is_ascii_alphanumeric() || " -_.".contains(c) { c } else { '?' }).collect();
    format!("\"{}\"", clean)
}

const DST_US: [(&str, &str); 14] = [
    ("enable", "1"),
    ("offset", "1"),
    ("startMonth", "3"),
    ("startWeekIndex", "2"),
    ("startWeekday", "Sunday"),
    ("startHour", "2"),
    ("startMinute", "0"),
    ("startSecond", "0"),
    ("endMonth", "11"),
    ("endWeekIndex", "1"),
    ("endWeekday", "Sunday"),
    ("endHour", "2"),
    ("endMinute", "0"),
    ("endSecond", "0"),
];

// Daylight saving (message 106, written with 107). Returns how many failed.
async fn daylight(camera: &BcCamera, say: &Say, apply: bool, want: &Want) -> u32 {
    let xml = match read_xml(camera, MSG_DST_GET).await {
        Ok(xml) => xml,
        Err(code) => return unread(say, "dst", code),
    };
    let Some(enable) = text_in(&xml, "Dst", "enable").filter(|v| v == "0" || v == "1") else {
        return unread(say, "dst", 200);
    };
    let is_us = |xml: &str| DST_US.iter().all(|(name, value)| text_in(xml, "Dst", name).as_deref() == Some(*value));
    let right = |xml: &str| match want.dst_us {
        None => true,
        Some(true) => is_us(xml),
        Some(false) => text_in(xml, "Dst", "enable").as_deref() == Some("0"),
    };
    let wanted = match want.dst_us {
        None => "asis",
        Some(true) => "us",
        Some(false) => "off",
    };
    if right(&xml) || !apply {
        say(&format!("dst enable={} us_rule={} wanted={} changed=0", enable, u8::from(is_us(&xml)), wanted));
        return 0;
    }
    let fields: Vec<(&str, String)> = if want.dst_us == Some(true) {
        DST_US.iter().map(|(name, value)| (*name, value.to_string())).collect()
    } else {
        vec![("enable", "0".to_string())]
    };
    let Some(body) = with_fields(&xml, "Dst", &fields) else {
        say("dst read_failed=1 code=200");
        return 1;
    };
    let code = write_xml(camera, MSG_DST_SET, body).await;
    match read_xml(camera, MSG_DST_GET).await {
        Ok(after) if code == 200 && right(&after) => {
            say(&format!("dst enable={} us_rule={} wanted={} changed=1", text_in(&after, "Dst", "enable").unwrap_or_default(), u8::from(is_us(&after)), wanted));
            0
        }
        _ => {
            say(&format!("dst write_failed=1 code={} wanted={}", code, wanted));
            1
        }
    }
}

// The general settings (message 104, written with 105: the camera's own XML back with fields changed): the time
// zone, the clock, the device's name and the lock after wrong logins. Returns how many failed.
async fn general(camera: &BcCamera, say: &Say, apply: bool, want: &Want) -> u32 {
    const G: &str = "SystemGeneral";
    let xml = match read_xml(camera, MSG_GENERAL_GET).await {
        Ok(xml) => xml,
        Err(code) => {
            say("setting name=lockout unknown=1");
            return unread(say, "clock", code);
        }
    };
    // what it holds: (west, how far its clock is from the caller's, device name, lock)
    struct Held {
        west: i64,
        off: Option<i64>,
        name: Option<String>,
        lock: Option<String>,
        date: Option<String>,
    }
    let held = |xml: &str| -> Option<Held> {
        // a clock that was never set (1970, 2000) is read too: it is then far off, and set
        let (local, west) = clock_from(xml, 1970)?;
        Some(Held {
            west,
            // in daylight-saving time the camera's wall clock is an hour ahead of its zone
            off: want.now.map(|now| local + west - dst_ahead(xml) - now()),
            name: text_in(xml, G, "deviceName"),
            lock: text_in(xml, G, "loginLock"),
            date: text_in(xml, G, "osdFormat"),
        })
    };
    let Some(now) = held(&xml) else {
        say("setting name=lockout unknown=1");
        return unread(say, "clock", 200);
    };
    let lock_line = |xml: &str| match (text_in(xml, G, "loginLock"), text_in(xml, G, "allowedTimes"), text_in(xml, G, "lockTime")) {
        (Some(on), Some(tries), Some(secs)) if [&on, &tries, &secs].iter().all(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit())) => {
            format!("enable={} tries={} secs={}", on, tries, secs)
        }
        _ => "unknown=1".to_string(), // a camera that does not say
    };
    let west = want.west.unwrap_or(now.west);
    let right_within = |h: &Held, slack: i64| {
        h.west == west
            && h.off.map_or(true, |off| off.abs() <= slack)
            && (want.name.is_none() || h.name == want.name)
            && (want.date.is_none() || h.date == want.date)
            && h.lock.as_deref() != Some("0")
    };
    let right = |h: &Held| right_within(h, CLOCK_SLACK);
    let lock_was_off = now.lock.as_deref() == Some("0");
    let line = |h: &Held, xml: &str, changed: u8| {
        say(&format!(
            "clock west={} off_secs={} date={} wanted_west={} wanted_date={} changed={}",
            h.west,
            h.off.map_or("unknown".to_string(), |o| o.to_string()),
            shown(h.date.as_deref().unwrap_or("")),
            west,
            want.date.as_deref().unwrap_or("asis"),
            changed
        ));
        say(&format!(
            "name device={} wanted={} changed={}",
            shown(h.name.as_deref().unwrap_or("")),
            want.name.as_deref().map_or("asis".to_string(), shown),
            changed
        ));
        say(&format!("setting name=lockout {} wanted=1 changed={}", lock_line(xml), u8::from(changed == 1 && lock_was_off)));
    };
    if right(&now) || !apply {
        line(&now, &xml, 0);
        return 0;
    }
    // One write: the zone, the wall clock of that zone as of now, the name, the lock on. Then read back. A camera
    // may only then say that it is in daylight-saving time (the rule or the zone was new to it): its clock is
    // then an hour off, and one more write with what it says now puts it right.
    let mut xml = xml;
    let mut code = 0;
    for attempt in 1..=2 {
        let mut fields: Vec<(&str, String)> = vec![("timeZone", west.to_string())];
        if let Some(utc) = want.now {
            let wall = utc() - west + dst_ahead(&xml);
            let (y, mo, d) = civil_from_days(wall.div_euclid(86400));
            let rem = wall.rem_euclid(86400);
            for (name, value) in [("year", y), ("month", mo), ("day", d), ("hour", rem / 3600), ("minute", rem % 3600 / 60), ("second", rem % 60)] {
                fields.push((name, value.to_string()));
            }
        }
        if let Some(name) = &want.name {
            fields.push(("deviceName", name.clone()));
        }
        if let Some(date) = &want.date {
            fields.push(("osdFormat", date.clone()));
        }
        if text_in(&xml, G, "loginLock").as_deref() == Some("0") {
            fields.push(("loginLock", "1".to_string()));
        }
        let Some(body) = with_fields(&xml, G, &fields) else {
            say("clock read_failed=1 code=200");
            return 1;
        };
        code = write_xml(camera, MSG_GENERAL_SET, body).await;
        let Ok(after) = read_xml(camera, MSG_GENERAL_GET).await else {
            say(&format!("clock write_failed=1 code={}", code));
            return 1;
        };
        let Some(h) = held(&after) else {
            say(&format!("clock write_failed=1 code={}", code));
            return 1;
        };
        // the write and its read-back take a few round trips of a slow link: a little more slack than before it
        if code == 200 && right_within(&h, CLOCK_SLACK + 10) {
            line(&h, &after, 1);
            return 0;
        }
        let hour_off = h.off.is_some_and(|off| (off.abs() - 3600).abs() <= CLOCK_SLACK + 10);
        if attempt == 2 || code != 200 || !hour_off || dst_ahead(&after) == dst_ahead(&xml) {
            say(&format!(
                "clock write_failed=1 code={} west={} off_secs={} device={} lock={}",
                code,
                h.west,
                h.off.map_or("unknown".to_string(), |o| o.to_string()),
                shown(h.name.as_deref().unwrap_or("")),
                lock_line(&after)
            ));
            return 1;
        }
        xml = after;
    }
    say(&format!("clock write_failed=1 code={}", code));
    1
}

// What the camera says of its SD card (message 102).
#[derive(Clone, Copy)]
struct Card {
    number: u64,
    format: u64,
    mount: u64,
    size_mb: Option<u64>,
    free_mb: Option<u64>,
}

// Ok(None): no card.
async fn read_card(camera: &BcCamera) -> Result<Option<Card>, u16> {
    let xml = read_xml(camera, 102).await?;
    let n = |name: &str| text_in(&xml, "HddInfo", name).and_then(|v| v.parse::<u64>().ok());
    let (Some(format), Some(mount)) = (n("format"), n("mount")) else { return Ok(None) };
    let mb = |bytes: &str, gb: &str| n(bytes).map(|b| b >> 20).or_else(|| n(gb).map(|g| g << 10));
    Ok(Some(Card { number: n("number").unwrap_or(0), format, mount, size_mb: mb("capacityV2", "capacity"), free_mb: mb("remainSizeV2", "remainSize") }))
}

fn card_line(card: &Option<Card>) -> String {
    let mb = |v: Option<u64>| v.map_or("unknown".to_string(), |v| v.to_string());
    match card {
        None => "card present=0".to_string(),
        Some(c) => format!("card present=1 format={} mount={} size_mb={} free_mb={}", c.format, c.mount, mb(c.size_mb), mb(c.free_mb)),
    }
}

// The SD card: said, never changed here. A card that is full of something else records nothing.
async fn card(camera: &BcCamera, say: &Say) {
    match read_card(camera).await {
        Ok(card) => say(&card_line(&card)),
        Err(code) => {
            unread(say, "card", code);
        }
    }
}

#[cfg(not(test))]
const FORMAT_WAIT_SECS: u64 = 180; // a quick format of a large card
#[cfg(test)]
const FORMAT_WAIT_SECS: u64 = 4;

/// `format-card`: ERASES the camera's SD card (message 103, a quick format) and waits for it to come back empty.
/// The exit code. Nothing else of the camera is touched.
pub async fn format_card(dial: &Dial, say: &Say, user: &str, password: &str) -> i32 {
    let password = if password.is_empty() { None } else { Some(password.to_string()) };
    let camera = match open(dial, say, user, password.clone(), 1).await {
        Open::In(c) => c,
        Open::Refused => {
            say("login_refused");
            return EXIT_FAILED;
        }
        Open::Failed => return EXIT_FAILED,
    };
    say("ready");
    let before = match read_card(&camera).await {
        Ok(Some(card)) => card,
        Ok(None) => {
            say("card present=0");
            say("format_failed why=no_card");
            close(&camera).await;
            return EXIT_FAILED;
        }
        Err(code) => {
            say(&format!("format_failed why=card_unread code={}", code));
            close(&camera).await;
            return EXIT_FAILED;
        }
    };
    say(&format!("before {}", card_line(&Some(before))));
    let body = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" ?>\n<body>\n<HddInitList version=\"1.1\">\n<HddInit>\n<initId>{}</initId>\n<type>0</type>\n</HddInit>\n</HddInitList>\n</body>\n",
        before.number
    );
    say("formatting");
    let code = write_xml(&camera, 103, body).await;
    if code != 200 && code != 0 {
        // the camera said no: the card is as it was
        say(&format!("format_failed why=refused code={}", code));
        close(&camera).await;
        return EXIT_FAILED;
    }
    // done when the card is back, formatted and mounted, with most of itself free (an answer may come late or
    // not at all: the card's own state is what counts)
    // The camera's yes (200) is one proof; without it (no answer) the card itself must be seen to change: away
    // while it is being formatted, or with more room than before. A card that was nearly empty already and a
    // camera that says nothing prove nothing.
    let started = std::time::Instant::now();
    let mut last = None;
    let mut changed = code == 200;
    while started.elapsed() < Duration::from_secs(FORMAT_WAIT_SECS) {
        tokio::time::sleep(Duration::from_secs(3)).await;
        match read_card(&camera).await {
            Ok(Some(card)) => {
                let ready = card.format == 1 && card.mount == 1;
                changed = changed || !ready || matches!((card.free_mb, before.free_mb), (Some(now), Some(was)) if now > was + 1024);
                let empty = matches!((card.size_mb, card.free_mb), (Some(size), Some(free)) if size > 0 && free * 10 >= size * 8);
                if ready && empty && changed {
                    say(&format!("after {}", card_line(&Some(card))));
                    say("format_done");
                    close(&camera).await;
                    return EXIT_OK;
                }
                last = Some(card);
            }
            Ok(None) => changed = true, // the card is away: being formatted
            Err(_) => {}
        }
    }
    close(&camera).await;
    if code == 200 {
        // The camera said yes, yet this session still reads the old figure: a camera can keep telling the session
        // that asked what the card was (seen on a 488 GB card: empty to the next login, minutes later). So one
        // new login asks once more before this is called a failure.
        say("format_recheck why=same_figure_in_this_session");
        if let Open::In(camera) = open(dial, say, user, password, VERIFY_CONNECTS).await {
            let card = read_card(&camera).await;
            close(&camera).await;
            if let Ok(Some(card)) = card {
                let empty = matches!((card.size_mb, card.free_mb), (Some(size), Some(free)) if size > 0 && free * 10 >= size * 8);
                if card.format == 1 && card.mount == 1 && empty {
                    say(&format!("after {}", card_line(&Some(card))));
                    say("format_done");
                    return EXIT_OK;
                }
                last = Some(card);
            }
        }
    }
    let why = if code == 200 { "not_empty_after_wait" } else { "no_answer_state_unknown" };
    say(&format!("format_failed why={} code={} {}", why, code, card_line(&last)));
    EXIT_FAILED
}

// The name drawn on the picture (message 44, written with 45). Returns how many failed.
async fn picture_name(camera: &BcCamera, say: &Say, apply: bool, want: &Want) -> u32 {
    const O: &str = "OsdChannelName";
    let xml = match read_xml(camera, MSG_OSD_GET).await {
        Ok(xml) => xml,
        Err(code) => return unread(say, "name_on_picture", code),
    };
    let Some(now) = text_in(&xml, O, "name") else {
        return unread(say, "name_on_picture", 200);
    };
    let wanted = want.name.as_deref().map_or("asis".to_string(), shown);
    let Some(name) = want.name.as_ref().filter(|n| **n != now && apply) else {
        say(&format!("name_on_picture is={} wanted={} changed=0", shown(&now), wanted));
        return 0;
    };
    let Some(body) = with_fields(&xml, O, &[("name", name.clone())]) else {
        return unread(say, "name_on_picture", 200);
    };
    let code = write_xml(camera, MSG_OSD_SET, body).await;
    let after = read_xml(camera, MSG_OSD_GET).await.ok().and_then(|x| text_in(&x, O, "name"));
    if code == 200 && after.as_ref() == Some(name) {
        say(&format!("name_on_picture is={} wanted={} changed=1", shown(name), wanted));
        0
    } else {
        say(&format!("name_on_picture write_failed=1 code={} is={}", code, shown(after.as_deref().unwrap_or(&now))));
        1
    }
}

// The picture's turn (message 26, written with 25): mirror and flip together are a turn by 180 degrees. The
// camera's own XML goes back with those two fields changed. Returns how many failed.
async fn picture_turn(camera: &BcCamera, say: &Say, apply: bool, want: &Want) -> u32 {
    const P: &str = "InputAdvanceCfg";
    fn now(xml: &str) -> Option<(String, String)> {
        let bit = |name: &str| text_in(xml, P, name).filter(|v| v == "0" || v == "1");
        Some((bit("mirror")?, bit("flip")?))
    }
    let xml = match read_xml(camera, MSG_PICTURE_GET).await {
        Ok(xml) => xml,
        Err(code) => return unread(say, "turn", code),
    };
    let Some((mirror, flip)) = now(&xml) else {
        return unread(say, "turn", 200);
    };
    let wanted = match want.turned {
        Some(true) => "180",
        Some(false) => "0",
        None => "asis",
    };
    let bit = if want.turned == Some(true) { "1" } else { "0" };
    if want.turned.is_none() || !apply || (mirror == bit && flip == bit) {
        say(&format!("turn mirror={} flip={} wanted={} changed=0", mirror, flip, wanted));
        return 0;
    }
    let Some(body) = with_fields(&xml, P, &[("mirror", bit.to_string()), ("flip", bit.to_string())]) else {
        return unread(say, "turn", 200);
    };
    let code = write_xml(camera, MSG_PICTURE_SET, body).await;
    let after = read_xml(camera, MSG_PICTURE_GET).await.ok().and_then(|x| now(&x));
    let (m, f) = after.unwrap_or_default();
    if code == 200 && m == bit && f == bit {
        say(&format!("turn mirror={} flip={} wanted={} changed=1", m, f, wanted));
        0
    } else {
        say(&format!("turn write_failed=1 code={} mirror={} flip={} wanted={}", code, m, f, wanted));
        1
    }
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
async fn settings(camera: &BcCamera, say: &Say, apply: bool, want: &Want) -> u32 {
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
                    failed += (KNOBS.len() - i - 1) as u32 + 5; // and the low stream, daylight saving, the clock, the name, the turn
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
    // daylight saving before the clock: the camera then says itself whether its wall clock is an hour ahead
    failed += daylight(camera, say, apply, want).await;
    failed += general(camera, say, apply, want).await;
    failed += picture_name(camera, say, apply, want).await;
    failed += picture_turn(camera, say, apply, want).await;
    card(camera, say).await;
    failed
}

/// What a camera says of its battery (message 253), as one line of words the bridge reads:
/// `percent=100 charge=none adapter=none low=0 mv=8272 ma=-238 temp=18`. None when there is no percentage.
/// Words are kept to letters, numbers to digits: nothing else of the camera's text is passed on.
pub fn battery_line(xml: &str) -> Option<String> {
    let num = |name: &str| tag(xml, name)?.parse::<i32>().ok();
    let word = |name: &str| tag(xml, name).filter(|v| !v.is_empty() && v.len() <= 24 && v.bytes().all(|b| b.is_ascii_alphanumeric())).unwrap_or("unknown");
    let percent = num("batteryPercent").filter(|p| (0..=100).contains(p))?;
    let mut out = format!("percent={} charge={} adapter={}", percent, word("chargeStatus"), word("adapterStatus"));
    for (key, name) in [("low", "lowPower"), ("mv", "voltage"), ("ma", "current"), ("temp", "temperature")] {
        if let Some(v) = num(name) {
            out.push_str(&format!(" {}={}", key, v));
        }
    }
    Some(out)
}

/// `setup`: a factory-fresh camera gets admin's password and the settings. The exit code.
pub async fn setup(dial: &Dial, say: &Say, new_password: &str, want: &Want) -> i32 {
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
    let failed = settings(&camera, say, true, want).await;
    close(&camera).await;
    finish(say, failed)
}

/// `settings` (apply) and `check` (reads only) on a camera that is set up. The exit code.
pub async fn review(dial: &Dial, say: &Say, user: &str, password: &str, apply: bool, want: &Want) -> i32 {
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
    let failed = settings(&camera, say, apply, want).await;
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
        west: i64,                    // the zone, seconds west of UTC
        skew: i64,                    // how far the camera's clock is from NOW, seconds
        is_dst: bool,                 // the camera's wall clock is an hour ahead
        keeps_zone: bool,             // the camera answers 200 to a zone it then does not take
        summer: bool,                 // with the US rule on, the camera finds out that it is in daylight-saving
                                      // time only AFTER the next write of its general settings (its wall clock
                                      // stays as written, so it is then an hour off)
        dev_name: String,
        osd_name: String,
        turn: Option<(String, String)>, // (mirror, flip); None: 26 is refused (400)
        date: String,
        lock: String,
        dst: Vec<(String, String)>,
        general: bool,                // false: 104 is refused (400)
        card_free: Option<u64>,       // bytes free on the card; None: no card
        on103: u16,                   // the camera's answer to a format (200 empties the card)
        card_stale: bool,             // the session that formatted keeps reading the card's old figure
        on59: Write59,
        seen: Vec<u32>,  // every message id received, in order
        logins: u32,     // modern logins tried
        wire: Vec<u8>,   // every byte received
    }

    type Shared = Arc<Mutex<Cam>>;

    fn cam(password: &str, record: &str, ftp: &str, email: &str) -> Shared {
        let enable = [(81u32, record), (70, ftp), (217, email)].into_iter().filter(|(_, v)| !v.is_empty()).map(|(k, v)| (k, v.to_string())).collect();
        Arc::new(Mutex::new(Cam { password: password.to_string(), enable, stuck: vec![], hangup: vec![], enc: Some(("15".to_string(), "512".to_string())), enc_only: vec![], nested: false, west: 28800, skew: 0, is_dst: false, keeps_zone: false, summer: false, dev_name: "Camera1".to_string(), osd_name: "Camera1".to_string(), turn: Some(("0".to_string(), "0".to_string())), date: "DMY".to_string(), lock: "1".to_string(), dst: DST_FACTORY.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(), general: true, card_free: Some(690_421_760), on103: 200, card_stale: false, on59: Write59::Take, seen: vec![], logins: 0, wire: vec![] }))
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

    // 2026-12-08 15:47:32 UTC
    fn test_now() -> i64 {
        1_796_744_852
    }

    // as a camera fresh from the factory holds it: off, the rule of somewhere else
    const DST_FACTORY: [(&str, &str); 14] = [
        ("enable", "0"),
        ("offset", "1"),
        ("startMonth", "3"),
        ("startWeekIndex", "2"),
        ("startWeekday", "Sunday"),
        ("startHour", "2"),
        ("startMinute", "0"),
        ("startSecond", "0"),
        ("endMonth", "10"),
        ("endWeekIndex", "5"),
        ("endWeekday", "Sunday"),
        ("endHour", "2"),
        ("endMinute", "0"),
        ("endSecond", "0"),
    ];

    fn general_xml(cam: &Cam) -> String {
        let wall = test_now() + cam.skew - cam.west + if cam.is_dst { 3600 } else { 0 };
        let (y, mo, d) = civil_from_days(wall.div_euclid(86400));
        let rem = wall.rem_euclid(86400);
        format!(
            "{XML}<body>\n<SystemGeneral version=\"1.1\">\n<timeZone>{}</timeZone>\n<osdFormat>{}</osdFormat>\n<year>{}</year>\n<month>{}</month>\n<day>{}</day>\n<hour>{}</hour>\n<minute>{}</minute>\n<second>{}</second>\n<deviceId>0</deviceId>\n<timeFormat>0</timeFormat>\n<language>English</language>\n<deviceName>{}</deviceName>\n<loginLock>{}</loginLock>\n<lockTime>300</lockTime>\n<allowedTimes>10</allowedTimes>\n<isDst>{}</isDst>\n</SystemGeneral>\n<Norm version=\"1.1\">\n<norm>NTSC</norm>\n</Norm>\n</body>\n",
            cam.west,
            cam.date,
            y,
            mo,
            d,
            rem / 3600,
            rem % 3600 / 60,
            rem % 60,
            cam.dev_name,
            cam.lock,
            u8::from(cam.is_dst)
        )
    }

    fn dst_xml(cam: &Cam) -> String {
        let fields: String = cam.dst.iter().map(|(k, v)| format!("<{k}>{v}</{k}>\n")).collect();
        format!("{XML}<body>\n<Dst version=\"1.1\">\n{fields}<version>1</version>\n</Dst>\n</body>\n")
    }

    fn osd_xml(cam: &Cam) -> String {
        format!(
            "{XML}<body>\n<OsdDatetime version=\"1.1\">\n<channelId>0</channelId>\n<enable>1</enable>\n<language>English</language>\n</OsdDatetime>\n<OsdChannelName version=\"1.1\">\n<channelId>0</channelId>\n<name>{}</name>\n<enable>1</enable>\n<topLeftX>65536</topLeftX>\n<enWatermark>1</enWatermark>\n</OsdChannelName>\n</body>\n",
            cam.osd_name
        )
    }

    fn picture_xml(mirror: &str, flip: &str) -> String {
        format!("{XML}<body>\n<VideoInput version=\"1.1\">\n<channelId>0</channelId>\n<bright>128</bright>\n</VideoInput>\n<InputAdvanceCfg version=\"1.1\">\n<channelId>0</channelId>\n<DayNight>\n<mode>color</mode>\n</DayNight>\n<mirror>{mirror}</mirror>\n<flip>{flip}</flip>\n<nr3d>\n<enable>1</enable>\n</nr3d>\n</InputAdvanceCfg>\n</body>\n")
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
        let mut old_free: Option<u64> = None; // what this session still reads of a card it formatted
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
                        104 if cam.general => ok(general_xml(&cam)),
                        105 => {
                            const G: &str = "SystemGeneral";
                            let n = |name: &str| text_in(&payload, G, name).and_then(|v| v.parse::<i64>().ok());
                            let clock = (n("year"), n("month"), n("day"), n("hour"), n("minute"), n("second"));
                            // the camera's own XML must come back whole
                            let whole = payload.contains("<language>English</language>") && payload.contains("<Norm version=\"1.1\">") && payload.contains("<lockTime>300</lockTime>");
                            match (n("timeZone"), clock, text_in(&payload, G, "deviceName"), text_in(&payload, G, "loginLock"), text_in(&payload, G, "osdFormat")) {
                                (Some(west), (Some(y), Some(mo), Some(d), Some(h), Some(mi), Some(sec)), Some(name), Some(lock), Some(date)) if whole => {
                                    cam.date = date;
                                    if !cam.keeps_zone {
                                        cam.west = west;
                                    }
                                    let wall = days_from_civil(y, mo, d) * 86400 + h * 3600 + mi * 60 + sec;
                                    cam.skew = wall + west - if cam.is_dst { 3600 } else { 0 } - test_now();
                                    cam.dev_name = name;
                                    cam.lock = lock;
                                    if cam.summer && !cam.is_dst && cam.dst.iter().any(|(k, v)| k == "enable" && v == "1") {
                                        cam.is_dst = true; // the same wall clock now reads as an hour less of UTC
                                        cam.skew -= 3600;
                                    }
                                    code(200)
                                }
                                _ => code(400),
                            }
                        }
                        106 => ok(dst_xml(&cam)),
                        107 => {
                            let got: Vec<(String, String)> = DST_FACTORY.iter().filter_map(|(k, _)| text_in(&payload, "Dst", k).map(|v| (k.to_string(), v))).collect();
                            if got.len() == DST_FACTORY.len() && payload.contains("<version>1</version>") {
                                cam.dst = got;
                                code(200)
                            } else {
                                code(400)
                            }
                        }
                        44 => ok(osd_xml(&cam)),
                        45 => match text_in(&payload, "OsdChannelName", "name") {
                            Some(name) if payload.contains("<OsdDatetime version=\"1.1\">") && payload.contains("<enWatermark>1</enWatermark>") => {
                                cam.osd_name = name;
                                code(200)
                            }
                            _ => code(400),
                        },
                        26 => match &cam.turn {
                            Some((m, f)) => ok(picture_xml(m, f)),
                            None => code(400),
                        },
                        25 => match (text_in(&payload, "InputAdvanceCfg", "mirror"), text_in(&payload, "InputAdvanceCfg", "flip")) {
                            // the camera's own XML must come back whole
                            (Some(m), Some(f)) if payload == picture_xml(&m, &f) => {
                                if !cam.stuck.contains(&25) {
                                    cam.turn = Some((m, f));
                                }
                                code(200)
                            }
                            _ => code(400),
                        },
                        102 => match old_free.or(cam.card_free) {
                            Some(free) => ok(format!("{XML}<body>\n<HddInfoList version=\"1.1\">\n<HddInfo>\n<number>0</number>\n<capacity>476</capacity>\n<format>1</format>\n<mount>1</mount>\n<remainSize>0</remainSize>\n<capacityV2>511804833792</capacityV2>\n<remainSizeV2>{free}</remainSizeV2>\n</HddInfo>\n</HddInfoList>\n</body>\n")),
                            None => ok(format!("{XML}<body>\n<HddInfoList version=\"1.1\">\n</HddInfoList>\n</body>\n")),
                        },
                        103 => {
                            let asked = text_in(&payload, "HddInit", "initId").as_deref() == Some("0") && text_in(&payload, "HddInit", "type").as_deref() == Some("0");
                            if !asked {
                                code(400)
                            } else {
                                if cam.on103 == 200 {
                                    if cam.card_stale {
                                        old_free = cam.card_free;
                                    }
                                    cam.card_free = Some(511_000_000_000);
                                }
                                if cam.on103 == 0 {
                                    None // says nothing, formats nothing
                                } else {
                                    code(cam.on103)
                                }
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
            self.seen().into_iter().filter(|id| [59, 82, 71, 216, 57, 107, 105, 45, 103, 25].contains(id)).collect()
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_fresh_camera_gets_its_password_and_its_settings() {
        let rig = Rig::new(cam("", "0", "1", "1")).await;
        let code = setup(&*rig.dial(), &*rig.say(), GOOD, &Want::default()).await;
        assert_eq!(code, EXIT_OK, "{}", rig.said());
        assert_eq!(rig.state.lock().unwrap().password, GOOD);
        assert_eq!((rig.enable(81), rig.enable(70), rig.enable(217)), ("1".to_string(), "0".to_string(), "0".to_string()));
        let said = rig.said();
        assert_eq!(rig.enc(), ("10".to_string(), "192".to_string()));
        for want in ["blank_login ok=1", "password_set verified=1", "stream name=sub size=896x512 frame=10 kbit=192 wanted_frame=10 wanted_kbit=192 changed=1", "setting name=record enable=1 wanted=1 changed=1", "setting name=ftp enable=0 wanted=0 changed=1", "setting name=email enable=0 wanted=0 changed=1", "setting name=lockout enable=1 tries=10 secs=300 wanted=1 changed=0", "dst enable=0 us_rule=0 wanted=asis changed=0", "clock west=28800 off_secs=unknown date=\"DMY\" wanted_west=28800 wanted_date=asis changed=0", "name device=\"Camera1\" wanted=asis changed=0", "name_on_picture is=\"Camera1\" wanted=asis changed=0", "card present=1 format=1 mount=1 size_mb=488095 free_mb=658", "done"] {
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
        let code = setup(&*rig.dial(), &*rig.say(), GOOD, &Want::default()).await;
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
        assert_eq!(setup(&*rig.dial(), &*rig.say(), GOOD, &Want::default()).await, EXIT_OK, "{}", rig.said());
        assert_eq!(rig.state.lock().unwrap().password, GOOD);
        // settings that are already right are read and never written
        assert_eq!(rig.writes(), vec![59]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_write_the_camera_did_not_take_is_never_called_set() {
        // the camera says nothing and changes nothing: the new login is refused, and that is the answer
        let rig = Rig::new(cam("", "0", "1", "1")).await;
        rig.state.lock().unwrap().on59 = Write59::Ignore;
        let code = setup(&*rig.dial(), &*rig.say(), GOOD, &Want::default()).await;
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
        let code = setup(&*rig.dial(), &*rig.say(), GOOD, &Want::default()).await;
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
        let code = setup(&*rig.dial(), &*rig.say(), GOOD, &Want::default()).await;
        let said = rig.said();
        assert_eq!(code, EXIT_SETTINGS, "{}", said);
        assert!(said.contains("password_set verified=1") && said.contains("setting name=record read_failed=1 code=0"), "{}", said);
        assert!(said.contains("settings_stopped why=no_answer") && said.contains("settings_incomplete failed=8") && said.contains("setting name=lockout unknown=1") && !said.contains("\ndone"), "{}", said);
        assert!([70u32, 217, 56, 106, 104, 44, 102].iter().all(|id| !rig.seen().contains(id)), "{:?}", rig.seen());
        assert_eq!(rig.writes(), vec![59]);
        assert_eq!((rig.enable(81), rig.enable(70)), ("0".to_string(), "1".to_string()));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_enable_that_is_not_the_settings_own_is_never_read_or_written() {
        let rig = Rig::new(cam(GOOD, "0", "1", "1")).await;
        rig.state.lock().unwrap().nested = true;
        let code = review(&*rig.dial(), &*rig.say(), "admin", GOOD, true, &Want::default()).await;
        let said = rig.said();
        assert_eq!(code, EXIT_SETTINGS, "{}", said);
        assert!(said.contains("setting name=ftp read_failed=1 code=200") && said.contains("settings_incomplete failed=3"), "{}", said);
        assert_eq!(rig.writes(), vec![57], "{:?}", rig.seen());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_setting_the_camera_does_not_have_is_reported_and_the_rest_go_on() {
        // no record schedule (a battery camera)
        let rig = Rig::new(cam("", "", "1", "1")).await;
        assert_eq!(setup(&*rig.dial(), &*rig.say(), GOOD, &Want::default()).await, EXIT_OK, "{}", rig.said());
        assert!(rig.said().contains("setting name=record unread=1 code=400"), "{}", rig.said());
        assert_eq!((rig.enable(70), rig.enable(217)), ("0".to_string(), "0".to_string()));
        assert!(!rig.seen().contains(&82));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_setting_that_does_not_stick_is_a_failure_of_its_own() {
        let rig = Rig::new(cam("", "0", "1", "0")).await;
        rig.state.lock().unwrap().stuck = vec![71];
        let code = setup(&*rig.dial(), &*rig.say(), GOOD, &Want::default()).await;
        let said = rig.said();
        assert_eq!(code, EXIT_SETTINGS, "{}", said);
        assert!(said.contains("password_set verified=1") && said.contains("setting name=ftp write_failed=1 code=200 enable=1"), "{}", said);
        assert!(said.contains("setting name=record enable=1 wanted=1 changed=1") && said.contains("settings_incomplete failed=1"), "{}", said);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn check_reads_and_settings_writes_on_a_camera_that_is_set_up() {
        let rig = Rig::new(cam(GOOD, "0", "1", "0")).await;
        assert_eq!(review(&*rig.dial(), &*rig.say(), "admin", GOOD, false, &Want::default()).await, EXIT_OK, "{}", rig.said());
        assert!(rig.writes().is_empty(), "check wrote: {:?}", rig.seen());
        let said = rig.said();
        assert!(said.contains("stream name=sub size=896x512 frame=15 kbit=512 wanted_frame=10 wanted_kbit=192 changed=0"), "{}", said);
        assert_eq!(rig.enc(), ("15".to_string(), "512".to_string()));
        assert!(said.contains("users n=1") && said.contains("setting name=record enable=0 wanted=1 changed=0") && said.contains("setting name=ftp enable=1 wanted=0 changed=0"), "{}", said);
        assert_eq!((rig.enable(81), rig.enable(70)), ("0".to_string(), "1".to_string()));

        assert_eq!(review(&*rig.dial(), &*rig.say(), "admin", GOOD, true, &Want::default()).await, EXIT_OK, "{}", rig.said());
        assert_eq!(rig.writes(), vec![82, 71, 57]); // never the password, never a setting that was right
        assert_eq!(rig.enc(), ("10".to_string(), "192".to_string()));
        assert_eq!((rig.enable(81), rig.enable(70), rig.enable(217)), ("1".to_string(), "0".to_string(), "0".to_string()));

        // a wrong password: one try, nothing else
        let rig = Rig::new(cam(GOOD, "0", "1", "0")).await;
        assert_eq!(review(&*rig.dial(), &*rig.say(), "admin", "Not-The-One-7", true, &Want::default()).await, EXIT_FAILED);
        assert_eq!(rig.seen(), vec![1]);
        assert!(rig.said().contains("login_refused") && !rig.said().contains("Not-The-One-7"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_bad_password_never_reaches_a_camera() {
        let rig = Rig::new(cam("", "0", "1", "1")).await;
        for bad in ["short1A", "has space 12", "quote\"12345", "back\\slash1", "<tag>12345", "amp&ersand1", "nodigitshere", "1234567890", "x234567890123456789012345678901234"] {
            assert_eq!(setup(&*rig.dial(), &*rig.say(), bad, &Want::default()).await, EXIT_FAILED, "{}", bad);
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
        let code = review(&*rig.dial(), &*rig.say(), "admin", GOOD, true, &Want::default()).await;
        assert_eq!(code, EXIT_SETTINGS, "{}", rig.said());
        assert!(rig.said().contains("stream name=sub write_failed=1 code=200 frame=15 kbit=512 wanted_frame=10 wanted_kbit=192"), "{}", rig.said());
        // a camera without the message: skipped
        let rig = Rig::new(cam(GOOD, "1", "0", "0")).await;
        rig.state.lock().unwrap().enc = None;
        assert_eq!(review(&*rig.dial(), &*rig.say(), "admin", GOOD, true, &Want::default()).await, EXIT_OK, "{}", rig.said());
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

    fn eastern() -> Want {
        Want { name: Some("Front Gate 2".to_string()), west: Some(18000), dst_us: Some(true), date: Some("MDY".to_string()), now: Some(test_now), turned: None }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_zone_the_daylight_rule_and_both_names_are_set_and_read_back() {
        let rig = Rig::new(cam(GOOD, "1", "0", "0")).await;
        rig.state.lock().unwrap().enc = Some(("10".to_string(), "192".to_string()));
        // check first: everything said, nothing written
        assert_eq!(review(&*rig.dial(), &*rig.say(), "admin", GOOD, false, &eastern()).await, EXIT_OK, "{}", rig.said());
        assert!(rig.writes().is_empty(), "{:?}", rig.seen());
        let said = rig.said();
        for line in ["dst enable=0 us_rule=0 wanted=us changed=0", "clock west=28800 off_secs=0 date=\"DMY\" wanted_west=18000 wanted_date=MDY changed=0", "name device=\"Camera1\" wanted=\"Front Gate 2\" changed=0", "name_on_picture is=\"Camera1\" wanted=\"Front Gate 2\" changed=0"] {
            assert!(said.contains(line), "{} missing in:\n{}", line, said);
        }
        rig.said.lock().unwrap().clear();

        assert_eq!(review(&*rig.dial(), &*rig.say(), "admin", GOOD, true, &eastern()).await, EXIT_OK, "{}", rig.said());
        assert_eq!(rig.writes(), vec![107, 105, 45]); // the daylight rule before the clock; never a format
        let said = rig.said();
        for line in ["dst enable=1 us_rule=1 wanted=us changed=1", "clock west=18000 off_secs=0 date=\"MDY\" wanted_west=18000 wanted_date=MDY changed=1", "name device=\"Front Gate 2\" wanted=\"Front Gate 2\" changed=1", "name_on_picture is=\"Front Gate 2\" wanted=\"Front Gate 2\" changed=1", "setting name=lockout enable=1 tries=10 secs=300 wanted=1 changed=0"] {
            assert!(said.contains(line), "{} missing in:\n{}", line, said);
        }
        {
            let cam = rig.state.lock().unwrap();
            assert_eq!((cam.west, cam.skew, cam.dev_name.as_str(), cam.osd_name.as_str(), cam.date.as_str()), (18000, 0, "Front Gate 2", "Front Gate 2", "MDY"));
            let dst: Vec<(&str, &str)> = cam.dst.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
            assert_eq!(dst, DST_US.to_vec());
        }
        // again: all of it is right, nothing is written
        rig.state.lock().unwrap().seen.clear();
        assert_eq!(review(&*rig.dial(), &*rig.say(), "admin", GOOD, true, &eastern()).await, EXIT_OK, "{}", rig.said());
        assert!(rig.writes().is_empty(), "{:?}", rig.seen());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_clock_that_is_off_and_a_lock_that_is_off_are_set_without_being_asked() {
        // 90 s slow, in daylight-saving time, the zone left as it is
        let rig = Rig::new(cam(GOOD, "1", "0", "0")).await;
        {
            let mut cam = rig.state.lock().unwrap();
            cam.enc = Some(("10".to_string(), "192".to_string()));
            cam.skew = -90;
            cam.is_dst = true;
        }
        let want = Want { now: Some(test_now), ..Want::default() };
        assert_eq!(review(&*rig.dial(), &*rig.say(), "admin", GOOD, true, &want).await, EXIT_OK, "{}", rig.said());
        assert_eq!(rig.writes(), vec![105]);
        assert!(rig.said().contains("clock west=28800 off_secs=0 date=\"DMY\" wanted_west=28800 wanted_date=asis changed=1"), "{}", rig.said());
        {
            let cam = rig.state.lock().unwrap();
            assert_eq!((cam.west, cam.skew, cam.dev_name.as_str()), (28800, 0, "Camera1"));
        }

        // a clock within the slack is left alone; a lock that is off is turned on
        let rig = Rig::new(cam(GOOD, "1", "0", "0")).await;
        {
            let mut cam = rig.state.lock().unwrap();
            cam.enc = Some(("10".to_string(), "192".to_string()));
            cam.skew = 4;
        }
        assert_eq!(review(&*rig.dial(), &*rig.say(), "admin", GOOD, true, &want).await, EXIT_OK, "{}", rig.said());
        assert!(rig.writes().is_empty() && rig.said().contains("clock west=28800 off_secs=4 date=\"DMY\" wanted_west=28800 wanted_date=asis changed=0"), "{}", rig.said());
        rig.state.lock().unwrap().lock = "0".to_string();
        assert_eq!(review(&*rig.dial(), &*rig.say(), "admin", GOOD, true, &Want::default()).await, EXIT_OK, "{}", rig.said());
        assert_eq!((rig.writes(), rig.state.lock().unwrap().lock.as_str()), (vec![105], "1"));
        assert!(rig.said().contains("setting name=lockout enable=1 tries=10 secs=300 wanted=1 changed=1"), "{}", rig.said());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_camera_that_learns_late_that_it_is_summer_and_one_whose_clock_was_never_set() {
        // July: the rule is new to the camera, and it says "daylight-saving time" only after the clock was written
        let rig = Rig::new(cam(GOOD, "1", "0", "0")).await;
        {
            let mut cam = rig.state.lock().unwrap();
            cam.enc = Some(("10".to_string(), "192".to_string()));
            cam.summer = true;
        }
        assert_eq!(review(&*rig.dial(), &*rig.say(), "admin", GOOD, true, &eastern()).await, EXIT_OK, "{}", rig.said());
        assert_eq!(rig.writes(), vec![107, 105, 105, 45]); // the second 105 with what the camera then said
        {
            let cam = rig.state.lock().unwrap();
            assert_eq!((cam.west, cam.skew, cam.is_dst), (18000, 0, true));
        }
        assert!(rig.said().contains("clock west=18000 off_secs=0 date=\"MDY\" wanted_west=18000 wanted_date=MDY changed=1"), "{}", rig.said());

        // a clock at 1970 is far off, not unreadable: it is set
        let rig = Rig::new(cam(GOOD, "1", "0", "0")).await;
        {
            let mut cam = rig.state.lock().unwrap();
            cam.enc = Some(("10".to_string(), "192".to_string()));
            cam.skew = 86400 + 28800 - test_now(); // 1970-01-02 00:00 on its wall
        }
        let want = Want { now: Some(test_now), ..Want::default() };
        assert_eq!(review(&*rig.dial(), &*rig.say(), "admin", GOOD, false, &want).await, EXIT_OK, "{}", rig.said());
        assert!(rig.said().contains(&format!("clock west=28800 off_secs={} ", 86400 + 28800 - test_now())) && rig.writes().is_empty(), "{}", rig.said());
        assert_eq!(review(&*rig.dial(), &*rig.say(), "admin", GOOD, true, &want).await, EXIT_OK, "{}", rig.said());
        assert_eq!((rig.writes(), rig.state.lock().unwrap().skew), (vec![105], 0));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_zone_the_camera_does_not_keep_and_a_camera_without_the_setting() {
        let rig = Rig::new(cam(GOOD, "1", "0", "0")).await;
        rig.state.lock().unwrap().enc = Some(("10".to_string(), "192".to_string()));
        rig.state.lock().unwrap().keeps_zone = true;
        let want = Want { west: Some(18000), now: Some(test_now), ..Want::default() };
        assert_eq!(review(&*rig.dial(), &*rig.say(), "admin", GOOD, true, &want).await, EXIT_SETTINGS, "{}", rig.said());
        assert!(rig.said().contains("clock write_failed=1 code=200 west=28800"), "{}", rig.said());

        let rig = Rig::new(cam(GOOD, "1", "0", "0")).await;
        rig.state.lock().unwrap().enc = Some(("10".to_string(), "192".to_string()));
        rig.state.lock().unwrap().general = false;
        assert_eq!(review(&*rig.dial(), &*rig.say(), "admin", GOOD, true, &want).await, EXIT_OK, "{}", rig.said());
        assert!(rig.said().contains("clock unread=1 code=400") && rig.said().contains("setting name=lockout unknown=1") && rig.writes().is_empty(), "{}", rig.said());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_picture_is_turned_in_the_camera_only_when_asked_and_read_back() {
        let turned = |w: Option<bool>| Want { turned: w, ..Want::default() };
        let rig = Rig::new(cam(GOOD, "1", "0", "0")).await;
        assert_eq!(review(&*rig.dial(), &*rig.say(), "admin", GOOD, true, &turned(None)).await, EXIT_OK);
        assert!(rig.said().contains("turn mirror=0 flip=0 wanted=asis changed=0"), "{:?}", rig.said());
        assert_eq!(review(&*rig.dial(), &*rig.say(), "admin", GOOD, false, &turned(Some(true))).await, EXIT_OK);
        assert!(!rig.seen().contains(&25), "a check writes nothing");
        assert_eq!(review(&*rig.dial(), &*rig.say(), "admin", GOOD, true, &turned(Some(true))).await, EXIT_OK);
        assert!(rig.said().contains("turn mirror=1 flip=1 wanted=180 changed=1"), "{:?}", rig.said());
        assert_eq!(review(&*rig.dial(), &*rig.say(), "admin", GOOD, true, &turned(Some(false))).await, EXIT_OK);
        assert!(rig.said().contains("turn mirror=0 flip=0 wanted=0 changed=1"), "{:?}", rig.said());
        // one that says yes and does not turn is a failure; a model without the setting is not
        rig.state.lock().unwrap().stuck.push(25);
        assert_eq!(review(&*rig.dial(), &*rig.say(), "admin", GOOD, true, &turned(Some(true))).await, EXIT_SETTINGS);
        assert!(rig.said().contains("turn write_failed=1 code=200 mirror=0 flip=0 wanted=180"), "{:?}", rig.said());
        rig.state.lock().unwrap().turn = None;
        assert_eq!(review(&*rig.dial(), &*rig.say(), "admin", GOOD, true, &turned(Some(true))).await, EXIT_OK);
        assert_eq!(wants(&["turn=180".to_string()]).unwrap().turned, Some(true));
        assert!(wants(&["turn=90".to_string()]).is_err());
    }

    #[test]
    fn a_battery_is_one_line_of_plain_words() {
        // a real camera's answer, running on its battery pack
        let xml = format!("{XML}<body>\n<BatteryInfo version=\"1.1\">\n<channelId>0</channelId>\n<chargeStatus>none</chargeStatus>\n<adapterStatus>none</adapterStatus>\n<voltage>8272</voltage>\n<current>-238</current>\n<temperature>18</temperature>\n<batteryPercent>100</batteryPercent>\n<lowPower>0</lowPower>\n<batteryVersion>2</batteryVersion>\n</BatteryInfo>\n</body>");
        assert_eq!(battery_line(&xml).unwrap(), "percent=100 charge=none adapter=none low=0 mv=8272 ma=-238 temp=18");
        assert_eq!(battery_line("<batteryPercent>7</batteryPercent><chargeStatus>a b=1</chargeStatus>").unwrap(), "percent=7 charge=unknown adapter=unknown");
        assert!(battery_line("<batteryPercent>101</batteryPercent>").is_none());
        assert!(battery_line("<body></body>").is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_card_is_formatted_only_by_its_own_job_and_proved_by_its_free_space() {
        let rig = Rig::new(cam(GOOD, "1", "0", "0")).await;
        assert_eq!(format_card(&*rig.dial(), &*rig.say(), "admin", GOOD).await, EXIT_OK, "{}", rig.said());
        let said = rig.said();
        for line in ["before card present=1 format=1 mount=1 size_mb=488095 free_mb=658", "formatting", "after card present=1 format=1 mount=1 size_mb=488095 free_mb=487327", "format_done"] {
            assert!(said.contains(line), "{} missing in:\n{}", line, said);
        }
        assert_eq!(rig.writes(), vec![103], "nothing but the format changes the camera");

        // the camera says no: said, and the card is as it was
        let rig = Rig::new(cam(GOOD, "1", "0", "0")).await;
        rig.state.lock().unwrap().on103 = 400;
        assert_eq!(format_card(&*rig.dial(), &*rig.say(), "admin", GOOD).await, EXIT_FAILED);
        assert!(rig.said().contains("format_failed why=refused code=400"), "{}", rig.said());
        assert_eq!(rig.state.lock().unwrap().card_free, Some(690_421_760));

        // the camera says yes but goes on telling this session the old figure: a new login sees the empty card
        let rig = Rig::new(cam(GOOD, "1", "0", "0")).await;
        rig.state.lock().unwrap().card_stale = true;
        assert_eq!(format_card(&*rig.dial(), &*rig.say(), "admin", GOOD).await, EXIT_OK, "{}", rig.said());
        let said = rig.said();
        assert!(said.contains("format_recheck why=same_figure_in_this_session") && said.contains("after card present=1 format=1 mount=1 size_mb=488095 free_mb=487327") && said.contains("format_done"), "{}", said);
        assert_eq!((rig.writes(), rig.state.lock().unwrap().logins), (vec![103], 2)); // one format, never a second

        // the camera says nothing and the card does not change: not called done, whatever room it had
        for free in [690_421_760u64, 500_000_000_000] {
            let rig = Rig::new(cam(GOOD, "1", "0", "0")).await;
            rig.state.lock().unwrap().on103 = 0;
            rig.state.lock().unwrap().card_free = Some(free);
            assert_eq!(format_card(&*rig.dial(), &*rig.say(), "admin", GOOD).await, EXIT_FAILED);
            assert!(rig.said().contains("format_failed why=no_answer_state_unknown") && !rig.said().contains("format_done"), "{}", rig.said());
        }

        // no card, and a wrong password: no format is sent
        let rig = Rig::new(cam(GOOD, "1", "0", "0")).await;
        rig.state.lock().unwrap().card_free = None;
        assert_eq!(format_card(&*rig.dial(), &*rig.say(), "admin", GOOD).await, EXIT_FAILED);
        assert!(rig.said().contains("format_failed why=no_card") && rig.writes().is_empty(), "{}", rig.said());
        let rig = Rig::new(cam(GOOD, "1", "0", "0")).await;
        assert_eq!(format_card(&*rig.dial(), &*rig.say(), "admin", "Not-The-One-7").await, EXIT_FAILED);
        assert_eq!(rig.seen(), vec![1]);
    }

    #[test]
    fn the_words_after_a_job() {
        let w = |words: &[&str]| wants(&words.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(w(&[]), Ok(Want::default()));
        assert_eq!(w(&["zone=18000", "name=Front Gate 2", "dst=us"]), Ok(Want { name: Some("Front Gate 2".to_string()), west: Some(18000), dst_us: Some(true), date: None, now: None, turned: None }));
        assert_eq!(w(&["dst=off", "zone=-19800", "date=mdy"]), Ok(Want { name: None, west: Some(-19800), dst_us: Some(false), date: Some("MDY".to_string()), now: None, turned: None }));
        for bad in [
            vec!["admin"],
            vec!["zone=18001"],
            vec!["zone=east"],
            vec!["zone=90000"],
            vec!["zone=18000", "zone=18000"],
            vec!["dst=eu"],
            vec!["date=MDY"],
            vec!["name="],
            vec!["name= lead"],
            vec!["name=a<b"],
            vec!["name=quote\"d"],
            vec!["name=x\ny"],
            vec!["name=12345678901234567890123456789012"],
            vec!["port=1"],
        ] {
            assert!(w(&bad).is_err(), "{:?}", bad);
        }
    }

    #[test]
    fn a_clock_is_read_and_a_date_goes_both_ways() {
        let xml = "<body><SystemGeneral version=\"1.1\"><timeZone>28800</timeZone><year>2026</year><month>12</month><day>8</day><hour>7</hour><minute>47</minute><second>32</second></SystemGeneral></body>";
        assert_eq!(clock(xml), Some((test_now() - 28800, 28800)));
        assert_eq!(clock(&xml.replace("<year>2026", "<year>1999")), None); // no time set
        // the time ask: in daylight-saving time the wall clock is an hour ahead of the zone
        assert_eq!(clock_to_utc(xml), Some((test_now() - 28800, 28800)));
        let summer = xml.replace("</SystemGeneral>", "<isDst>1</isDst></SystemGeneral>").replace("<hour>7", "<hour>8");
        assert_eq!(clock_to_utc(&summer), Some((test_now() - 28800 + 3600, 28800 - 3600)));
        assert_eq!(clock_to_utc(&summer).map(|(local, add)| local + add), Some(test_now()));
        assert_eq!(clock_to_utc(&xml.replace("</SystemGeneral>", "<isDst>0</isDst></SystemGeneral>")), Some((test_now() - 28800, 28800)));
        assert_eq!(clock(&xml.replace("<month>12", "<month>13")), None);
        assert_eq!(clock(&xml.replace("<second>32</second>", "")), None);
        for days in [-1, 0, 59, 60, 19_000, 20_795, 20_796, 47_540] {
            let (y, m, d) = civil_from_days(days);
            assert_eq!(days_from_civil(y, m, d), days);
        }
        assert_eq!(civil_from_days(20_795), (2026, 12, 8));
        assert_eq!((civil_from_days(19_782), civil_from_days(19_783)), ((2024, 2, 29), (2024, 3, 1)));
    }

    #[test]
    fn a_field_is_found_inside_its_own_section_only() {
        let xml = "<body><OsdDatetime version=\"1.1\"><enable>1</enable></OsdDatetime><OsdChannelName version=\"1.1\"><name>Camera1</name><enable>0</enable></OsdChannelName><Osd><name>x</name></Osd></body>";
        assert_eq!(text_in(xml, "OsdChannelName", "name").as_deref(), Some("Camera1"));
        assert_eq!(text_in(xml, "OsdChannelName", "enable").as_deref(), Some("0"));
        assert_eq!(text_in(xml, "Osd", "name").as_deref(), Some("x")); // not the longer tags that start the same
        assert_eq!(text_in(xml, "OsdDatetime", "name"), None);
        assert_eq!(text_in(xml, "Missing", "name"), None);
        assert_eq!(with_fields(xml, "OsdChannelName", &[("name", "A B".to_string()), ("enable", "1".to_string())]).unwrap(), xml.replace("Camera1", "A B").replace("<enable>0", "<enable>1"));
        assert!(with_fields(xml, "OsdChannelName", &[("nope", "1".to_string())]).is_none());
        assert_eq!(shown("a<b>\n\"c\" d"), "\"a?b???c? d\"");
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
