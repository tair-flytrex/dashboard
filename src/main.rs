use std::io::{self, IsTerminal, Read, Write};
use std::os::unix::net::UnixStream;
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
use objc2_app_kit::{NSApplicationActivationPolicy, NSRunningApplication};
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Flex, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Padding, Paragraph, Wrap};
use ratatui::{DefaultTerminal, Frame};
use unicode_bidi::BidiInfo;
use unicode_width::UnicodeWidthChar;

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

// ---------------------------------------------------------------- agent

/// Dashboard Agent.app, under the home directory (see `install-agent.sh`).
/// It holds the macOS permissions for Calendar and Mail, so the terminal
/// needs none; the dashboard asks it for both over a Unix socket.
const AGENT_APP: &str = "Applications/Dashboard Agent.app";

fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
}

/// Must match `socket_file` in the agent.
fn agent_socket() -> PathBuf {
    home().join(".cache/dashboard/agent.sock")
}

/// When the agent was last started, so that it is not started over and over
/// while it comes up.
static AGENT_STARTED: Mutex<Option<Instant>> = Mutex::new(None);

/// Starts the agent as its own app, in the background. It has to go through
/// `open`: run as our child, macOS would count it as part of the terminal.
fn start_agent() -> Result<(), String> {
    let app = home().join(AGENT_APP);
    if !app.exists() {
        return Err("Dashboard Agent is not installed: run ./install-agent.sh".into());
    }
    let mut started = AGENT_STARTED.lock().unwrap();
    if started.is_some_and(|at| at.elapsed() < Duration::from_secs(5)) {
        return Ok(());
    }
    *started = Some(Instant::now());
    match Command::new("/usr/bin/open").arg("-g").arg("-a").arg(&app).output() {
        Ok(output) if output.status.success() => Ok(()),
        Ok(output) => Err(String::from_utf8_lossy(&output.stderr).trim().to_string()),
        Err(err) => Err(format!("open: {err}")),
    }
}

/// Sends the agent one request and returns its answer, starting the agent if
/// it is not running. The protocol is described in `src/bin/dashboard-agent.rs`.
fn ask_agent(request: &str) -> Result<String, String> {
    let Ok(mut stream) = UnixStream::connect(agent_socket()) else {
        start_agent()?;
        return Err("Starting Dashboard Agent…".into());
    };
    let ask = |stream: &mut UnixStream| -> io::Result<String> {
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        stream.set_write_timeout(Some(Duration::from_secs(2)))?;
        stream.write_all(format!("{request}\n").as_bytes())?;
        let mut answer = String::new();
        stream.read_to_string(&mut answer)?;
        Ok(answer)
    };
    ask(&mut stream).map_err(|err| format!("Dashboard Agent: {err}"))
}

// ---------------------------------------------------------------- calendar

type Rgb = (u8, u8, u8);

struct CalendarEvent {
    title: String,
    start: i64,
    end: i64,
    all_day: bool,
    /// The colour of the calendar the event is in.
    color: Rgb,
}

enum Calendar {
    Events(Vec<CalendarEvent>),
    /// The macOS permission prompt has not been answered yet.
    Waiting,
    Denied,
    /// macOS answered the access request without granting it or asking the user.
    Refused(String),
    /// The agent gave no usable answer; this says why.
    NoAgent(String),
}

/// Start and end of a local day, as Unix timestamps. `day` counts days from
/// today: 0 is today, 1 tomorrow, -1 yesterday.
fn day_bounds(day: i32) -> (i64, i64) {
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut tm);
        (tm.tm_hour, tm.tm_min, tm.tm_sec, tm.tm_isdst) = (0, 0, 0, -1);
        tm.tm_mday += day;
        let start = libc::mktime(&mut tm);
        tm.tm_mday += 1;
        tm.tm_isdst = -1;
        (start, libc::mktime(&mut tm))
    }
}

/// One event from a line of the agent's answer.
fn parse_event(line: &str) -> Option<CalendarEvent> {
    let mut fields = line.splitn(7, '\t');
    let mut next = || fields.next();
    let start = next()?.parse().ok()?;
    let end = next()?.parse().ok()?;
    let all_day = next()? == "1";
    let color = (next()?.parse().ok()?, next()?.parse().ok()?, next()?.parse().ok()?);
    Some(CalendarEvent { title: next()?.to_string(), start, end, all_day, color })
}

/// One day's events (`day` as in `day_bounds`), as the agent reads them from
/// the calendars set up in macOS: all-day first, then by start time.
fn fetch_calendar(day: i32) -> Calendar {
    let (start, end) = day_bounds(day);
    let answer = match ask_agent(&format!("calendar {start} {end}")) {
        Ok(answer) => answer,
        Err(reason) => return Calendar::NoAgent(reason),
    };
    let mut lines = answer.lines();
    let status = lines.next().unwrap_or_default();
    match status.split_once(' ').unwrap_or((status, "")) {
        ("events", _) => {
            let mut events: Vec<CalendarEvent> = lines.filter_map(parse_event).collect();
            events.sort_by_key(|e| (!e.all_day, e.start, e.end));
            Calendar::Events(events)
        }
        ("waiting", _) => Calendar::Waiting,
        ("denied", _) => Calendar::Denied,
        ("refused", reason) => Calendar::Refused(reason.to_string()),
        _ => Calendar::NoAgent(format!("Unexpected answer from Dashboard Agent: {status}")),
    }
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

/// The agent's latest word on Mail.app; it does the asking and the syncing.
fn fetch_mail() -> Mail {
    let answer = match ask_agent("mail") {
        Ok(answer) => answer,
        Err(reason) => return Mail::Failed(reason),
    };
    let answer = answer.trim();
    match answer.split_once(' ').unwrap_or((answer, "")) {
        ("checking", _) => Mail::Checking,
        ("not-running", _) => Mail::NotRunning,
        ("failed", reason) => Mail::Failed(reason.to_string()),
        ("unread", count) => match count.parse() {
            Ok(count) => Mail::Unread(count),
            Err(_) => Mail::Failed(format!("Unexpected answer from Dashboard Agent: {answer}")),
        },
        _ => Mail::Failed(format!("Unexpected answer from Dashboard Agent: {answer}")),
    }
}

/// Keeps `MAIL` fresh from a background thread. Asking this often also tells
/// the agent that a dashboard is still running: it quits when nobody asks.
fn watch_mail() {
    std::thread::spawn(|| {
        loop {
            let mail = fetch_mail();
            *MAIL.lock().unwrap() = mail;
            std::thread::sleep(Duration::from_secs(2));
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

/// True if the file records today's date, i.e. today's cibus was used. The
/// agent writes it when the day's receipt arrives by mail.
fn cibus_used_today() -> bool {
    let today = strftime("%Y-%m-%d", now());
    std::fs::read_to_string(cibus_file()).is_ok_and(|text| text.trim() == today)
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

/// A big letter, five rows tall, for `banner`. `#` marks the filled cells.
/// Only the letters the cibus reminder needs; anything else is a gap.
fn glyph(letter: char) -> [&'static str; 5] {
    match letter {
        'A' => [" ### ", "#   #", "#####", "#   #", "#   #"],
        'B' => ["#### ", "#   #", "#### ", "#   #", "#### "],
        'C' => [" ####", "#    ", "#    ", "#    ", " ####"],
        'D' => ["#### ", "#   #", "#   #", "#   #", "#### "],
        'E' => ["#####", "#    ", "#### ", "#    ", "#####"],
        'I' => ["###", " # ", " # ", " # ", "###"],
        'O' => [" ### ", "#   #", "#   #", "#   #", " ### "],
        'S' => [" ####", "#    ", " ### ", "    #", "#### "],
        'T' => ["#####", "  #  ", "  #  ", "  #  ", "  #  "],
        'U' => ["#   #", "#   #", "#   #", "#   #", " ### "],
        'Y' => ["#   #", " # # ", "  #  ", "  #  ", "  #  "],
        '\'' => ["#", "#", " ", " ", " "],
        '!' => ["#", "#", "#", " ", "#"],
        _ => ["   ", "   ", "   ", "   ", "   "],
    }
}

/// `text` in big block letters: five rows, all the same width.
fn banner(text: &str) -> Vec<String> {
    (0..5)
        .map(|row| {
            let letters: Vec<&str> = text.chars().map(|letter| glyph(letter)[row]).collect();
            letters.join(" ").replace('#', "█")
        })
        .collect()
}

/// The cibus reminder's text as big letters, on as few lines as fit in
/// `width` columns, with an empty row around each line.
fn reminder_lines(width: usize) -> Vec<Line<'static>> {
    let layouts: [&[&str]; 2] = [&["USE TODAY'S", "CIBUS!!"], &["USE", "TODAY'S", "CIBUS!!"]];
    let fits = |layout: &&&[&str]| layout.iter().all(|text| banner(text)[0].chars().count() <= width);
    let layout = layouts.iter().find(fits).unwrap_or(&layouts[1]);
    let mut lines = vec![Line::raw("")];
    for text in layout.iter() {
        lines.extend(banner(text).into_iter().map(Line::raw));
        lines.push(Line::raw(""));
    }
    lines
}

enum Popup {
    None,
    Keys,
    /// Nags, flashing, that today's cibus is still unused.
    CibusReminder,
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

/// What the calendar panel shows.
struct DayView {
    /// Days from today: 0 is today, 1 tomorrow, -1 yesterday.
    day: i32,
    /// Screen lines per hour.
    rows_per_hour: u16,
    /// The row on the first line of the grid, counted from midnight.
    top_row: u16,
}

fn rgb(color: Rgb) -> Color {
    Color::Rgb(color.0, color.1, color.2)
}

/// `a` moved `t` of the way towards `b`.
fn mix(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let channel = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * t).round() as u8;
    (channel(a.0, b.0), channel(a.1, b.1), channel(a.2, b.2))
}

/// Puts overlapping spans side by side: for each span (sorted by start),
/// its column and how many columns its group of overlapping spans has.
fn pack(spans: &[(i32, i32)]) -> Vec<(usize, usize)> {
    let mut placed = vec![(0, 1); spans.len()];
    let mut group: Vec<usize> = Vec::new();
    let mut group_end = 0;
    // Where the last span in each column of the group ends.
    let mut column_ends: Vec<i32> = Vec::new();
    for (index, &(top, bottom)) in spans.iter().enumerate() {
        if top >= group_end {
            for &member in &group {
                placed[member].1 = column_ends.len();
            }
            group.clear();
            column_ends.clear();
        }
        let column = column_ends.iter().position(|&end| end <= top).unwrap_or_else(|| {
            column_ends.push(0);
            column_ends.len() - 1
        });
        column_ends[column] = bottom;
        placed[index].0 = column;
        group.push(index);
        group_end = group_end.max(bottom);
    }
    for &member in &group {
        placed[member].1 = column_ends.len();
    }
    placed
}

/// `text` cut to at most `max_width` cells and put in the order it is read on
/// screen, for terminals that draw every character left to right: without
/// this, Hebrew and Arabic come out backwards. Cutting first keeps the
/// beginning of a right-to-left title rather than its end.
fn visual(text: &str, max_width: usize) -> String {
    let mut width = 0;
    let end = text
        .char_indices()
        .find(|(_, c)| {
            width += c.width().unwrap_or(0);
            width > max_width || *c == '\n'
        })
        .map_or(text.len(), |(index, _)| index);
    let text = &text[..end];
    let info = BidiInfo::new(text, None);
    if !info.has_rtl() {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    for paragraph in &info.paragraphs {
        let (levels, runs) = info.visual_runs(paragraph, paragraph.range.clone());
        for run in runs {
            if !levels[run.start].is_rtl() {
                out.push_str(&text[run]);
                continue;
            }
            // Right-to-left run: last character first. Marks stay after the
            // letter they sit on, and brackets flip to face the other way.
            let mut marks = Vec::new();
            for c in text[run].chars().rev() {
                if c.width() == Some(0) {
                    marks.push(c);
                    continue;
                }
                out.push(match c {
                    '(' => ')',
                    ')' => '(',
                    '[' => ']',
                    ']' => '[',
                    '{' => '}',
                    '}' => '{',
                    '<' => '>',
                    '>' => '<',
                    other => other,
                });
                out.extend(marks.drain(..).rev());
            }
        }
    }
    out
}

/// Draws one event: a bar in its colour on the left, over a dark tint of it.
/// `rows` holds the screen line of each of its rows, `None` for rows scrolled
/// out of view; `title` goes on its first row, followed by `suffix`, and
/// `second` on the row after.
#[allow(clippy::too_many_arguments)]
fn draw_event(
    buf: &mut Buffer,
    x: u16,
    width: u16,
    rows: &[Option<u16>],
    title: &str,
    suffix: &str,
    second: Option<&str>,
    color: Rgb,
    past: bool,
    current: bool,
) {
    if width < 2 {
        return;
    }
    // Finished events fade out; the one happening now stands out.
    let black = (0, 0, 0);
    let bg = mix(color, black, if past { 0.84 } else if current { 0.6 } else { 0.72 });
    let bar = if past { mix(color, black, 0.45) } else { color };
    let ink = if past { mix(color, (128, 128, 128), 0.6) } else { mix(color, (255, 255, 255), 0.7) };
    let weight = if current { Modifier::BOLD } else { Modifier::empty() };
    for y in rows.iter().flatten() {
        for cell_x in x..x + width {
            buf[(cell_x, *y)].reset();
            buf[(cell_x, *y)].set_bg(rgb(bg));
        }
        buf[(x, *y)].set_symbol("▌").set_fg(rgb(bar));
    }
    // Text starts after the bar and a space, and leaves one cell free on the right.
    let room = width.saturating_sub(3) as usize;
    let first = visual(title, room.saturating_sub(suffix.len())) + suffix;
    let texts =
        [(Some(first.as_str()), Style::new().fg(rgb(ink)).add_modifier(weight)), (second, Style::new().fg(rgb(ink)))];
    for ((text, style), y) in texts.into_iter().zip(rows) {
        if let (Some(text), Some(y)) = (text, y) {
            buf.set_stringn(x + 2, *y, text, room, style);
        }
    }
}

/// Draws a day the way Google Calendar's day view does: all-day events on
/// top, then an hour grid with each event placed by its times, overlapping
/// events side by side, and a red line at the current time.
fn draw_day(buf: &mut Buffer, area: Rect, events: &[CalendarEvent], view: &mut DayView, now: i64) {
    const GUTTER: u16 = 6; // "09:00 "
    const RED: Rgb = (234, 67, 53);
    if area.width < GUTTER + 8 || area.height < 3 {
        return;
    }
    let faint = Style::new().fg(Color::DarkGray);
    let (day_start, day_end) = day_bounds(view.day);
    let rows_per_hour = view.rows_per_hour;
    let events_x = area.x + GUTTER;
    // One free cell on the right, as in Google Calendar.
    let events_width = area.width - GUTTER - 1;

    // All-day events, one line each (on at most a third of the panel), then a separator.
    let mut grid_y = area.y;
    for event in events.iter().filter(|e| e.all_day).take(area.height as usize / 3) {
        draw_event(buf, events_x, events_width, &[Some(grid_y)], &event.title, "", None, event.color, day_end <= now, false);
        grid_y += 1;
    }
    if grid_y > area.y {
        for x in area.x..area.right() {
            buf[(x, grid_y)].set_symbol("─").set_style(faint);
        }
        grid_y += 1;
    }
    let grid = Rect { x: events_x, y: grid_y, width: events_width, height: area.bottom() - grid_y };

    // Scroll: never past the end of the day.
    let day_rows = 24 * rows_per_hour;
    view.top_row = view.top_row.min(day_rows.saturating_sub(grid.height));
    let top_row = view.top_row as i32;
    let screen = |row: i32| {
        let line = row - top_row;
        (0..grid.height as i32).contains(&line).then(|| grid.y + line as u16)
    };

    // Hour labels and lines.
    for line in 0..grid.height {
        let row = top_row as u16 + line;
        if row % rows_per_hour != 0 || row >= day_rows {
            continue;
        }
        let hour = row / rows_per_hour;
        buf.set_string(area.x, grid.y + line, format!("{hour:02}:00"), faint);
        // The working day's two ends get a heavier line, at any zoom.
        let heavy = matches!(hour, 10 | 18);
        if heavy || rows_per_hour >= 2 {
            for x in grid.x..grid.right() {
                let (symbol, style) = if heavy { ("━", Style::new().fg(Color::White)) } else { ("─", faint) };
                buf[(x, grid.y + line)].set_symbol(symbol).set_style(style);
            }
        }
    }

    // Timed events, each on the rows its times cover (at least one), cut off
    // at the day's ends.
    let timed: Vec<&CalendarEvent> = events.iter().filter(|e| !e.all_day).collect();
    let spans: Vec<(i32, i32)> = timed
        .iter()
        .map(|event| {
            let minute = |timestamp: i64| ((timestamp - day_start).clamp(0, 24 * 3600) / 60) as i32;
            let per_hour = rows_per_hour as i32;
            let top = (minute(event.start) * per_hour / 60).min(day_rows as i32 - 1);
            (top, ((minute(event.end) * per_hour + 59) / 60).max(top + 1))
        })
        .collect();
    for ((event, &(top, bottom)), (column, columns)) in timed.iter().zip(&spans).zip(pack(&spans)) {
        let column_width = grid.width / columns as u16;
        let x = grid.x + column as u16 * column_width;
        // One cell between neighbours; the last column runs to the edge.
        let width = if column + 1 == columns { grid.right() - x } else { column_width.saturating_sub(1) };
        let rows: Vec<Option<u16>> = (top..bottom).map(screen).collect();
        // A one-row event shows "title, start"; taller ones put the times on row two.
        let (start, end) = (strftime("%H:%M", event.start), strftime("%H:%M", event.end));
        let (suffix, second) = if rows.len() == 1 {
            (format!(", {start}"), None)
        } else {
            (String::new(), Some(format!("{start}–{end}")))
        };
        let (past, current) = (event.end <= now, event.start <= now && now < event.end);
        draw_event(buf, x, width, &rows, &event.title, &suffix, second.as_deref(), event.color, past, current);
    }

    // The "now" line: over hour lines and blank cells, never over text.
    if !(day_start..day_end).contains(&now) {
        return;
    }
    if let Some(y) = screen((minute_of_day(now) * rows_per_hour as u32 / 60) as i32) {
        let red = Style::new().fg(rgb(RED)).add_modifier(Modifier::BOLD);
        buf.set_string(area.x, y, strftime("%H:%M", now), red);
        buf[(grid.x - 1, y)].set_symbol("●").set_style(red);
        for x in grid.x..grid.right() {
            let cell = &mut buf[(x, y)];
            if matches!(cell.symbol(), " " | "─" | "━") {
                let bg = cell.bg;
                cell.reset();
                cell.set_symbol("━").set_fg(rgb(RED)).set_bg(bg);
            }
        }
    }
}

/// Draws the windows, calendar and mail panels, with any open popup on top.
/// `cibus` is `None` on non-working days, otherwise whether today's was used.
fn draw(
    frame: &mut Frame,
    apps: &[App],
    calendar: &Calendar,
    view: &mut DayView,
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

    // The calendar: one day's events
    let date = strftime("%a %-d %b", day_bounds(view.day).0);
    let day = match view.day {
        0 => format!(" Today · {date} "),
        1 => format!(" Tomorrow · {date} "),
        -1 => format!(" Yesterday · {date} "),
        _ => format!(" {date} "),
    };
    let mut title = vec![Span::styled(day, bold)];
    if let Some(used) = cibus {
        let color = if used { Color::Green } else { Color::Red };
        title.push(Span::styled("cibu$ ", bold.fg(color)));
    }
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .title(Line::from(title))
        .title(Line::from(format!(" {} ", strftime("%H:%M:%S", now))).right_aligned())
        .padding(Padding::horizontal(1));
    let inner = block.inner(right);
    frame.render_widget(block, right);
    let lines: Vec<Line> = match calendar {
        Calendar::Events(events) => {
            draw_day(frame.buffer_mut(), inner, events, view, now);
            Vec::new()
        }
        Calendar::Waiting => vec![Line::styled("Waiting for Calendar access…", dim)],
        Calendar::Denied => vec![
            Line::raw("No access to Calendar."),
            Line::styled("Allow Dashboard Agent under System Settings →", dim),
            Line::styled("Privacy & Security → Calendars.", dim),
        ],
        Calendar::Refused(reason) => vec![
            Line::raw("macOS refused Calendar access:"),
            Line::styled(reason.as_str(), dim),
        ],
        Calendar::NoAgent(reason) => vec![Line::styled(reason.as_str(), dim)],
    };
    if !lines.is_empty() {
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
    }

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
        Popup::CibusReminder => {
            // Room for the borders, the padding and a little air on each side.
            let width = frame.area().width.saturating_sub(8) as usize;
            (" Cibus ", reminder_lines(width), " esc snooze 10 min ")
        }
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

    // Centered box sized to its content (borders and padding included); the
    // reminder gets wider margins and centred lines.
    let reminder = matches!(popup, Popup::CibusReminder);
    let block = if reminder { block.padding(Padding::horizontal(3)) } else { block };
    let margin = if reminder { 8 } else { 4 };
    let width = lines.iter().map(Line::width).max().unwrap_or(0).max(hint.len()) as u16 + margin;
    let [area] = Layout::vertical([Constraint::Length(lines.len() as u16 + 2)])
        .flex(Flex::Center)
        .areas(frame.area());
    let [area] = Layout::horizontal([Constraint::Length(width)]).flex(Flex::Center).areas(area);
    frame.render_widget(Clear, area);
    let text = Paragraph::new(lines).block(block);
    frame.render_widget(if reminder { text.centered() } else { text }, area);
}

fn run(terminal: &mut DefaultTerminal, interval: Duration, config: &Config) -> io::Result<()> {
    let mut popup = Popup::None;
    // The cibus reminder stays quiet until this time (set when it is snoozed).
    let mut snoozed_until = 0;
    let mut view = DayView { day: 0, rows_per_hour: 3, top_row: 9 * 3 + 1 };
    let mut calendar = fetch_calendar(view.day);
    let mut calendar_fetched = Instant::now();
    watch_mail();

    loop {
        let apps = fetch_apps();
        // Events change rarely, so re-read them only every 30 seconds — or every
        // tick while the agent is starting or its permission prompt is unanswered.
        let stale = calendar_fetched.elapsed() >= Duration::from_secs(30);
        if stale || matches!(calendar, Calendar::Waiting | Calendar::Refused(_) | Calendar::NoAgent(_)) {
            calendar = fetch_calendar(view.day);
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
        // The receipt arrived while the reminder was up: nothing left to nag about.
        if cibus != Some(false) && matches!(popup, Popup::CibusReminder) {
            popup = Popup::None;
        }
        let mail = MAIL.lock().unwrap().clone();
        terminal.draw(|frame| draw(frame, &apps, &calendar, &mut view, &mail, cibus, &popup))?;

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
            Popup::CibusReminder => {
                // Esc snoozes; any other key leaves the reminder up.
                match key.code {
                    KeyCode::Esc => snoozed_until = now() + SNOOZE,
                    _ => popup = Popup::CibusReminder,
                }
                continue;
            }
            Popup::Keys => continue,
        }

        match key.code {
            KeyCode::Char('?') => popup = Popup::Keys,
            KeyCode::Char('q') | KeyCode::Esc => break,
            // The calendar: another day, scroll, zoom.
            KeyCode::Left | KeyCode::Right | KeyCode::Char('t') => {
                view.day = match key.code {
                    KeyCode::Left => view.day - 1,
                    KeyCode::Right => view.day + 1,
                    _ => 0,
                };
                calendar = fetch_calendar(view.day);
                calendar_fetched = Instant::now();
            }
            KeyCode::Up => view.top_row = view.top_row.saturating_sub(1),
            // `draw_day` stops this at the end of the day.
            KeyCode::Down => view.top_row += 1,
            KeyCode::Char('+') | KeyCode::Char('=') | KeyCode::Char('-') => {
                // Zooming keeps the same time on the first line.
                let rows = if key.code == KeyCode::Char('-') { -1 } else { 1 };
                let rows_per_hour = view.rows_per_hour.saturating_add_signed(rows).clamp(1, 4);
                view.top_row = view.top_row * rows_per_hour / view.rows_per_hour;
                view.rows_per_hour = rows_per_hour;
            }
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

const KEYS: [(&str, &str); 6] = [
    ("← / →", "calendar: previous / next day"),
    ("t", "calendar: back to today"),
    ("↑ / ↓", "calendar: scroll"),
    ("+ / -", "calendar: more / fewer rows per hour"),
    ("?", "show this list"),
    ("q / Esc", "quit")
];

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reminder_fits() {
        for width in [80, 50, 40] {
            let lines = reminder_lines(width);
            assert!(lines.iter().all(|line| line.width() <= width));
        }
        assert_eq!(reminder_lines(80).len(), 13);
        assert_eq!(reminder_lines(50).len(), 19);
    }
}
