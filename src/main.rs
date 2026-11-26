use std::io::{self, IsTerminal, Write};
use std::time::Duration;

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
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::terminal::{self, EnterAlternateScreen, LeaveAlternateScreen};
use crossterm::{cursor, execute};
use objc2_app_kit::{NSApplicationActivationPolicy, NSRunningApplication};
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

// ---------------------------------------------------------------- layout

/// Truncates (with an ellipsis) or pads `text` to exactly `width` columns.
fn fit(text: &str, width: usize) -> String {
    let mut out: Vec<(char, usize)> = Vec::new();
    let mut used = 0;
    let mut truncated = false;
    for c in text.chars().filter(|c| !c.is_control()) {
        let w = c.width().unwrap_or(0);
        if used + w > width {
            truncated = true;
            break;
        }
        out.push((c, w));
        used += w;
    }
    if truncated && width > 0 {
        while used + 1 > width {
            match out.pop() {
                Some((_, w)) => used -= w,
                None => break,
            }
        }
        out.push(('…', 1));
        used += 1;
    }
    let mut s: String = out.into_iter().map(|(c, _)| c).collect();
    s.extend(std::iter::repeat_n(' ', width.saturating_sub(used)));
    s
}

fn clock() -> String {
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut tm);
        format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
    }
}

// ---------------------------------------------------------------- tui

const BOLD: &str = "\x1b[1m";
const DIM: &str = "\x1b[2m";
const REVERSE: &str = "\x1b[7m";
const RESET: &str = "\x1b[0m";
const CLEAR_EOL: &str = "\x1b[K";

/// Restores the terminal when dropped, including on panic.
struct Screen;

impl Screen {
    fn enter() -> io::Result<Screen> {
        terminal::enable_raw_mode()?;
        execute!(io::stdout(), EnterAlternateScreen, cursor::Hide)?;
        Ok(Screen)
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = execute!(io::stdout(), cursor::Show, LeaveAlternateScreen);
        let _ = terminal::disable_raw_mode();
    }
}

fn run(interval: Duration) -> io::Result<()> {
    let _screen = Screen::enter()?;
    let mut stdout = io::stdout();
    let mut show_keys = false;

    loop {
        let apps = fetch_apps();
        let (cols, term_rows) = terminal::size().unwrap_or((80, 24));
        let (cols, term_rows) = (cols as usize, term_rows as usize);

        let body_height = term_rows.saturating_sub(3).max(1);
        let visible = &apps[..apps.len().min(body_height)];

        let time = clock();
        let summary = format!(
            " Open Windows  {} apps · {} windows",
            apps.len(),
            apps.iter().map(|a| a.windows).sum::<usize>()
        );
        let title_bar = format!("{}{} ", fit(&summary, cols.saturating_sub(time.len() + 1)), time);

        let mut frame = String::from("\x1b[H");
        let mut emit = |line: String| {
            frame.push_str(&line);
            frame.push_str(RESET);
            frame.push_str(CLEAR_EOL);
            frame.push_str("\r\n");
        };

        emit(format!("{REVERSE}{BOLD}{}", fit(&title_bar, cols)));
        if show_keys {
            for (keys, action) in KEYS {
                let action = fit(action, cols.saturating_sub(14));
                emit(format!(" {BOLD}{}{RESET} {action}", fit(keys, 12)));
            }
        } else if apps.is_empty() {
            emit(format!("{DIM}{}", fit(" No windows found.", cols)));
        }
        for app in visible.iter().filter(|_| !show_keys) {
            let name = fit(&format!(" {}", app.name), cols);
            if app.windows > 1 {
                let count = format!(" ({})", app.windows);
                let name = fit(&format!(" {}", app.name), cols.saturating_sub(count.len()));
                emit(format!("{}{DIM}{count}", name.trim_end()));
            } else {
                emit(name);
            }
        }
        frame.push_str("\x1b[J"); // clear anything left over below the list

        let footer = if show_keys { " press any key to go back" } else { " q quit · ? keys" };
        frame.push_str(&format!("\x1b[{term_rows};1H{DIM}{}{RESET}", fit(footer, cols)));

        stdout.write_all(frame.as_bytes())?;
        stdout.flush()?;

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

    if let Err(err) = run(Duration::from_secs_f64(interval)) {
        eprintln!("dashboard: {err}");
        std::process::exit(1);
    }
}
