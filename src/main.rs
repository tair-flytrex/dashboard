use std::io::{self, IsTerminal};
use std::sync::Mutex;
use std::time::{Duration, Instant};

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
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Padding, Paragraph, Wrap};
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

// ---------------------------------------------------------------- tui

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

/// Draws the windows and calendar panels, with the keys popup on top while
/// `show_keys` is on.
fn draw(frame: &mut Frame, apps: &[App], calendar: &Calendar, show_keys: bool) {
    let dim = Style::new().add_modifier(Modifier::DIM);
    let bold = Style::new().add_modifier(Modifier::BOLD);
    let now = now();

    let [left, right] =
        Layout::horizontal([Constraint::Percentage(40), Constraint::Fill(1)]).areas(frame.area());

    // Open windows
    let block = Block::bordered()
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
    let block = Block::bordered()
        .title(Line::styled(format!(" Today · {} ", strftime("%a %-d %b", now)), bold))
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

    if show_keys {
        let lines: Vec<Line> = KEYS
            .iter()
            .map(|(keys, action)| {
                Line::from(vec![Span::styled(format!("{keys:<9}"), bold), Span::raw(*action)])
            })
            .collect();
        let popup = Block::bordered()
            .title(Line::styled(" Keys ", bold))
            .title_bottom(Line::styled(" any key to close ", dim))
            .padding(Padding::horizontal(1));

        // Centered box sized to its content (borders and padding included).
        let height = KEYS.len() as u16 + 2;
        let [area] = Layout::vertical([Constraint::Length(height)])
            .flex(Flex::Center)
            .areas(frame.area());
        let [area] = Layout::horizontal([Constraint::Length(30)]).flex(Flex::Center).areas(area);
        frame.render_widget(Clear, area);
        frame.render_widget(Paragraph::new(lines).block(popup), area);
    }
}

fn run(terminal: &mut DefaultTerminal, interval: Duration) -> io::Result<()> {
    let mut show_keys = false;
    let _access_request = request_calendar_access();
    let mut calendar = fetch_calendar();
    let mut calendar_fetched = Instant::now();

    loop {
        let apps = fetch_apps();
        // Events change rarely, so re-read them only every 30 seconds — or every
        // tick while the permission prompt is still unanswered.
        let stale = calendar_fetched.elapsed() >= Duration::from_secs(30);
        if stale || matches!(calendar, Calendar::Waiting | Calendar::Refused(_)) {
            calendar = fetch_calendar();
            calendar_fetched = Instant::now();
        }
        terminal.draw(|frame| draw(frame, &apps, &calendar, show_keys))?;

        // Wait for a key, a resize, or the refresh interval — whichever comes first.
        if !event::poll(interval)? {
            continue;
        }
        let Event::Key(key) = event::read()? else {
            continue; // resize: just redraw
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if show_keys {
            show_keys = false;
            if !(ctrl && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('d'))) {
                continue;
            }
        }
        match key.code {
            KeyCode::Char('?') => show_keys = true,
            KeyCode::Char('q') | KeyCode::Esc => break,
            KeyCode::Char('c') | KeyCode::Char('d') if ctrl => break,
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

Press ? while running to list the keys.";

const KEYS: [(&str, &str); 2] = [("?", "show this list"), ("q / Esc", "quit")];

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

    if !io::stdout().is_terminal() || !io::stdin().is_terminal() {
        for app in fetch_apps() {
            println!("{}", label(&app));
        }
        return;
    }

    // `init` enters the alternate screen and restores the terminal on panic.
    let mut terminal = ratatui::init();
    let result = run(&mut terminal, Duration::from_secs_f64(interval));
    ratatui::restore();
    if let Err(err) = result {
        eprintln!("dashboard: {err}");
        std::process::exit(1);
    }
}
