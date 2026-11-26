use std::io::{self, IsTerminal};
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
use objc2_app_kit::{NSApplicationActivationPolicy, NSRunningApplication};
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Flex, Layout};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Padding, Paragraph};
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

// ---------------------------------------------------------------- tui

fn clock() -> String {
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut tm);
        format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
    }
}

/// Draws the app list panel, with the keys popup on top while `show_keys` is on.
fn draw(frame: &mut Frame, apps: &[App], show_keys: bool) {
    let dim = Style::new().add_modifier(Modifier::DIM);
    let bold = Style::new().add_modifier(Modifier::BOLD);

    let windows: usize = apps.iter().map(|a| a.windows).sum();
    let title = format!(" Open Windows · {} apps · {windows} windows ", apps.len());
    let block = Block::bordered()
        .title(Line::styled(title, bold))
        .title(Line::from(format!(" {} ", clock())).right_aligned())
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
    frame.render_widget(Paragraph::new(lines).block(block), frame.area());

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

    loop {
        let apps = fetch_apps();
        terminal.draw(|frame| draw(frame, &apps, show_keys))?;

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
