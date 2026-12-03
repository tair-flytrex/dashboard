//! Dashboard Agent: the background app that holds the macOS permissions for
//! Calendar, Mail and Accessibility, so the terminal running `dashboard`
//! needs none.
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
//!   `slack`               `checking`, `no-access`, `not-running` or
//!                         `badge TEXT`: the badge on Slack's Dock icon, a
//!                         count of mentions and direct messages, `•` for
//!                         other unread messages, or nothing at all.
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
use core_foundation::array::CFArray;
use core_foundation::base::{CFType, CFTypeRef, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
use core_foundation::string::{CFString, CFStringRef};
use objc2::rc::Retained;
use objc2::runtime::Bool;
use objc2_core_graphics::CGColor;
use objc2_event_kit::{EKAuthorizationStatus, EKEntityType, EKEventStore};
use objc2_app_kit::NSRunningApplication;
use objc2_foundation::{NSDate, NSError, NSString};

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

// ---------------------------------------------------------------- slack

/// The latest answer to `slack`, kept fresh by `watch_slack`.
static SLACK: Mutex<String> = Mutex::new(String::new());

// The Accessibility API: how one app reads another's interface.
#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrustedWithOptions(options: CFDictionaryRef) -> u8;
    fn AXUIElementCreateApplication(pid: i32) -> CFTypeRef;
    fn AXUIElementCopyAttributeValue(element: CFTypeRef, attribute: CFStringRef, value: *mut CFTypeRef) -> i32;
}

/// Whether macOS lets us use the Accessibility API. With `prompt`, macOS
/// asks the user to allow it, if it is not allowed yet.
fn accessibility_allowed(prompt: bool) -> bool {
    let key = CFString::from_static_string("AXTrustedCheckOptionPrompt");
    let value = if prompt { CFBoolean::true_value() } else { CFBoolean::false_value() };
    let options = CFDictionary::from_CFType_pairs(&[(key, value)]);
    unsafe { AXIsProcessTrustedWithOptions(options.as_concrete_TypeRef()) != 0 }
}

/// One attribute of an interface element, if it has it.
fn attribute(element: &CFType, name: &'static str) -> Option<CFType> {
    let name = CFString::from_static_string(name);
    let mut value: CFTypeRef = std::ptr::null();
    let error = unsafe {
        AXUIElementCopyAttributeValue(element.as_CFTypeRef(), name.as_concrete_TypeRef(), &mut value)
    };
    (error == 0 && !value.is_null()).then(|| unsafe { CFType::wrap_under_create_rule(value) })
}

/// The elements inside an interface element.
fn children(element: &CFType) -> Vec<CFType> {
    let Some(list) = attribute(element, "AXChildren").and_then(|list| list.downcast_into::<CFArray>())
    else {
        return Vec::new();
    };
    list.iter().map(|item| unsafe { CFType::wrap_under_get_rule(*item) }).collect()
}

/// The Dock as an interface element, if it is running.
fn dock() -> Option<CFType> {
    let pid = objc2::rc::autoreleasepool(|_| {
        let apps = NSRunningApplication::runningApplicationsWithBundleIdentifier(&NSString::from_str(
            "com.apple.dock",
        ));
        apps.iter().next().map(|app| app.processIdentifier())
    })?;
    let dock = unsafe { AXUIElementCreateApplication(pid) };
    (!dock.is_null()).then(|| unsafe { CFType::wrap_under_create_rule(dock) })
}

/// The answer to `slack`, read off Slack's icon in the Dock: the Dock holds
/// a list of icons, each with a title and, when it is badged, a status label.
fn fetch_slack() -> String {
    if !accessibility_allowed(false) {
        return "no-access".to_string();
    }
    let icons = dock().iter().flat_map(children).flat_map(|list| children(&list)).collect::<Vec<_>>();
    let text = |icon: &CFType, name| {
        attribute(icon, name).and_then(|value| value.downcast_into::<CFString>()).map(|text| text.to_string())
    };
    let Some(slack) = icons.iter().find(|icon| text(icon, "AXTitle").as_deref() == Some("Slack")) else {
        return "not-running".to_string();
    };
    // An icon kept in the Dock is there whether or not its app runs.
    let running = attribute(slack, "AXIsApplicationRunning").and_then(|value| value.downcast_into::<CFBoolean>());
    if running.is_some_and(|running| running == CFBoolean::false_value()) {
        return "not-running".to_string();
    }
    format!("badge {}", one_line(&text(slack, "AXStatusLabel").unwrap_or_default())).trim_end().to_string()
}

/// Given as the only argument, the agent just reports, by its exit status,
/// whether it may use the Accessibility API.
const ACCESS_CHECK: &str = "--accessibility-allowed";

/// True if Accessibility access was given since we started. A running
/// process goes on being told it has none, so the one to ask is a new one.
fn accessibility_allowed_since() -> bool {
    let Ok(agent) = std::env::current_exe() else { return false };
    Command::new(agent).arg(ACCESS_CHECK).status().is_ok_and(|status| status.success())
}

/// Keeps `SLACK` fresh from a background thread: the Dock answers when it
/// gets to it, which must not hold up requests. Asks for Accessibility
/// access first, if we do not have it; once it is given, quits, for the
/// dashboard to start an agent that can use it.
fn watch_slack() {
    *SLACK.lock().unwrap() = "checking".to_string();
    let allowed = accessibility_allowed(true);
    std::thread::spawn(move || {
        loop {
            if !allowed && accessibility_allowed_since() {
                let _ = std::fs::remove_file(socket_file());
                std::process::exit(0);
            }
            let slack = fetch_slack();
            *SLACK.lock().unwrap() = slack;
            std::thread::sleep(Duration::from_secs(2));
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

    /// Prints what the Dock says about Slack. It needs Accessibility access
    /// for the terminal: `cargo test -- --ignored --nocapture slack`.
    #[test]
    #[ignore]
    fn slack() {
        println!("slack: {}", fetch_slack());
    }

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
        ["slack"] => format!("{}\n", SLACK.lock().unwrap()),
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
    if std::env::args().nth(1).as_deref() == Some(ACCESS_CHECK) {
        std::process::exit(if accessibility_allowed(false) { 0 } else { 1 });
    }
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
    watch_slack();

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
