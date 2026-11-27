use std::io::{self, IsTerminal};
use std::path::PathBuf;
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use core_foundation::base::{CFType, TCFType};
use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
use core_foundation::number::CFNumber;
use core_foundation::string::{CFString, CFStringRef};
use core_graphics::geometry::CGRect;
use core_graphics::window::{
    copy_window_info, kCGNullWindowID, kCGWindowAlpha, kCGWindowBounds, kCGWindowLayer,
    kCGWindowListExcludeDesktopElements, kCGWindowListOptionOnScreenOnly, kCGWindowOwnerName,
    kCGWindowOwnerPID,
};
use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::Bool;
use objc2_app_kit::{NSApplicationActivationPolicy, NSRunningApplication};
use objc2_event_kit::{EKAuthorizationStatus, EKEntityType, EKEventStore};
use objc2_foundation::{NSDate, NSError};
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Flex, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Padding, Paragraph, Wrap};
use ratatui::{DefaultTerminal, Frame};

// ---------------------------------------------------------------- windows

struct App {
    name: String,
    pid: i64,
    windows: usize,
}

type Entry = CFDictionary<CFString, CFType>;

fn value(entry: &Entry, key: CFStringRef) -> Option<CFType> {
    let key = unsafe { CFString::wrap_under_get_rule(key) };
    entry.find(&key).map(|v| v.clone())
}

fn number(entry: &Entry, key: CFStringRef) -> Option<f64> {
    value(entry, key)?.downcast::<CFNumber>()?.to_f64()
}

fn string(entry: &Entry, key: CFStringRef) -> Option<String> {
    Some(value(entry, key)?.downcast::<CFString>()?.to_string())
}

/// True for apps that show up in the Dock; false for helpers and menu-bar agents.
fn is_regular_app(pid: i64) -> bool {
    objc2::rc::autoreleasepool(|_| {
        NSRunningApplication::runningApplicationWithProcessIdentifier(pid as i32)
            .is_some_and(|app| app.activationPolicy() == NSApplicationActivationPolicy::Regular)
    })
}

/// Lists apps with at least one window on screen, front-most first,
/// with the number of windows each has.
fn fetch_apps() -> Vec<App> {
    let options = kCGWindowListExcludeDesktopElements | kCGWindowListOptionOnScreenOnly;
    let Some(list) = copy_window_info(options, kCGNullWindowID) else {
        return Vec::new();
    };

    let mut apps: Vec<App> = Vec::new();
    for item in list.iter() {
        let entry: Entry = unsafe { CFDictionary::wrap_under_get_rule(*item as CFDictionaryRef) };

        // Layer 0 is where ordinary app windows live (not the menu bar, Dock, overlays).
        if unsafe { number(&entry, kCGWindowLayer) } != Some(0.0) {
            continue;
        }
        if unsafe { number(&entry, kCGWindowAlpha) } == Some(0.0) {
            continue;
        }
        // Skip invisible helper windows (tooltips, tab bars, 1px trackers).
        let bounds = unsafe { value(&entry, kCGWindowBounds) }
            .and_then(|v| v.downcast::<CFDictionary>())
            .and_then(|d| CGRect::from_dict_representation(&d));
        match bounds {
            Some(r) if r.size.width >= 100.0 && r.size.height >= 60.0 => {}
            _ => continue,
        }

        let pid = unsafe { number(&entry, kCGWindowOwnerPID) }.unwrap_or(0.0) as i64;
        match apps.iter_mut().find(|a| a.pid == pid) {
            Some(app) => app.windows += 1,
            None => apps.push(App {
                name: unsafe { string(&entry, kCGWindowOwnerName) }.unwrap_or_else(|| "?".into()),
                pid,
                windows: 1,
            }),
        }
    }
    apps.retain(|a| is_regular_app(a.pid));
    apps
}

/// "Name", or "Name (n)" when the app has more than one window.
fn label(app: &App) -> String {
    if app.windows > 1 {
        format!("{} ({})", app.name, app.windows)
    } else {
        app.name.clone()
    }
}

// ---------------------------------------------------------------- calendar

struct CalendarEvent {
    title: String,
    start: i64,
    end: i64,
    all_day: bool,
}

enum Calendar {
    Events(Vec<CalendarEvent>),
    /// The macOS permission prompt has not been answered yet.
    Waiting,
    Denied,
    /// macOS answered the access request without granting it or asking the user.
    Refused(String),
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

/// Start and end of the current local day, as Unix timestamps.
fn today_bounds() -> (i64, i64) {
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut tm);
        (tm.tm_hour, tm.tm_min, tm.tm_sec, tm.tm_isdst) = (0, 0, 0, -1);
        let start = libc::mktime(&mut tm);
        tm.tm_mday += 1;
        tm.tm_isdst = -1;
        (start, libc::mktime(&mut tm))
    }
}

/// Today's events from the calendars set up in macOS (including Google
/// accounts added under Internet Accounts): all-day first, then by start time.
fn fetch_calendar() -> Calendar {
    objc2::rc::autoreleasepool(|_| unsafe {
        let status = EKEventStore::authorizationStatusForEntityType(EKEntityType::Event);
        if status == EKAuthorizationStatus::NotDetermined {
            return match ACCESS_ANSWER.lock().unwrap().clone() {
                Some(Some(reason)) => Calendar::Refused(reason),
                _ => Calendar::Waiting,
            };
        }
        if status != EKAuthorizationStatus::FullAccess {
            return Calendar::Denied;
        }

        // A fresh store each time, so changes synced since the last fetch show up.
        let store = EKEventStore::new();
        let (start, end) = today_bounds();
        let predicate = store.predicateForEventsWithStartDate_endDate_calendars(
            &NSDate::dateWithTimeIntervalSince1970(start as f64),
            &NSDate::dateWithTimeIntervalSince1970(end as f64),
            None,
        );
        let mut events: Vec<CalendarEvent> = store
            .eventsMatchingPredicate(&predicate)
            .iter()
            .map(|event| CalendarEvent {
                title: event.title().to_string(),
                start: event.startDate().timeIntervalSince1970() as i64,
                end: event.endDate().timeIntervalSince1970() as i64,
                all_day: event.isAllDay(),
            })
            .collect();
        events.sort_by_key(|e| (!e.all_day, e.start, e.end));
        Calendar::Events(events)
    })
}

// ---------------------------------------------------------------- mail

#[derive(Clone)]
enum Mail {
    /// The first answer has not come back yet.
    Checking,
    NotRunning,
    /// Unread messages in Mail's inboxes.
    Unread(u32),
    Failed(String),
}

/// The latest answer from `watch_mail`.
static MAIL: Mutex<Mail> = Mutex::new(Mail::Checking);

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

fn fetch_mail(sync: bool) -> Mail {
    let mut command = Command::new("/usr/bin/osascript");
    if sync {
        command.args(["-e", MAIL_SYNC_SCRIPT]);
    }
    let output = match command.args(["-e", MAIL_SCRIPT]).output() {
        Ok(output) => output,
        Err(err) => return Mail::Failed(format!("osascript: {err}")),
    };
    let answer = String::from_utf8_lossy(&output.stdout);
    match answer.trim() {
        _ if !output.status.success() => {
            let error = String::from_utf8_lossy(&output.stderr);
            Mail::Failed(error.trim().lines().last().unwrap_or("osascript failed").to_string())
        }
        "not running" => Mail::NotRunning,
        count => match count.parse() {
            Ok(count) => Mail::Unread(count),
            Err(_) => Mail::Failed(format!("unexpected answer from Mail: {count}")),
        },
    }
}

/// Keeps `MAIL` fresh from a background thread: Mail can take seconds to
/// answer (or wait on a permission prompt), which must not freeze the screen.
fn watch_mail() {
    std::thread::spawn(|| {
        for round in 0.. {
            let mail = fetch_mail(round % MAIL_SYNC_EVERY == 0);
            *MAIL.lock().unwrap() = mail;
            std::thread::sleep(Duration::from_secs(10));
        }
    });
}

// ---------------------------------------------------------------- cibus

/// Working days are Sunday through Thursday.
fn is_working_day(timestamp: i64) -> bool {
    strftime("%w", timestamp).parse::<u8>().is_ok_and(|day| day <= 4)
}

fn cibus_file() -> PathBuf {
    let home = std::env::var_os("HOME").unwrap_or_default();
    PathBuf::from(home).join(".cache/dashboard/cibus-used.txt")
}

/// True if the file records today's date, i.e. today's cibus was used.
fn cibus_used_today() -> bool {
    let today = strftime("%Y-%m-%d", now());
    std::fs::read_to_string(cibus_file()).is_ok_and(|text| text.trim() == today)
}

fn mark_cibus_used() -> io::Result<()> {
    let file = cibus_file();
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(file, format!("{}\n", strftime("%Y-%m-%d", now())))
}

/// Forgets today's date, if it is the one recorded.
fn mark_cibus_unused() -> io::Result<()> {
    if cibus_used_today() {
        std::fs::remove_file(cibus_file())?;
    }
    Ok(())
}

// ---------------------------------------------------------------- config

struct Config {
    /// When to start nagging about an unused cibus, in minutes after midnight.
    cibus_remind_time: u32,
}

fn config_file() -> PathBuf {
    let home = std::env::var_os("HOME").unwrap_or_default();
    PathBuf::from(home).join(".config/dashboard/config.yml")
}

/// Parses "HH:MM" (24-hour) into minutes after midnight.
fn parse_time(text: &str) -> Option<u32> {
    let (hours, minutes) = text.split_once(':')?;
    let (hours, minutes) = (hours.parse::<u32>().ok()?, minutes.parse::<u32>().ok()?);
    (hours < 24 && minutes < 60).then_some(hours * 60 + minutes)
}

/// Reads the config file: flat `key: value` lines, with `#` comments.
/// A missing file means all defaults.
fn load_config() -> Result<Config, String> {
    let mut config = Config { cibus_remind_time: 13 * 60 };
    let path = config_file();
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(config),
        Err(err) => return Err(format!("{}: {err}", path.display())),
    };
    for (index, line) in text.lines().enumerate() {
        let fail = |problem: String| format!("{}:{}: {problem}", path.display(), index + 1);
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() || line == "---" {
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            return Err(fail("expected `key: value`".into()));
        };
        let value = value.trim().trim_matches(['"', '\'']);
        match key.trim() {
            "cibus-remind-time" => {
                config.cibus_remind_time = parse_time(value)
                    .ok_or_else(|| fail(format!("cibus-remind-time must be HH:MM, got `{value}`")))?;
            }
            other => return Err(fail(format!("unknown setting `{other}`"))),
        }
    }
    Ok(config)
}

// ---------------------------------------------------------------- tui

/// How long Esc silences the cibus reminder.
const SNOOZE: i64 = 10 * 60;

/// How often a flashing panel (cibus reminder, unread mail) switches colour.
const FLASH: Duration = Duration::from_millis(500);

/// The colour a flashing panel shows right now: `first` and `second` in turn.
fn flash(first: Color, second: Color) -> Color {
    let since_epoch = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    if (since_epoch.as_millis() / FLASH.as_millis()) % 2 == 0 { first } else { second }
}

enum Popup {
    None,
    Keys,
    /// Asks whether today's cibus was used.
    Cibus,
    /// Nags, flashing, that today's cibus is still unused.
    CibusReminder,
    Error(String),
}

fn now() -> i64 {
    unsafe { libc::time(std::ptr::null_mut()) }
}

/// Formats a Unix timestamp in local time, e.g. `strftime("%H:%M", ts)`.
fn strftime(format: &str, timestamp: i64) -> String {
    let format = std::ffi::CString::new(format).unwrap();
    let mut buf = [0u8; 64];
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&timestamp, &mut tm);
        let len = libc::strftime(buf.as_mut_ptr().cast(), buf.len(), format.as_ptr(), &tm);
        String::from_utf8_lossy(&buf[..len]).into_owned()
    }
}

/// Minutes since local midnight.
fn minute_of_day(timestamp: i64) -> u32 {
    let part = |format| strftime(format, timestamp).parse::<u32>().unwrap_or(0);
    part("%H") * 60 + part("%M")
}

/// Draws the windows, calendar and mail panels, with any open popup on top.
/// `cibus` is `None` on non-working days, otherwise whether today's was used.
fn draw(
    frame: &mut Frame,
    apps: &[App],
    calendar: &Calendar,
    mail: &Mail,
    cibus: Option<bool>,
    popup: &Popup,
) {
    let dim = Style::new().add_modifier(Modifier::DIM);
    let bold = Style::new().add_modifier(Modifier::BOLD);
    let now = now();

    let [left, right] =
        Layout::horizontal([Constraint::Percentage(40), Constraint::Fill(1)]).areas(frame.area());
    // The mail panel is one line of text plus its borders.
    let [right, mail_area] =
        Layout::vertical([Constraint::Fill(1), Constraint::Length(3)]).areas(right);

    // Open windows
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .title(Line::styled(" Open Windows ", bold))
        .title_bottom(Line::styled(" q quit · ? keys ", dim))
        .padding(Padding::horizontal(1));
    let lines: Vec<Line> = if apps.is_empty() {
        vec![Line::styled("No windows found.", dim)]
    } else {
        apps.iter()
            .map(|app| {
                let mut spans = vec![Span::raw(app.name.as_str())];
                if app.windows > 1 {
                    spans.push(Span::styled(format!(" ({})", app.windows), dim));
                }
                Line::from(spans)
            })
            .collect()
    };
    frame.render_widget(Paragraph::new(lines).block(block), left);

    // Today's calendar events
    let mut title = vec![Span::styled(format!(" Today · {} ", strftime("%a %-d %b", now)), bold)];
    if let Some(used) = cibus {
        let color = if used { Color::Green } else { Color::Red };
        title.push(Span::styled("cibu$ ", bold.fg(color)));
    }
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .title(Line::from(title))
        .title(Line::from(format!(" {} ", strftime("%H:%M:%S", now))).right_aligned())
        .padding(Padding::horizontal(1));
    let lines: Vec<Line> = match calendar {
        Calendar::Waiting => vec![Line::styled("Waiting for Calendar access…", dim)],
        Calendar::Denied => vec![
            Line::raw("No access to Calendar."),
            Line::styled("Allow your terminal under System Settings →", dim),
            Line::styled("Privacy & Security → Calendars, then restart it.", dim),
        ],
        Calendar::Refused(reason) => vec![
            Line::raw("macOS refused Calendar access:"),
            Line::styled(reason.as_str(), dim),
        ],
        Calendar::Events(events) if events.is_empty() => {
            vec![Line::styled("No events today.", dim)]
        }
        Calendar::Events(events) => events
            .iter()
            .map(|event| {
                let when = if event.all_day {
                    "all day".to_string()
                } else {
                    format!("{}–{}", strftime("%H:%M", event.start), strftime("%H:%M", event.end))
                };
                // Finished events fade out; the one happening now stands out.
                let style = if !event.all_day && event.end <= now {
                    dim
                } else if !event.all_day && event.start <= now {
                    bold
                } else {
                    Style::new()
                };
                Line::styled(format!("{when:<11}  {}", event.title), style)
            })
            .collect(),
    };
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }).block(block), right);

    // Mail: the whole panel flashes blue and yellow when something is unread.
    let (line, style) = match mail {
        Mail::Checking => (Line::styled("Checking mail…", dim), Style::new()),
        Mail::NotRunning => (Line::styled("Mail is not running.", dim), Style::new()),
        Mail::Failed(reason) => (Line::styled(reason.as_str(), dim), Style::new()),
        Mail::Unread(0) => (Line::raw("no new mail"), Style::new()),
        Mail::Unread(_) => (Line::styled("you've got mail!", bold), Style::new().fg(flash(Color::Blue, Color::Yellow))),
    };
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .style(style)
        .title(Line::styled(" Mail ", bold))
        .padding(Padding::horizontal(1));
    frame.render_widget(Paragraph::new(line).block(block), mail_area);

    // Popup: (title, lines, hint)
    let (title, lines, hint): (&str, Vec<Line>, &str) = match popup {
        Popup::None => return,
        Popup::Keys => (
            " Keys ",
            KEYS.iter()
                .map(|(keys, action)| {
                    Line::from(vec![Span::styled(format!("{keys:<9}"), bold), Span::raw(*action)])
                })
                .collect(),
            " any key to close ",
        ),
        Popup::Cibus => (" Cibus ", vec![Line::raw("Did you use today's cibus?")], " y yes · n no · esc cancel "),
        Popup::CibusReminder => {
            (" Cibus ", vec![Line::raw("use today's cibus!!")], " y used it · esc snooze 10 min ")
        }
        Popup::Error(message) => (" Error ", vec![Line::raw(message.as_str())], " any key to close "),
    };
    // The reminder flashes between red and orange; other popups keep the terminal's colours.
    let (style, hint_style) = if matches!(popup, Popup::CibusReminder) {
        (bold.fg(flash(Color::Red, Color::Indexed(208))), Style::new())
    } else {
        (Style::new(), dim)
    };
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .style(style)
        .title(Line::styled(title, bold))
        .title_bottom(Line::styled(hint, hint_style))
        .padding(Padding::horizontal(1));

    // Centered box sized to its content (borders and padding included).
    let width = lines.iter().map(Line::width).max().unwrap_or(0).max(hint.len()) as u16 + 4;
    let [area] = Layout::vertical([Constraint::Length(lines.len() as u16 + 2)])
        .flex(Flex::Center)
        .areas(frame.area());
    let [area] = Layout::horizontal([Constraint::Length(width)]).flex(Flex::Center).areas(area);
    frame.render_widget(Clear, area);
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn run(terminal: &mut DefaultTerminal, interval: Duration, config: &Config) -> io::Result<()> {
    let mut popup = Popup::None;
    // The cibus reminder stays quiet until this time (set when it is snoozed).
    let mut snoozed_until = 0;
    let _access_request = request_calendar_access();
    let mut calendar = fetch_calendar();
    let mut calendar_fetched = Instant::now();
    watch_mail();

    loop {
        let apps = fetch_apps();
        // Events change rarely, so re-read them only every 30 seconds — or every
        // tick while the permission prompt is still unanswered.
        let stale = calendar_fetched.elapsed() >= Duration::from_secs(30);
        if stale || matches!(calendar, Calendar::Waiting | Calendar::Refused(_)) {
            calendar = fetch_calendar();
            calendar_fetched = Instant::now();
        }
        let working_day = is_working_day(now());
        let cibus = working_day.then(cibus_used_today);

        // Past the remind time with today's cibus unused: nag, unless snoozed.
        // It waits its turn behind any popup that is already open.
        let due = minute_of_day(now()) >= config.cibus_remind_time && now() >= snoozed_until;
        if cibus == Some(false) && due && matches!(popup, Popup::None) {
            popup = Popup::CibusReminder;
        }
        let mail = MAIL.lock().unwrap().clone();
        terminal.draw(|frame| draw(frame, &apps, &calendar, &mail, cibus, &popup))?;

        // Wait for a key, a resize, or the refresh interval — whichever comes first.
        // Flashing panels redraw faster, to keep their flashing even.
        let flashing =
            matches!(popup, Popup::CibusReminder) || matches!(mail, Mail::Unread(1..));
        let wait = if flashing { interval.min(FLASH / 2) } else { interval };
        if !event::poll(wait)? {
            continue;
        }
        let Event::Key(key) = event::read()? else {
            continue; // resize: just redraw
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('d')) {
            break;
        }

        // An open popup takes the key: it answers the question or closes the popup.
        match std::mem::replace(&mut popup, Popup::None) {
            Popup::None => {}
            Popup::Cibus => {
                // y records today, n forgets it, Esc cancels; any other key leaves
                // the question open.
                let saved = match key.code {
                    KeyCode::Char('y') | KeyCode::Char('Y') => mark_cibus_used(),
                    KeyCode::Char('n') | KeyCode::Char('N') => mark_cibus_unused(),
                    KeyCode::Esc => Ok(()),
                    _ => {
                        popup = Popup::Cibus;
                        continue;
                    }
                };
                if let Err(err) = saved {
                    popup = Popup::Error(format!("Could not save: {err}"));
                }
                continue;
            }
            Popup::CibusReminder => {
                // y records today, Esc snoozes; any other key leaves the reminder up.
                match key.code {
                    KeyCode::Char('y') | KeyCode::Char('Y') => {
                        if let Err(err) = mark_cibus_used() {
                            // The failed save would otherwise bring the reminder straight back.
                            snoozed_until = now() + SNOOZE;
                            popup = Popup::Error(format!("Could not save: {err}"));
                        }
                    }
                    KeyCode::Esc => snoozed_until = now() + SNOOZE,
                    _ => popup = Popup::CibusReminder,
                }
                continue;
            }
            Popup::Keys | Popup::Error(_) => continue,
        }

        match key.code {
            KeyCode::Char('?') => popup = Popup::Keys,
            KeyCode::Char('c') if working_day => popup = Popup::Cibus,
            KeyCode::Char('q') | KeyCode::Esc => break,
            _ => {}
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- main

const USAGE: &str = "\
Usage: dashboard [OPTIONS]

Options:
  -n, --interval SECONDS   refresh interval in seconds (default 1)
  -h, --help               show this help

Settings are read from ~/.config/dashboard/config.yml:
  cibus-remind-time: 13:00   when to start reminding about an unused cibus

Press ? while running to list the keys.";

const KEYS: [(&str, &str); 3] =
    [("c", "set today's cibus used / unused"), ("?", "show this list"), ("q / Esc", "quit")];

fn main() {
    let mut interval = 1.0_f64;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--interval" | "-n" => match args.next().and_then(|v| v.parse::<f64>().ok()) {
                Some(v) if v > 0.0 && v.is_finite() => interval = v.max(0.1),
                _ => {
                    eprintln!("dashboard: --interval needs a positive number");
                    std::process::exit(2);
                }
            },
            "--help" | "-h" => {
                println!("{USAGE}");
                return;
            }
            other => {
                eprintln!("dashboard: unknown option {other}");
                std::process::exit(2);
            }
        }
    }

    let config = load_config().unwrap_or_else(|err| {
        eprintln!("dashboard: {err}");
        std::process::exit(2);
    });

    if !io::stdout().is_terminal() || !io::stdin().is_terminal() {
        for app in fetch_apps() {
            println!("{}", label(&app));
        }
        return;
    }

    // `init` enters the alternate screen and restores the terminal on panic.
    let mut terminal = ratatui::init();
    let result = run(&mut terminal, Duration::from_secs_f64(interval), &config);
    ratatui::restore();
    if let Err(err) = result {
        eprintln!("dashboard: {err}");
        std::process::exit(1);
    }
}
