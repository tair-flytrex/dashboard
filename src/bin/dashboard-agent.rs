//! Dashboard Agent: the background app that holds the macOS permissions for
//! Calendar and Mail, so the terminal running `dashboard` needs none.
//!
//! It runs from `Dashboard Agent.app` (see `install-agent.sh`), started by the
//! dashboard, and answers it over a Unix socket. One request per connection,
//! one line each:
//!
//!   `calendar START END`  events between two Unix timestamps. The answer is
//!                         `events`, then one line per event (tab-separated:
//!                         start, end, all-day 0/1, red, green, blue, title);
//!                         or `waiting`, `denied`, `refused REASON`.
//!   `mail`                `checking`, `not-running`, `unread COUNT` or
//!                         `failed REASON`.
//!
//! It also watches the inbox for Cibus receipts: one saying the workplace paid
//! the daily ₪40 records that day's cibus as used (in the file the dashboard
//! reads) and goes to the trash.
//!
//! It quits once nobody has asked anything for a minute.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::Bool;
use objc2_core_graphics::CGColor;
use objc2_event_kit::{EKAuthorizationStatus, EKEntityType, EKEventStore};
use objc2_foundation::{NSDate, NSError};

/// Must match `agent_socket` in the dashboard.
fn socket_file() -> PathBuf {
    let home = std::env::var_os("HOME").unwrap_or_default();
    PathBuf::from(home).join(".cache/dashboard/agent.sock")
}

/// Quit after this long without a request.
const IDLE: Duration = Duration::from_secs(60);

// ---------------------------------------------------------------- calendar

type Rgb = (u8, u8, u8);

/// For events whose calendar has no usable colour.
const DEFAULT_EVENT_COLOR: Rgb = (3, 155, 229);

/// A calendar colour as RGB bytes, if it is an RGB or grey colour.
fn rgb_bytes(color: &CGColor) -> Option<Rgb> {
    let count = CGColor::number_of_components(Some(color));
    let parts = CGColor::components(Some(color));
    if parts.is_null() {
        return None;
    }
    // The last component is alpha.
    let parts = unsafe { std::slice::from_raw_parts(parts, count) };
    let byte = |part: f64| (part.clamp(0.0, 1.0) * 255.0).round() as u8;
    match *parts {
        [red, green, blue, _] => Some((byte(red), byte(green), byte(blue))),
        [grey, _] => Some((byte(grey), byte(grey), byte(grey))),
        _ => None,
    }
}

/// Set once macOS has answered the access request: `None` on success,
/// otherwise the reason it gave.
static ACCESS_ANSWER: Mutex<Option<Option<String>>> = Mutex::new(None);

/// Asks macOS for Calendar access; shows the system prompt the first time.
/// The returned store must stay alive while the prompt is open.
fn request_calendar_access() -> Retained<EKEventStore> {
    let store = unsafe { EKEventStore::new() };
    let done = RcBlock::new(|granted: Bool, error: *mut NSError| {
        let reason = match unsafe { error.as_ref() } {
            _ if granted.as_bool() => None,
            Some(error) => Some(error.localizedDescription().to_string()),
            None => Some("no reason given".to_string()),
        };
        *ACCESS_ANSWER.lock().unwrap() = Some(reason);
    });
    unsafe { store.requestFullAccessToEventsWithCompletion(RcBlock::as_ptr(&done)) };
    store
}

/// Keeps an answer to one line (and titles to one field).
fn one_line(text: &str) -> String {
    text.replace(['\n', '\r', '\t'], " ")
}

/// The answer to `calendar START END`: the events between the two timestamps,
/// from the calendars set up in macOS (including Google accounts added under
/// Internet Accounts).
fn calendar_answer(start: i64, end: i64) -> String {
    objc2::rc::autoreleasepool(|_| unsafe {
        let status = EKEventStore::authorizationStatusForEntityType(EKEntityType::Event);
        if status == EKAuthorizationStatus::NotDetermined {
            return match ACCESS_ANSWER.lock().unwrap().clone() {
                Some(Some(reason)) => format!("refused {}\n", one_line(&reason)),
                _ => "waiting\n".to_string(),
            };
        }
        if status != EKAuthorizationStatus::FullAccess {
            return "denied\n".to_string();
        }

        // A fresh store each time, so changes synced since the last fetch show up.
        let store = EKEventStore::new();
        let predicate = store.predicateForEventsWithStartDate_endDate_calendars(
            &NSDate::dateWithTimeIntervalSince1970(start as f64),
            &NSDate::dateWithTimeIntervalSince1970(end as f64),
            None,
        );
        let mut answer = "events\n".to_string();
        for event in store.eventsMatchingPredicate(&predicate).iter() {
            let (red, green, blue) = event
                .calendar()
                .and_then(|calendar| calendar.CGColor())
                .and_then(|color| rgb_bytes(&color))
                .unwrap_or(DEFAULT_EVENT_COLOR);
            answer.push_str(&format!(
                "{}\t{}\t{}\t{red}\t{green}\t{blue}\t{}\n",
                event.startDate().timeIntervalSince1970() as i64,
                event.endDate().timeIntervalSince1970() as i64,
                event.isAllDay() as u8,
                one_line(&event.title().to_string()),
            ));
        }
        answer
    })
}

// ---------------------------------------------------------------- mail

/// The latest answer to `mail`, kept fresh by `watch_mail`.
static MAIL: Mutex<String> = Mutex::new(String::new());

/// Asks Mail.app, without launching it, for one snapshot of the inbox: its
/// unread count, then for each message Cibus sent a record separator and the
/// message's id, read status and raw source, with unit separators between.
/// Counting and listing together lets a receipt be taken out of the count it
/// was counted in, so it never shows up as new mail.
const MAIL_SCRIPT: &str = r#"if application "Mail" is running then
    tell application "Mail"
        set answer to (unread count of inbox) as text
        repeat with each in (every message of inbox whose sender contains "notifications.pluxee.co.il")
            set answer to answer & (character id 30) & (id of each) & (character id 31) & (read status of each) & (character id 31) & (source of each)
        end repeat
        return answer
    end tell
else
    return "not running"
end if"#;

/// Tells Mail.app to sync with its servers. Left alone in the background it
/// hears about new mail but not about mail read elsewhere (say, in Gmail).
/// Mail syncs in its own time; a later count picks up the result.
const MAIL_SYNC_SCRIPT: &str = r#"if application "Mail" is running then
    tell application "Mail"
        check for new mail
        repeat with each in (every imap account whose enabled is true)
            synchronize with each
        end repeat
    end tell
end if"#;

/// Unread counts between two syncs: one sync every 30 seconds.
const MAIL_SYNC_EVERY: u32 = 3;

/// osascript is our child, so macOS counts its control of Mail as ours.
fn fetch_mail(sync: bool) -> String {
    let mut command = Command::new("/usr/bin/osascript");
    if sync {
        command.args(["-e", MAIL_SYNC_SCRIPT]);
    }
    let output = match command.args(["-e", MAIL_SCRIPT]).output() {
        Ok(output) => output,
        Err(err) => return format!("failed osascript: {err}"),
    };
    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stderr);
        return format!("failed {}", error.trim().lines().last().unwrap_or("osascript failed"));
    }
    let answer = String::from_utf8_lossy(&output.stdout);
    let mut records = answer.split('\u{1e}');
    let count = match records.next().unwrap_or_default().trim() {
        "not running" => return "not-running".to_string(),
        count => match count.parse::<u32>() {
            Ok(count) => count,
            Err(_) => return format!("failed unexpected answer from Mail: {}", one_line(count)),
        },
    };
    // Receipts are dealt with here and now, and never reported as unread.
    let receipts = records.filter(|message| take_receipt(message)).count() as u32;
    format!("unread {}", count.saturating_sub(receipts))
}

/// Keeps `MAIL` fresh from a background thread: Mail can take seconds to
/// answer (or wait on a permission prompt), which must not hold up requests.
/// Each round also deals with any Cibus receipts (see `fetch_mail`).
fn watch_mail() {
    *MAIL.lock().unwrap() = "checking".to_string();
    std::thread::spawn(|| {
        for round in 0.. {
            let mail = fetch_mail(round % MAIL_SYNC_EVERY == 0);
            *MAIL.lock().unwrap() = mail;
            std::thread::sleep(Duration::from_secs(10));
        }
    });
}

// ---------------------------------------------------------------- cibus

/// The workplace's daily share; a receipt counts when it paid exactly this.
const CIBUS_AMOUNT: f64 = 40.0;

/// "The workplace's share:" — the amount follows it in a receipt.
const WORKPLACE_SHARE: &str = "השתתפות מקום העבודה:";

/// "Bought on:" — the date follows it, as DD/MM/YYYY.
const BOUGHT_ON: &str = "נרכש ב:";

/// Must match `cibus_file` in the dashboard.
fn cibus_file() -> PathBuf {
    let home = std::env::var_os("HOME").unwrap_or_default();
    PathBuf::from(home).join(".cache/dashboard/cibus-used.txt")
}

/// Today's local date in the given `strftime` format.
fn today(format: &str) -> String {
    let format = std::ffi::CString::new(format).unwrap();
    let mut buf = [0u8; 64];
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut tm);
        let len = libc::strftime(buf.as_mut_ptr().cast(), buf.len(), format.as_ptr(), &tm);
        String::from_utf8_lossy(&buf[..len]).into_owned()
    }
}

/// The readable text of a raw message: quoted-printable decoded, HTML tags
/// replaced by spaces. Rough, but enough to find a label and what follows it.
fn readable(source: &str) -> String {
    let bytes = source.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let hex = |byte: u8| (byte as char).to_digit(16).map(|digit| digit as u8);
        match bytes[at..] {
            // A soft line break: the line carries on.
            [b'=', b'\r', b'\n', ..] => at += 3,
            [b'=', b'\r' | b'\n', ..] => at += 2,
            [b'=', high, low, ..] if hex(high).is_some() && hex(low).is_some() => {
                decoded.push(hex(high).unwrap() * 16 + hex(low).unwrap());
                at += 3;
            }
            [byte, ..] => {
                decoded.push(byte);
                at += 1;
            }
            [] => unreachable!(),
        }
    }
    let mut text = String::new();
    let mut in_tag = false;
    for letter in String::from_utf8_lossy(&decoded).chars() {
        match letter {
            '<' => in_tag = true,
            '>' if in_tag => {
                in_tag = false;
                text.push(' ');
            }
            _ if !in_tag => text.push(letter),
            _ => {}
        }
    }
    text.replace("&nbsp;", " ")
}

/// The first word after `label` in `text` that starts with a digit, if it
/// comes soon after; trimmed of anything else around it (such as ₪).
fn value_after<'a>(text: &'a str, label: &str) -> Option<&'a str> {
    let rest = &text[text.find(label)? + label.len()..];
    let is_part = |letter: char| letter.is_ascii_digit() || matches!(letter, '.' | '/');
    let start = rest.find(|letter: char| letter.is_ascii_digit())?;
    if rest[..start].chars().count() > 20 {
        return None;
    }
    let rest = &rest[start..];
    Some(&rest[..rest.find(|letter| !is_part(letter)).unwrap_or(rest.len())])
}

/// If the message is a receipt on which the workplace paid the daily amount,
/// the day it is for, as DD/MM/YYYY.
fn receipt_day(source: &str) -> Option<String> {
    let text = readable(source);
    let paid: f64 = value_after(&text, WORKPLACE_SHARE)?.parse().ok()?;
    let day = value_after(&text, BOUGHT_ON)?;
    let is_date = day.len() == 10 && day.split('/').filter(|part| part.parse::<u32>().is_ok()).count() == 3;
    (paid == CIBUS_AMOUNT && is_date).then(|| day.to_string())
}

/// Deals with one message from Cibus, as `MAIL_SCRIPT` lists it. A receipt
/// for today records today's cibus as used; every receipt then goes to the
/// trash. Other mail from Cibus, and anything that fails on the way, is left
/// as it is for the next round. True if an unread message was taken, which
/// the unread count should therefore leave out.
fn take_receipt(message: &str) -> bool {
    let mut fields = message.splitn(3, '\u{1f}');
    let (Some(id), Some(read), Some(source)) = (fields.next(), fields.next(), fields.next())
    else {
        return false;
    };
    let Ok(id) = id.trim().parse::<i64>() else { return false };
    let Some(day) = receipt_day(source) else { return false };
    if day == today("%d/%m/%Y") {
        let file = cibus_file();
        if let Some(dir) = file.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        // Not recorded: keep the receipt, to try again.
        if std::fs::write(file, format!("{}\n", today("%Y-%m-%d"))).is_err() {
            return false;
        }
    }
    // In Mail, deleting a message moves it to the trash.
    let trash =
        format!("tell application \"Mail\" to delete (every message of inbox whose id is {id})");
    let _ = Command::new("/usr/bin/osascript").args(["-e", &trash]).output();
    read.trim() == "false"
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The parts of a real receipt that matter, as they come in the source.
    fn receipt(day: &str, workplace: &str) -> String {
        format!(
            "Content-Transfer-Encoding: quoted-printable\r\n\r\n\
             yle=3D\"font-weight=\r\n\
             :700\">=D7=A0=D7=A8=D7=9B=D7=A9 =D7=91:</span><br><span st=\r\n\
             yle=3D\"color:#f16670\">{day}</span></td></tr>\r\n\
             <span style=3D\"font-weight:700\">=D7=94=D7=97=\r\n\
             =D7=99=D7=95=D7=91 =D7=91=D7=A1=D7=99=D7=91=D7=95=D7=A1 =D7=A9=D7=9C=D7=9A:=\r\n\
             </span><br><span style=3D\"color:#f16670\">=E2=82=AA55.00</span><br>=D7=94=D7=\r\n\
             =A9=D7=AA=D7=AA=D7=A4=D7=95=D7=AA =D7=9E=D7=A7=D7=95=D7=9D =D7=94=D7=A2=D7=\r\n\
             =91=D7=95=D7=93=D7=94:<br><span style=3D\"color:#f16670\">=E2=82=AA{workplace}</spa=\r\n\
             n><br>=D7=94=D7=94=D7=A9=D7=AA=D7=AA=D7=A4=D7=95=D7=AA =D7=A9=D7=9C=D7=99:<=\r\n\
             br><span style=3D\"color:#f16670\">=E2=82=AA15.0</span> </td></tr>\r\n"
        )
    }

    #[test]
    fn receipts() {
        assert_eq!(receipt_day(&receipt("29/11/2026", "40.00")).as_deref(), Some("29/11/2026"));
        // Bare line feeds or carriage returns, as osascript may hand them over.
        let source = receipt("29/11/2026", "40.00");
        assert!(receipt_day(&source.replace("\r\n", "\n")).is_some());
        assert!(receipt_day(&source.replace("\r\n", "\r")).is_some());
        // The workplace paid another amount, or nothing.
        assert_eq!(receipt_day(&receipt("29/11/2026", "25.00")), None);
        assert_eq!(receipt_day(&receipt("29/11/2026", "0.0")), None);
        assert_eq!(receipt_day("Subject: hello\r\n\r\nNot a receipt."), None);
    }
}

// ---------------------------------------------------------------- main

fn answer(request: &str) -> String {
    let words: Vec<&str> = request.split_whitespace().collect();
    match words[..] {
        ["calendar", start, end] => match (start.parse(), end.parse()) {
            (Ok(start), Ok(end)) => calendar_answer(start, end),
            _ => "refused bad request\n".to_string(),
        },
        ["mail"] => format!("{}\n", MAIL.lock().unwrap()),
        _ => "failed bad request\n".to_string(),
    }
}

fn serve(stream: UnixStream) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    let mut request = String::new();
    BufReader::new(&stream).read_line(&mut request)?;
    (&stream).write_all(answer(&request).as_bytes())
}

fn main() {
    let socket = socket_file();
    // Another agent is already answering: leave it to it.
    if UnixStream::connect(&socket).is_ok() {
        return;
    }
    // Otherwise any socket file there is left over from an agent that died.
    let _ = std::fs::remove_file(&socket);
    if let Some(dir) = socket.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let listener = match UnixListener::bind(&socket) {
        Ok(listener) => listener,
        Err(err) => {
            eprintln!("dashboard-agent: {}: {err}", socket.display());
            std::process::exit(1);
        }
    };
    // Only this user may ask.
    let _ = std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600));

    let _access_request = request_calendar_access();
    watch_mail();

    static LAST_REQUEST: Mutex<Option<Instant>> = Mutex::new(None);
    *LAST_REQUEST.lock().unwrap() = Some(Instant::now());
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(Duration::from_secs(5));
            if LAST_REQUEST.lock().unwrap().is_some_and(|at| at.elapsed() >= IDLE) {
                let _ = std::fs::remove_file(&socket);
                std::process::exit(0);
            }
        }
    });

    for stream in listener.incoming().flatten() {
        *LAST_REQUEST.lock().unwrap() = Some(Instant::now());
        let _ = serve(stream);
    }
}
