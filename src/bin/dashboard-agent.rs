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

/// Asks Mail.app for its inbox unread count, without launching it.
const MAIL_SCRIPT: &str = r#"if application "Mail" is running then
    tell application "Mail" to get unread count of inbox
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
    let answer = String::from_utf8_lossy(&output.stdout);
    match answer.trim() {
        _ if !output.status.success() => {
            let error = String::from_utf8_lossy(&output.stderr);
            format!("failed {}", error.trim().lines().last().unwrap_or("osascript failed"))
        }
        "not running" => "not-running".to_string(),
        count => match count.parse::<u32>() {
            Ok(count) => format!("unread {count}"),
            Err(_) => format!("failed unexpected answer from Mail: {}", one_line(count)),
        },
    }
}

/// Keeps `MAIL` fresh from a background thread: Mail can take seconds to
/// answer (or wait on a permission prompt), which must not hold up requests.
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
