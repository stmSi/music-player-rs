use std::{
    collections::hash_map::DefaultHasher,
    env,
    fs::{self, File},
    hash::{Hash, Hasher},
    io::{self, BufReader, Stdout},
    path::{Path, PathBuf},
    process::Command,
    sync::mpsc::{self, Receiver, TryRecvError},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use crossterm::{
    event::{
        self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
        KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    },
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use ratatui::{
    Frame, Terminal,
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Flex, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Gauge, List, ListItem, ListState, Paragraph, Wrap},
};
use rodio::{Decoder, OutputStream, OutputStreamHandle, Sink, Source};
use rusty_ytdl::{VideoOptions, VideoQuality, VideoSearchOptions, blocking::Video as YoutubeVideo};
use yt_dlp::client::deps::Libraries as YtDlpLibraries;

const MEDIA_EXTENSIONS: &[&str] = &[
    "aac", "avi", "flac", "m4a", "m4v", "mkv", "mov", "mp3", "mp4", "mpeg", "mpg", "ogg", "opus",
    "wav", "webm",
];
const PLAYLIST_EXTENSIONS: &[&str] = &["m3u", "m3u8"];
const DIRECT_PLAY_EXTENSIONS: &[&str] = &["flac", "mp3", "wav"];
const TICK_RATE: Duration = Duration::from_millis(200);
const SPINNER_FRAMES: &[&str] = &["-", "\\", "|", "/"];
const FFMPEG_DOWNLOAD_URL: &str = "https://ffmpeg.org/download.html";
const YTDLP_DOWNLOAD_URL: &str = "https://github.com/yt-dlp/yt-dlp";

type AppTerminal = Terminal<CrosstermBackend<Stdout>>;

fn main() -> Result<()> {
    let library_root = resolve_root_path()?;

    let mut app = App::new(library_root)?;
    let mut audio = AudioEngine::new()?;
    let mut terminal = setup_terminal()?;

    let run_result = run_app(&mut terminal, &mut app, &mut audio);
    let restore_result = restore_terminal(&mut terminal);

    run_result?;
    restore_result?;
    Ok(())
}

fn resolve_root_path() -> Result<PathBuf> {
    let requested = env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or(env::current_dir().context("failed to resolve current directory")?);

    let root = if requested.is_file() {
        requested
            .parent()
            .map(Path::to_path_buf)
            .context("file inputs must have a parent directory")?
    } else {
        requested
    };

    fs::canonicalize(&root).with_context(|| format!("failed to resolve {}", root.display()))
}

fn setup_terminal() -> Result<AppTerminal> {
    enable_raw_mode().context("failed to enable raw mode")?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)
        .context("failed to enter alternate screen")?;
    let backend = CrosstermBackend::new(stdout);
    Terminal::new(backend).context("failed to create terminal")
}

fn restore_terminal(terminal: &mut AppTerminal) -> Result<()> {
    execute!(
        terminal.backend_mut(),
        DisableMouseCapture,
        LeaveAlternateScreen
    )
    .context("failed to leave alternate screen")?;
    disable_raw_mode().context("failed to disable raw mode")?;
    terminal.show_cursor().context("failed to show cursor")
}

fn run_app(terminal: &mut AppTerminal, app: &mut App, audio: &mut AudioEngine) -> Result<()> {
    while !app.should_quit {
        terminal
            .draw(|frame| render(frame, app))
            .context("failed to draw interface")?;

        if event::poll(TICK_RATE).context("failed while polling terminal events")? {
            let event = event::read().context("failed while reading terminal event")?;
            match event {
                Event::Key(key) => handle_key_event(app, audio, key),
                Event::Mouse(mouse) => handle_mouse_event(app, audio, mouse),
                Event::Paste(text) => handle_paste_event(app, text),
                _ => {}
            }
        }

        let tick_result = app.tick(audio);
        report(app, tick_result);
    }

    Ok(())
}

fn handle_key_event(app: &mut App, audio: &mut AudioEngine, key: KeyEvent) {
    if key.kind != KeyEventKind::Press {
        return;
    }

    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        app.should_quit = true;
        return;
    }

    if app.warning.is_some() {
        let handled = match key.code {
            KeyCode::Char('q') => {
                app.should_quit = true;
                true
            }
            KeyCode::Esc | KeyCode::Enter | KeyCode::Char(' ') => {
                app.dismiss_warning();
                true
            }
            _ => true,
        };

        if handled {
            app.last_key = format_key(key);
        }

        return;
    }

    if app.input_mode == InputMode::YoutubeUrl {
        let result = handle_youtube_input_key(app, audio, key);
        report(app, result);
        app.last_key = format_key(key);
        return;
    }

    if app.loading.is_some() {
        let handled = match key.code {
            KeyCode::Char('q') => {
                app.should_quit = true;
                true
            }
            KeyCode::Char('+') | KeyCode::Char('=') => {
                app.increase_volume(audio);
                true
            }
            KeyCode::Char('-') | KeyCode::Char('_') => {
                app.decrease_volume(audio);
                true
            }
            _ => true,
        };

        if handled {
            app.last_key = format_key(key);
        }

        return;
    }

    let handled = match key.code {
        KeyCode::Char('q') | KeyCode::Esc => {
            app.should_quit = true;
            true
        }
        KeyCode::Up | KeyCode::Char('k') => {
            app.select_previous();
            true
        }
        KeyCode::Down | KeyCode::Char('j') => {
            app.select_next();
            true
        }
        KeyCode::Home => {
            app.select_first();
            true
        }
        KeyCode::End | KeyCode::Char('G') => {
            app.select_last();
            true
        }
        KeyCode::Char('g') => {
            if app.pending_g {
                app.select_first();
                app.pending_g = false;
            } else {
                app.pending_g = true;
            }
            true
        }
        KeyCode::Right | KeyCode::Char('l') | KeyCode::Enter => {
            let result = app.open_selected(audio);
            report(app, result);
            true
        }
        KeyCode::Left | KeyCode::Backspace | KeyCode::Char('h') => {
            let result = app.go_parent();
            report(app, result);
            true
        }
        KeyCode::Char('p') => {
            let result = app.play_selected(audio);
            report(app, result);
            true
        }
        KeyCode::Char(' ') => {
            let result = app.toggle_pause(audio);
            report(app, result);
            true
        }
        KeyCode::Char('n') => {
            let result = app.next_track(audio, true);
            report(app, result);
            true
        }
        KeyCode::Char('H') => {
            let result = app.seek_by(audio, -5);
            report(app, result);
            true
        }
        KeyCode::Char('L') => {
            let result = app.seek_by(audio, 5);
            report(app, result);
            true
        }
        KeyCode::Char('b') => {
            let result = app.previous_track(audio, true);
            report(app, result);
            true
        }
        KeyCode::Char('y') => {
            app.start_youtube_input();
            true
        }
        KeyCode::Char('m') => {
            let result = app.export_selected_playlist_file();
            report(app, result);
            true
        }
        KeyCode::Char('M') => {
            let result = app.save_active_queue_playlist();
            report(app, result);
            true
        }
        KeyCode::Char('+') | KeyCode::Char('=') => {
            app.increase_volume(audio);
            true
        }
        KeyCode::Char('-') | KeyCode::Char('_') => {
            app.decrease_volume(audio);
            true
        }
        KeyCode::Char('r') => {
            let result = app.rescan();
            report(app, result);
            true
        }
        _ => false,
    };

    if key.code != KeyCode::Char('g') {
        app.pending_g = false;
    }

    if handled {
        app.last_key = format_key(key);
    }
}

fn handle_youtube_input_key(app: &mut App, audio: &mut AudioEngine, key: KeyEvent) -> Result<()> {
    match key.code {
        KeyCode::Esc => {
            app.cancel_youtube_input();
            Ok(())
        }
        KeyCode::Enter => app.submit_youtube_input(audio),
        KeyCode::Backspace => {
            app.youtube_input.pop();
            Ok(())
        }
        KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            app.youtube_input.clear();
            Ok(())
        }
        KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            app.youtube_input.push(ch);
            Ok(())
        }
        _ => Ok(()),
    }
}

fn handle_paste_event(app: &mut App, text: String) {
    if app.input_mode != InputMode::YoutubeUrl {
        return;
    }

    for ch in text.chars().filter(|ch| *ch != '\n' && *ch != '\r') {
        app.youtube_input.push(ch);
    }
}

fn handle_mouse_event(app: &mut App, audio: &mut AudioEngine, mouse: MouseEvent) {
    let result = try_handle_mouse_event(app, audio, mouse);
    report(app, result);
}

fn try_handle_mouse_event(app: &mut App, audio: &mut AudioEngine, mouse: MouseEvent) -> Result<()> {
    if app.warning.is_some() {
        if matches!(
            mouse.kind,
            MouseEventKind::Down(MouseButton::Left) | MouseEventKind::Down(MouseButton::Right)
        ) {
            app.dismiss_warning();
            app.last_key = format_mouse(mouse);
        }
        return Ok(());
    }

    if app.input_mode != InputMode::Normal || app.loading.is_some() {
        return Ok(());
    }

    let layout = current_layout()?;
    let handled = match mouse.kind {
        MouseEventKind::Down(MouseButton::Left) => handle_left_click(app, audio, layout, mouse)?,
        MouseEventKind::Down(MouseButton::Right) => handle_right_click(app, audio, layout, mouse)?,
        MouseEventKind::Drag(MouseButton::Left) => {
            handle_progress_click(app, audio, layout.progress, mouse)?
        }
        MouseEventKind::ScrollUp if rect_contains(layout.browser, mouse.column, mouse.row) => {
            app.select_previous();
            true
        }
        MouseEventKind::ScrollDown if rect_contains(layout.browser, mouse.column, mouse.row) => {
            app.select_next();
            true
        }
        _ => false,
    };

    if handled {
        app.pending_g = false;
        app.last_key = format_mouse(mouse);
    }

    Ok(())
}

fn handle_left_click(
    app: &mut App,
    audio: &mut AudioEngine,
    layout: AppLayout,
    mouse: MouseEvent,
) -> Result<bool> {
    if let Some(index) = browser_index_at(app, layout.browser, mouse.column, mouse.row) {
        let activate = index == app.selected;
        app.set_selected(index);
        if activate {
            app.open_selected(audio)?;
        }
        return Ok(true);
    }

    if rect_contains(layout.now_playing, mouse.column, mouse.row) {
        app.toggle_pause(audio)?;
        return Ok(true);
    }

    handle_progress_click(app, audio, layout.progress, mouse)
}

fn handle_right_click(
    app: &mut App,
    audio: &mut AudioEngine,
    layout: AppLayout,
    mouse: MouseEvent,
) -> Result<bool> {
    if rect_contains(layout.now_playing, mouse.column, mouse.row) {
        app.stop(audio)?;
        app.status = String::from("Stopped playback");
        return Ok(true);
    }

    let Some(index) = browser_index_at(app, layout.browser, mouse.column, mouse.row) else {
        return Ok(false);
    };

    app.set_selected(index);
    app.play_selected(audio)?;
    Ok(true)
}

fn handle_progress_click(
    app: &mut App,
    audio: &mut AudioEngine,
    progress_area: Rect,
    mouse: MouseEvent,
) -> Result<bool> {
    let Some(ratio) = progress_ratio_at(progress_area, mouse.column, mouse.row) else {
        return Ok(false);
    };

    app.seek_to_ratio(audio, ratio)?;
    Ok(true)
}

#[derive(Clone, Copy)]
struct AppLayout {
    header: Rect,
    browser: Rect,
    selection: Rect,
    now_playing: Rect,
    progress: Rect,
    help: Rect,
    footer: Rect,
}

fn current_layout() -> Result<AppLayout> {
    let (width, height) = crossterm::terminal::size().context("failed to read terminal size")?;
    Ok(app_layout(Rect::new(0, 0, width, height)))
}

fn app_layout(area: Rect) -> AppLayout {
    let outer = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(4),
            Constraint::Min(16),
            Constraint::Length(3),
        ])
        .split(area);

    let browser_percent = if area.width >= 140 {
        54
    } else if area.width >= 100 {
        52
    } else {
        50
    };
    let body = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage(browser_percent),
            Constraint::Percentage(100 - browser_percent),
        ])
        .split(outer[1]);

    let sidebar = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(7),
            Constraint::Length(8),
            Constraint::Length(3),
            Constraint::Min(8),
        ])
        .split(body[1]);

    AppLayout {
        header: outer[0],
        browser: body[0],
        selection: sidebar[0],
        now_playing: sidebar[1],
        progress: sidebar[2],
        help: sidebar[3],
        footer: outer[2],
    }
}

fn render(frame: &mut Frame<'_>, app: &mut App) {
    let layout = app_layout(frame.area());

    let header = Paragraph::new(vec![
        Line::from(vec![
            Span::styled(
                "Music Player",
                Style::default()
                    .fg(Color::LightCyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("  "),
            Span::styled(
                "ROOT ",
                Style::default()
                    .fg(Color::LightYellow)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                app.library_root.display().to_string(),
                Style::default().fg(Color::White),
            ),
        ]),
        Line::from(vec![
            Span::styled(
                "BROWSING ",
                Style::default()
                    .fg(Color::LightBlue)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(app.current_dir_label(), Style::default().fg(Color::White)),
            Span::raw("  "),
            Span::styled(
                "QUEUE ",
                Style::default()
                    .fg(Color::LightMagenta)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(app.queue_summary(), Style::default().fg(Color::White)),
            Span::raw("  "),
            Span::styled(
                "STATE ",
                Style::default()
                    .fg(Color::LightGreen)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                app.playback.as_str(),
                playback_style(app.playback).add_modifier(Modifier::BOLD),
            ),
            Span::raw("  "),
            Span::styled(
                "KEY ",
                Style::default()
                    .fg(Color::LightYellow)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(app.last_key.as_str(), Style::default().fg(Color::Yellow)),
        ]),
    ])
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::LightCyan))
            .title(Line::from(vec![Span::styled(
                "Overview",
                Style::default()
                    .fg(Color::LightCyan)
                    .add_modifier(Modifier::BOLD),
            )])),
    );
    frame.render_widget(header, layout.header);

    render_browser(frame, app, layout.browser);
    render_sidebar(frame, app, layout);

    let footer_style = status_style(&app.status);
    let footer = Paragraph::new(Line::from(vec![
        Span::styled("STATUS ", footer_style.add_modifier(Modifier::BOLD)),
        Span::styled(app.status.as_str(), footer_style),
    ]))
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(footer_style)
            .title(Line::from(vec![Span::styled(
                "Status",
                footer_style.add_modifier(Modifier::BOLD),
            )])),
    )
    .wrap(Wrap { trim: true });
    frame.render_widget(footer, layout.footer);

    if app.input_mode == InputMode::YoutubeUrl {
        render_youtube_prompt(frame, app);
    }

    if app.loading.is_some() {
        render_loading_overlay(frame, app);
    }

    if app.warning.is_some() {
        render_dependency_warning(frame, app);
    }
}

fn render_browser(frame: &mut Frame<'_>, app: &mut App, area: Rect) {
    app.sync_browser_viewport_rows(usize::from(inner_block_area(area).height));

    let playing_path = app.current_track().and_then(Track::browser_path);
    let items = if app.entries.is_empty() {
        vec![ListItem::new(Line::from(vec![Span::styled(
            "Empty directory. Use h to go up, y for YouTube, or r after adding media files.",
            Style::default()
                .fg(Color::LightYellow)
                .add_modifier(Modifier::DIM),
        )]))]
    } else {
        app.entries
            .iter()
            .map(|entry| browser_entry_item(entry, playing_path == Some(entry.path.as_path())))
            .collect()
    };

    let list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::LightBlue))
                .title(Line::from(vec![
                    Span::styled(
                        "Browser",
                        Style::default()
                            .fg(Color::LightBlue)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::raw(" "),
                    Span::styled(app.current_dir_label(), Style::default().fg(Color::White)),
                ])),
        )
        .highlight_style(
            Style::default()
                .bg(Color::Blue)
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol(">> ");

    let mut state = ListState::default().with_offset(app.browser_offset);
    if !app.entries.is_empty() {
        state.select(Some(app.selected.min(app.entries.len() - 1)));
    }

    frame.render_stateful_widget(list, area, &mut state);
}

fn render_sidebar(frame: &mut Frame<'_>, app: &App, layout: AppLayout) {
    let selection = Paragraph::new(app.selection_lines())
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::LightYellow))
                .title(Line::from(vec![Span::styled(
                    "Selection",
                    Style::default()
                        .fg(Color::LightYellow)
                        .add_modifier(Modifier::BOLD),
                )])),
        )
        .wrap(Wrap { trim: true });
    frame.render_widget(selection, layout.selection);

    let now_playing = Paragraph::new(app.now_playing_lines())
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::LightGreen))
                .title(Line::from(vec![Span::styled(
                    "Now Playing",
                    Style::default()
                        .fg(Color::LightGreen)
                        .add_modifier(Modifier::BOLD),
                )])),
        )
        .wrap(Wrap { trim: true });
    frame.render_widget(now_playing, layout.now_playing);

    let progress = Gauge::default()
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::LightMagenta))
                .title(Line::from(vec![Span::styled(
                    "Progress",
                    Style::default()
                        .fg(Color::LightMagenta)
                        .add_modifier(Modifier::BOLD),
                )])),
        )
        .gauge_style(Style::default().fg(Color::Magenta))
        .ratio(app.progress_ratio())
        .label(app.progress_label());
    frame.render_widget(progress, layout.progress);

    let help = Paragraph::new(help_lines())
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::LightCyan))
                .title(Line::from(vec![Span::styled(
                    "Controls",
                    Style::default()
                        .fg(Color::LightCyan)
                        .add_modifier(Modifier::BOLD),
                )])),
        )
        .wrap(Wrap { trim: true });
    frame.render_widget(help, layout.help);
}

fn render_youtube_prompt(frame: &mut Frame<'_>, app: &App) {
    let area = centered_rect(76, 22, frame.area());
    frame.render_widget(Clear, area);

    let value = if app.youtube_input.is_empty() {
        Line::from(vec![Span::styled(
            "https://www.youtube.com/watch?v=...",
            Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::ITALIC),
        )])
    } else {
        Line::from(vec![Span::styled(
            app.youtube_input.as_str(),
            Style::default().fg(Color::White),
        )])
    };

    let prompt = Paragraph::new(vec![
        Line::from(vec![Span::styled(
            "Paste a YouTube URL and press Enter.",
            Style::default()
                .fg(Color::LightCyan)
                .add_modifier(Modifier::BOLD),
        )]),
        Line::from(vec![Span::styled(
            "Esc cancels. Ctrl-U clears. Right-click paste works.",
            Style::default().fg(Color::Gray),
        )]),
        Line::default(),
        Line::from(vec![Span::styled(
            "URL ",
            Style::default()
                .fg(Color::LightYellow)
                .add_modifier(Modifier::BOLD),
        )]),
        value,
    ])
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::LightCyan))
            .title(Line::from(vec![Span::styled(
                "YouTube",
                Style::default()
                    .fg(Color::LightCyan)
                    .add_modifier(Modifier::BOLD),
            )])),
    )
    .wrap(Wrap { trim: true });

    frame.render_widget(prompt, area);
}

fn render_loading_overlay(frame: &mut Frame<'_>, app: &App) {
    let Some(loading) = app.loading.as_ref() else {
        return;
    };

    let area = centered_rect(72, 24, frame.area());
    frame.render_widget(Clear, area);

    let elapsed = format_duration(loading.started_at.elapsed());
    let overlay = Paragraph::new(vec![
        Line::from(vec![Span::styled(
            loading.kind.title(),
            Style::default()
                .fg(Color::LightCyan)
                .add_modifier(Modifier::BOLD),
        )]),
        Line::default(),
        Line::from(vec![
            Span::styled(
                format!("[{}] ", loading.spinner()),
                Style::default()
                    .fg(Color::LightYellow)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(loading.kind.detail(), Style::default().fg(Color::White)),
        ]),
        Line::default(),
        Line::from(vec![
            Span::styled(
                "ELAPSED ",
                Style::default()
                    .fg(Color::LightMagenta)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(elapsed, Style::default().fg(Color::Gray)),
        ]),
        Line::from(vec![Span::styled(
            "Playback commands are paused until preparation finishes.",
            Style::default().fg(Color::Gray),
        )]),
        Line::from(vec![Span::styled(
            "q quits, and +/- still change the volume while this runs.",
            Style::default().fg(Color::Gray),
        )]),
    ])
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::LightCyan))
            .title(Line::from(vec![Span::styled(
                "Working",
                Style::default()
                    .fg(Color::LightCyan)
                    .add_modifier(Modifier::BOLD),
            )])),
    )
    .wrap(Wrap { trim: true });

    frame.render_widget(overlay, area);
}

fn render_dependency_warning(frame: &mut Frame<'_>, app: &App) {
    let Some(warning) = app.warning.as_ref() else {
        return;
    };

    let area = centered_rect(76, 36, frame.area());
    frame.render_widget(Clear, area);

    let popup = Paragraph::new(warning.lines())
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::LightRed))
                .title(Line::from(vec![Span::styled(
                    warning.title.as_str(),
                    Style::default()
                        .fg(Color::LightRed)
                        .add_modifier(Modifier::BOLD),
                )])),
        )
        .wrap(Wrap { trim: true });

    frame.render_widget(popup, area);
}

fn report(app: &mut App, result: Result<()>) {
    if let Err(error) = result {
        let message = format!("{error:#}");
        if let Some(warning) = dependency_warning_from_message(&message) {
            app.warning = Some(warning);
        }
        app.status = message;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InputMode {
    Normal,
    YoutubeUrl,
}

enum BackgroundResult {
    QueueTrackReady { index: usize, track: Track },
    YoutubeTrackReady { track: Track },
    Error { message: String },
}

struct LoadingState {
    kind: LoadingKind,
    receiver: Receiver<BackgroundResult>,
    spinner_frame: usize,
    started_at: Instant,
}

impl LoadingState {
    fn new(kind: LoadingKind, receiver: Receiver<BackgroundResult>) -> Self {
        Self {
            kind,
            receiver,
            spinner_frame: 0,
            started_at: Instant::now(),
        }
    }

    fn advance_spinner(&mut self) {
        self.spinner_frame = (self.spinner_frame + 1) % SPINNER_FRAMES.len();
    }

    fn spinner(&self) -> &'static str {
        SPINNER_FRAMES[self.spinner_frame]
    }
}

#[derive(Clone)]
struct DependencyWarning {
    title: String,
    message: String,
    secondary_message: Option<String>,
    primary_name: &'static str,
    primary_url: &'static str,
    secondary_name: Option<&'static str>,
    secondary_url: Option<&'static str>,
}

impl DependencyWarning {
    fn missing_ffmpeg(reason: impl Into<String>) -> Self {
        Self {
            title: String::from("ffmpeg Required"),
            message: reason.into(),
            secondary_message: Some(String::from(
                "Direct audio files still work, but video files and YouTube playback need ffmpeg.",
            )),
            primary_name: "ffmpeg",
            primary_url: FFMPEG_DOWNLOAD_URL,
            secondary_name: None,
            secondary_url: None,
        }
    }

    fn missing_ytdlp(reason: impl Into<String>) -> Self {
        Self {
            title: String::from("yt-dlp Required"),
            message: reason.into(),
            secondary_message: Some(String::from(
                "YouTube playback needs yt-dlp for downloads and ffmpeg for conversion.",
            )),
            primary_name: "yt-dlp",
            primary_url: YTDLP_DOWNLOAD_URL,
            secondary_name: Some("ffmpeg"),
            secondary_url: Some(FFMPEG_DOWNLOAD_URL),
        }
    }

    fn lines(&self) -> Vec<Line<'static>> {
        let label_style = Style::default()
            .fg(Color::LightYellow)
            .add_modifier(Modifier::BOLD);
        let text_style = Style::default().fg(Color::White);
        let note_style = Style::default().fg(Color::Gray);
        let link_style = Style::default()
            .fg(Color::LightCyan)
            .add_modifier(Modifier::UNDERLINED);

        let mut lines = vec![
            Line::from(vec![Span::styled(self.message.clone(), text_style)]),
        ];

        if let Some(secondary_message) = &self.secondary_message {
            lines.push(Line::default());
            lines.push(Line::from(vec![Span::styled(
                secondary_message.clone(),
                note_style,
            )]));
        }

        lines.push(Line::default());
        lines.push(Line::from(vec![
            Span::styled(
                format!("Download {}: ", self.primary_name),
                label_style,
            ),
            Span::styled(self.primary_url.to_string(), link_style),
        ]));

        if let (Some(name), Some(url)) = (self.secondary_name, self.secondary_url) {
            lines.push(Line::from(vec![
                Span::styled(format!("Download {name}: "), label_style),
                Span::styled(url.to_string(), link_style),
            ]));
        }

        lines.push(Line::default());
        lines.push(Line::from(vec![Span::styled(
            "Press Enter, Space, Esc, or click to dismiss.",
            note_style,
        )]));

        lines
    }
}

#[derive(Clone)]
enum LoadingKind {
    QueueTrack { title: String },
    Youtube { url: String },
}

impl LoadingKind {
    fn title(&self) -> &'static str {
        match self {
            Self::QueueTrack { .. } => "Preparing Media",
            Self::Youtube { .. } => "Loading YouTube",
        }
    }

    fn detail(&self) -> String {
        match self {
            Self::QueueTrack { title, .. } => format!("Extracting audio from {title}"),
            Self::Youtube { url } => format!("Downloading and converting {url}"),
        }
    }
}

#[derive(Clone)]
enum TrackSource {
    Local {
        path: PathBuf,
    },
    Extracted {
        original_path: PathBuf,
        playable_path: PathBuf,
    },
    YoutubePending {
        url: String,
    },
    Youtube {
        url: String,
        video_id: String,
        playable_path: PathBuf,
    },
}

#[derive(Clone)]
struct Track {
    source: TrackSource,
    display_name: String,
    relative_path: String,
}

impl Track {
    fn from_path(root: &Path, path: PathBuf) -> Self {
        let relative_path = display_relative_path(root, &path);
        let display_name = path
            .file_stem()
            .and_then(|value| value.to_str())
            .filter(|value| !value.is_empty())
            .map(|value| value.replace('_', " "))
            .unwrap_or_else(|| relative_path.clone());

        Self {
            source: TrackSource::Local { path },
            display_name,
            relative_path,
        }
    }

    fn from_youtube(
        title: String,
        channel: String,
        url: String,
        video_id: String,
        playable_path: PathBuf,
    ) -> Self {
        let relative_path = if channel.trim().is_empty() {
            format!("YouTube / {video_id}")
        } else {
            format!("YouTube / {channel}")
        };

        Self {
            source: TrackSource::Youtube {
                url,
                video_id,
                playable_path,
            },
            display_name: title,
            relative_path,
        }
    }

    fn from_pending_youtube(url: String) -> Self {
        Self {
            source: TrackSource::YoutubePending { url: url.clone() },
            display_name: String::from("YouTube link"),
            relative_path: String::from("YouTube / pending"),
        }
    }

    fn browser_path(&self) -> Option<&Path> {
        match &self.source {
            TrackSource::Local { path } => Some(path.as_path()),
            TrackSource::Extracted { original_path, .. } => Some(original_path.as_path()),
            TrackSource::YoutubePending { .. } => None,
            TrackSource::Youtube { .. } => None,
        }
    }

    fn playback_path(&self) -> &Path {
        match &self.source {
            TrackSource::Local { path } => path.as_path(),
            TrackSource::Extracted { playable_path, .. } => playable_path.as_path(),
            TrackSource::YoutubePending { .. } => {
                unreachable!("pending YouTube tracks must be resolved before playback")
            }
            TrackSource::Youtube { playable_path, .. } => playable_path.as_path(),
        }
    }

    fn needs_transcode(&self) -> bool {
        matches!(
            &self.source,
            TrackSource::Local { path } if needs_ffmpeg_transcode(path)
        )
    }

    fn local_source_path(&self) -> Option<&Path> {
        match &self.source {
            TrackSource::Local { path } => Some(path.as_path()),
            TrackSource::Extracted { original_path, .. } => Some(original_path.as_path()),
            TrackSource::YoutubePending { .. } => None,
            TrackSource::Youtube { .. } => None,
        }
    }

    fn source_summary(&self) -> Option<String> {
        match &self.source {
            TrackSource::YoutubePending { url } => Some(url.clone()),
            TrackSource::Youtube { url, video_id, .. } => Some(format!("{video_id}  {url}")),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BrowserEntryKind {
    Parent,
    Directory,
    Playlist,
    Track,
}

impl BrowserEntryKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Parent => "parent",
            Self::Directory => "directory",
            Self::Playlist => "playlist",
            Self::Track => "media",
        }
    }
}

#[derive(Clone)]
struct BrowserEntry {
    kind: BrowserEntryKind,
    path: PathBuf,
    label: String,
    relative_path: String,
}

impl BrowserEntry {
    fn parent(path: PathBuf) -> Self {
        Self {
            kind: BrowserEntryKind::Parent,
            path,
            label: String::from("../"),
            relative_path: String::from(".."),
        }
    }

    fn directory(root: &Path, path: PathBuf) -> Self {
        let name = path
            .file_name()
            .and_then(|value| value.to_str())
            .filter(|value| !value.is_empty())
            .unwrap_or("directory");

        Self {
            kind: BrowserEntryKind::Directory,
            relative_path: display_relative_path(root, &path),
            label: format!("[dir] {name}/"),
            path,
        }
    }

    fn track(root: &Path, path: PathBuf) -> Self {
        let track = Track::from_path(root, path.clone());

        Self {
            kind: BrowserEntryKind::Track,
            path,
            relative_path: track.relative_path,
            label: format!("[med] {}", track.display_name),
        }
    }

    fn playlist(root: &Path, path: PathBuf) -> Self {
        let label = path
            .file_stem()
            .and_then(|value| value.to_str())
            .filter(|value| !value.is_empty())
            .map(|value| value.replace('_', " "))
            .unwrap_or_else(|| display_relative_path(root, &path));

        Self {
            kind: BrowserEntryKind::Playlist,
            relative_path: display_relative_path(root, &path),
            label: format!("[pls] {label}"),
            path,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PlaybackState {
    Stopped,
    Loading,
    Playing,
    Paused,
}

impl PlaybackState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Stopped => "stopped",
            Self::Loading => "loading",
            Self::Playing => "playing",
            Self::Paused => "paused",
        }
    }
}

struct App {
    library_root: PathBuf,
    cache_dir: PathBuf,
    current_dir: PathBuf,
    entries: Vec<BrowserEntry>,
    selected: usize,
    browser_offset: usize,
    browser_viewport_rows: usize,
    playback_queue: Vec<Track>,
    queue_index: Option<usize>,
    queue_label: String,
    playing_track: Option<Track>,
    playback: PlaybackState,
    volume: f32,
    started_at: Option<Instant>,
    elapsed_before_pause: Duration,
    current_duration: Option<Duration>,
    status: String,
    should_quit: bool,
    pending_g: bool,
    last_key: String,
    loading: Option<LoadingState>,
    warning: Option<DependencyWarning>,
    input_mode: InputMode,
    youtube_input: String,
    ffmpeg_available: bool,
}

impl App {
    fn new(library_root: PathBuf) -> Result<Self> {
        let entries = scan_browser_entries(&library_root, &library_root)?;
        let cache_dir = env::temp_dir().join("music-player-rs-cache");
        fs::create_dir_all(&cache_dir)
            .with_context(|| format!("failed to create cache directory {}", cache_dir.display()))?;

        let status = if entries.is_empty() {
            format!(
                "{} is empty. Browse into folders, add media files, or press y for YouTube.",
                library_root.display()
            )
        } else {
            format!("Browsing {}", library_root.display())
        };
        let ffmpeg_available = command_available("ffmpeg");
        let warning = (!ffmpeg_available).then(|| {
            DependencyWarning::missing_ffmpeg(
                "ffmpeg was not found on PATH. Video extraction and YouTube playback will not work until it is installed.",
            )
        });

        Ok(Self {
            current_dir: library_root.clone(),
            cache_dir,
            library_root,
            entries,
            selected: 0,
            browser_offset: 0,
            browser_viewport_rows: 1,
            playback_queue: Vec::new(),
            queue_index: None,
            queue_label: String::from("none"),
            playing_track: None,
            playback: PlaybackState::Stopped,
            volume: 0.8,
            started_at: None,
            elapsed_before_pause: Duration::ZERO,
            current_duration: None,
            status,
            should_quit: false,
            pending_g: false,
            last_key: String::from("-"),
            loading: None,
            warning,
            input_mode: InputMode::Normal,
            youtube_input: String::new(),
            ffmpeg_available,
        })
    }

    fn dismiss_warning(&mut self) {
        self.warning = None;
    }

    fn current_track(&self) -> Option<&Track> {
        self.playing_track.as_ref()
    }

    fn selected_entry(&self) -> Option<&BrowserEntry> {
        self.entries.get(self.selected)
    }

    fn current_dir_label(&self) -> String {
        display_relative_path(&self.library_root, &self.current_dir)
    }

    fn queue_summary(&self) -> String {
        if self.playback_queue.is_empty() {
            String::from("none")
        } else {
            let current = self.queue_index.map(|index| index + 1).unwrap_or(0);
            format!(
                "{current}/{} {}",
                self.playback_queue.len(),
                self.queue_label
            )
        }
    }

    fn selection_lines(&self) -> Vec<Line<'static>> {
        match self.selected_entry() {
            Some(entry) => {
                let hint = match entry.kind {
                    BrowserEntryKind::Parent => "Press h or l to move up.",
                    BrowserEntryKind::Directory => {
                        "Press l or Enter to open. Press p to play every media file below it. Press m to write a playlist file."
                    }
                    BrowserEntryKind::Playlist => {
                        "Press Enter, l, or p to play this playlist. Press m to export a copy of its current entries."
                    }
                    BrowserEntryKind::Track => {
                        "Press Enter, l, or p to play this file. Press m to write a single-track playlist."
                    }
                };

                vec![
                    Line::from(vec![
                        Span::styled(
                            "ITEM ",
                            Style::default()
                                .fg(Color::LightBlue)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(entry.label.clone(), entry_kind_style(entry.kind)),
                    ]),
                    Line::from(vec![
                        Span::styled(
                            "TYPE ",
                            Style::default()
                                .fg(Color::LightYellow)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            entry.kind.as_str().to_string(),
                            entry_kind_style(entry.kind).add_modifier(Modifier::BOLD),
                        ),
                    ]),
                    Line::from(vec![
                        Span::styled(
                            "PATH ",
                            Style::default()
                                .fg(Color::LightMagenta)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            entry.relative_path.clone(),
                            Style::default().fg(Color::White),
                        ),
                    ]),
                    Line::default(),
                    Line::from(vec![
                        Span::styled(
                            "TIP ",
                            Style::default()
                                .fg(Color::LightCyan)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(hint.to_string(), Style::default().fg(Color::Gray)),
                    ]),
                ]
            }
            None => vec![Line::from(vec![Span::styled(
                "No entry selected.",
                Style::default()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::DIM),
            )])],
        }
    }

    fn now_playing_lines(&self) -> Vec<Line<'static>> {
        match self.current_track() {
            Some(track) => {
                let current = self.queue_index.map(|index| index + 1).unwrap_or(0);
                let mut lines = vec![
                    Line::from(vec![Span::styled(
                        track.display_name.clone(),
                        Style::default()
                            .fg(Color::LightGreen)
                            .add_modifier(Modifier::BOLD),
                    )]),
                    Line::from(vec![Span::styled(
                        track.relative_path.clone(),
                        Style::default().fg(Color::Gray),
                    )]),
                    Line::default(),
                    Line::from(vec![
                        Span::styled(
                            "QUEUE ",
                            Style::default()
                                .fg(Color::LightMagenta)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(self.queue_label.clone(), Style::default().fg(Color::White)),
                        Span::raw(" "),
                        Span::styled(
                            format!("({current}/{})", self.playback_queue.len()),
                            Style::default().fg(Color::LightBlue),
                        ),
                    ]),
                    Line::from(vec![
                        Span::styled(
                            "STATE ",
                            Style::default()
                                .fg(Color::LightYellow)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            self.playback.as_str(),
                            playback_style(self.playback).add_modifier(Modifier::BOLD),
                        ),
                    ]),
                    Line::from(vec![
                        Span::styled(
                            "VOL ",
                            Style::default()
                                .fg(Color::LightCyan)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            format!("{}%", (self.volume * 100.0).round() as u8),
                            Style::default().fg(Color::Yellow),
                        ),
                    ]),
                ];

                if let Some(summary) = track.source_summary() {
                    lines.push(Line::from(vec![
                        Span::styled(
                            "SRC ",
                            Style::default()
                                .fg(Color::LightYellow)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(summary, Style::default().fg(Color::Gray)),
                    ]));
                }

                lines
            }
            None => vec![
                Line::from(vec![Span::styled(
                    "Nothing playing",
                    Style::default()
                        .fg(Color::DarkGray)
                        .add_modifier(Modifier::BOLD),
                )]),
                Line::default(),
                Line::from(vec![
                    Span::styled(
                        "TIP ",
                        Style::default()
                            .fg(Color::LightCyan)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        "Open a folder with l or play a local file with Enter or p.",
                        Style::default().fg(Color::Gray),
                    ),
                ]),
                Line::from(vec![
                    Span::styled(
                        "YT ",
                        Style::default()
                            .fg(Color::LightMagenta)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        "Press y to paste and play a YouTube link.",
                        Style::default().fg(Color::Gray),
                    ),
                ]),
            ],
        }
    }

    fn select_previous(&mut self) {
        if self.entries.is_empty() {
            return;
        }
        self.selected = self.selected.saturating_sub(1);
        self.ensure_browser_selection_visible();
    }

    fn select_next(&mut self) {
        if self.entries.is_empty() {
            return;
        }
        self.selected = (self.selected + 1).min(self.entries.len() - 1);
        self.ensure_browser_selection_visible();
    }

    fn select_first(&mut self) {
        if self.entries.is_empty() {
            return;
        }
        self.selected = 0;
        self.ensure_browser_selection_visible();
    }

    fn select_last(&mut self) {
        if self.entries.is_empty() {
            return;
        }
        self.selected = self.entries.len() - 1;
        self.ensure_browser_selection_visible();
    }

    fn set_selected(&mut self, index: usize) {
        if self.entries.is_empty() {
            self.selected = 0;
            self.browser_offset = 0;
            return;
        }

        self.selected = index.min(self.entries.len() - 1);
        self.ensure_browser_selection_visible();
    }

    fn sync_browser_viewport_rows(&mut self, rows: usize) {
        self.browser_viewport_rows = rows.max(1);
        self.ensure_browser_selection_visible();
    }

    fn ensure_browser_selection_visible(&mut self) {
        if self.entries.is_empty() {
            self.selected = 0;
            self.browser_offset = 0;
            return;
        }

        self.selected = self.selected.min(self.entries.len() - 1);

        let rows = self.browser_viewport_rows.max(1);
        let max_offset = self.entries.len().saturating_sub(rows);

        if self.selected < self.browser_offset {
            self.browser_offset = self.selected;
        } else if self.selected >= self.browser_offset.saturating_add(rows) {
            self.browser_offset = self.selected + 1 - rows;
        }

        self.browser_offset = self.browser_offset.min(max_offset);
    }

    fn start_youtube_input(&mut self) {
        if !self.ffmpeg_available {
            self.warning = Some(DependencyWarning::missing_ffmpeg(
                "YouTube playback needs ffmpeg to convert downloaded media into playable audio.",
            ));
            self.status = String::from("ffmpeg not found");
            return;
        }

        self.input_mode = InputMode::YoutubeUrl;
        self.youtube_input.clear();
        self.status = String::from("Paste a YouTube URL and press Enter");
    }

    fn cancel_youtube_input(&mut self) {
        self.input_mode = InputMode::Normal;
        self.youtube_input.clear();
        self.status = String::from("Cancelled YouTube input");
    }

    fn submit_youtube_input(&mut self, audio: &mut AudioEngine) -> Result<()> {
        let url = self.youtube_input.trim().to_string();
        if url.is_empty() {
            bail!("enter a YouTube URL first");
        }
        if !looks_like_youtube_url(&url) {
            bail!("only YouTube links are supported right now");
        }

        self.start_youtube_loading(audio, url)?;
        self.input_mode = InputMode::Normal;
        self.youtube_input.clear();
        Ok(())
    }

    fn open_selected(&mut self, audio: &mut AudioEngine) -> Result<()> {
        let Some(entry) = self.selected_entry().cloned() else {
            self.status = format!("{} is empty", self.current_dir.display());
            return Ok(());
        };

        match entry.kind {
            BrowserEntryKind::Parent => {
                let previous_dir = self.current_dir.clone();
                self.open_directory(entry.path, Some(previous_dir))
            }
            BrowserEntryKind::Directory => self.open_directory(entry.path, None),
            BrowserEntryKind::Playlist => self.play_playlist(audio, entry.path),
            BrowserEntryKind::Track => self.play_track(audio, entry.path),
        }
    }

    fn go_parent(&mut self) -> Result<()> {
        if self.current_dir == self.library_root {
            self.status = String::from("Already at the root directory");
            return Ok(());
        }

        let previous_dir = self.current_dir.clone();
        let parent = self
            .current_dir
            .parent()
            .map(Path::to_path_buf)
            .context("current directory has no parent")?;

        self.open_directory(parent, Some(previous_dir))
    }

    fn open_directory(
        &mut self,
        target_dir: PathBuf,
        preferred_selection: Option<PathBuf>,
    ) -> Result<()> {
        let entries = scan_browser_entries(&self.library_root, &target_dir)?;
        self.current_dir = target_dir;
        self.entries = entries;
        self.selected = preferred_selection
            .as_ref()
            .and_then(|path| self.entries.iter().position(|entry| entry.path == *path))
            .unwrap_or(0);
        self.ensure_browser_selection_visible();
        self.status = format!("Browsing {}", self.current_dir_label());
        Ok(())
    }

    fn play_selected(&mut self, audio: &mut AudioEngine) -> Result<()> {
        let Some(entry) = self.selected_entry().cloned() else {
            self.status = format!("{} is empty", self.current_dir.display());
            return Ok(());
        };

        match entry.kind {
            BrowserEntryKind::Parent => {
                self.status = String::from("Select a directory or media file to play");
                Ok(())
            }
            BrowserEntryKind::Directory => self.play_directory(audio, entry.path),
            BrowserEntryKind::Playlist => self.play_playlist(audio, entry.path),
            BrowserEntryKind::Track => self.play_track(audio, entry.path),
        }
    }

    fn play_track(&mut self, audio: &mut AudioEngine, path: PathBuf) -> Result<()> {
        let tracks = scan_tracks_in_directory(&self.library_root, &self.current_dir)?;
        if tracks.is_empty() {
            self.status = format!("No media files found in {}", self.current_dir_label());
            return Ok(());
        }

        let start_index = tracks
            .iter()
            .position(|track| track.local_source_path() == Some(path.as_path()))
            .context("selected file is missing from the current folder queue")?;

        let label = format!("folder {}", self.current_dir_label());
        self.start_queue(audio, tracks, start_index, label)
    }

    fn play_directory(&mut self, audio: &mut AudioEngine, path: PathBuf) -> Result<()> {
        let tracks = scan_tracks_recursive(&self.library_root, &path)?;
        if tracks.is_empty() {
            self.status = format!(
                "No media files found in {}",
                display_relative_path(&self.library_root, &path)
            );
            return Ok(());
        }

        let label = format!("dir {}", display_relative_path(&self.library_root, &path));
        self.start_queue(audio, tracks, 0, label)
    }

    fn play_playlist(&mut self, audio: &mut AudioEngine, path: PathBuf) -> Result<()> {
        let tracks = load_playlist_tracks(&self.library_root, &path)?;
        if tracks.is_empty() {
            bail!("playlist {} has no playable entries", path.display());
        }

        let label = format!(
            "playlist {}",
            display_relative_path(&self.library_root, &path)
        );
        self.start_queue(audio, tracks, 0, label)
    }

    fn start_queue(
        &mut self,
        audio: &mut AudioEngine,
        tracks: Vec<Track>,
        start_index: usize,
        label: String,
    ) -> Result<()> {
        self.playback_queue = tracks;
        self.queue_index = Some(start_index.min(self.playback_queue.len() - 1));
        self.queue_label = label;
        self.play_current_queue_track(audio)
    }

    fn play_current_queue_track(&mut self, audio: &mut AudioEngine) -> Result<()> {
        let index = self
            .queue_index
            .context("queue is not positioned on a track")?;
        let track = self
            .playback_queue
            .get(index)
            .cloned()
            .context("queue index is out of bounds")?;

        if let TrackSource::YoutubePending { url } = &track.source {
            if !self.ffmpeg_available {
                self.warning = Some(DependencyWarning::missing_ffmpeg(
                    "YouTube playback needs ffmpeg to convert the downloaded media.",
                ));
                self.status = String::from("ffmpeg not found");
                return Ok(());
            }
            return self.start_queue_youtube_track_loading(audio, index, url.clone(), track);
        }

        if track.needs_transcode() {
            if !self.ffmpeg_available {
                self.warning = Some(DependencyWarning::missing_ffmpeg(
                    "This media file needs ffmpeg to extract playable audio from its container.",
                ));
                self.status = String::from("ffmpeg not found");
                return Ok(());
            }
            return self.start_queue_track_loading(audio, index);
        }

        self.start_track_playback(audio, track)
    }

    fn start_track_playback(&mut self, audio: &mut AudioEngine, track: Track) -> Result<()> {
        let duration = audio
            .load_and_play(track.playback_path(), self.volume)
            .with_context(|| format!("failed to play {}", track.display_name))?;

        self.playing_track = Some(track.clone());
        self.loading = None;
        self.playback = PlaybackState::Playing;
        self.started_at = Some(Instant::now());
        self.elapsed_before_pause = Duration::ZERO;
        self.current_duration = duration;
        self.status = format!("Playing {}", track.display_name);
        Ok(())
    }

    fn start_queue_track_loading(&mut self, audio: &mut AudioEngine, index: usize) -> Result<()> {
        let track = self
            .playback_queue
            .get(index)
            .cloned()
            .context("queue index is out of bounds")?;
        let title = track.display_name.clone();
        let cache_dir = self.cache_dir.clone();

        self.start_loading_job(
            audio,
            LoadingKind::QueueTrack { title },
            Some(track.clone()),
            move || {
                let track = prepare_local_track(&cache_dir, track)?;
                Ok(BackgroundResult::QueueTrackReady { index, track })
            },
        )
    }

    fn start_queue_youtube_track_loading(
        &mut self,
        audio: &mut AudioEngine,
        index: usize,
        url: String,
        preview_track: Track,
    ) -> Result<()> {
        let cache_dir = self.cache_dir.clone();

        self.start_loading_job(
            audio,
            LoadingKind::Youtube { url: url.clone() },
            Some(preview_track),
            move || {
                let track = fetch_youtube_track(&cache_dir, &url)?;
                Ok(BackgroundResult::QueueTrackReady { index, track })
            },
        )
    }

    fn start_youtube_loading(&mut self, audio: &mut AudioEngine, url: String) -> Result<()> {
        let cache_dir = self.cache_dir.clone();

        self.start_loading_job(
            audio,
            LoadingKind::Youtube { url: url.clone() },
            None,
            move || {
                let track = fetch_youtube_track(&cache_dir, &url)?;
                Ok(BackgroundResult::YoutubeTrackReady { track })
            },
        )
    }

    fn start_loading_job<F>(
        &mut self,
        audio: &mut AudioEngine,
        kind: LoadingKind,
        preview_track: Option<Track>,
        job: F,
    ) -> Result<()>
    where
        F: FnOnce() -> Result<BackgroundResult> + Send + 'static,
    {
        if self.loading.is_some() {
            bail!("already preparing media");
        }

        let status = kind.detail();
        let (sender, receiver) = mpsc::channel();

        audio.reset_sink(self.volume)?;
        self.loading = Some(LoadingState::new(kind, receiver));
        self.playing_track = preview_track;
        self.playback = PlaybackState::Loading;
        self.started_at = None;
        self.elapsed_before_pause = Duration::ZERO;
        self.current_duration = None;
        self.status = status;

        thread::spawn(move || {
            let result = match job() {
                Ok(result) => result,
                Err(error) => BackgroundResult::Error {
                    message: format!("{error:#}"),
                },
            };
            let _ = sender.send(result);
        });

        Ok(())
    }

    fn seek_by(&mut self, audio: &AudioEngine, delta_seconds: i64) -> Result<()> {
        match self.playback {
            PlaybackState::Stopped => bail!("nothing is playing"),
            PlaybackState::Loading => bail!("media is still preparing"),
            PlaybackState::Playing | PlaybackState::Paused => {}
        }

        let current = self.elapsed();
        let delta = Duration::from_secs(delta_seconds.unsigned_abs());
        let mut target = if delta_seconds.is_negative() {
            current.saturating_sub(delta)
        } else {
            current.saturating_add(delta)
        };

        if let Some(duration) = self.current_duration {
            target = target.min(duration);
        }

        self.seek_to(audio, target)
    }

    fn seek_to_ratio(&mut self, audio: &AudioEngine, ratio: f64) -> Result<()> {
        match self.playback {
            PlaybackState::Stopped => bail!("nothing is playing"),
            PlaybackState::Loading => bail!("media is still preparing"),
            PlaybackState::Playing | PlaybackState::Paused => {}
        }

        let duration = self
            .current_duration
            .context("current track duration is not available")?;
        let target = Duration::from_secs_f64(duration.as_secs_f64() * ratio.clamp(0.0, 1.0));
        self.seek_to(audio, target)
    }

    fn seek_to(&mut self, audio: &AudioEngine, mut target: Duration) -> Result<()> {
        match self.playback {
            PlaybackState::Stopped => bail!("nothing is playing"),
            PlaybackState::Loading => bail!("media is still preparing"),
            PlaybackState::Playing | PlaybackState::Paused => {}
        }

        if let Some(duration) = self.current_duration {
            target = target.min(duration);
        }

        audio.seek_to(target)?;
        self.elapsed_before_pause = target;
        if self.playback == PlaybackState::Playing {
            self.started_at = Some(Instant::now());
        } else {
            self.started_at = None;
        }

        self.status = format!("Seek {}", self.progress_label());
        Ok(())
    }

    fn poll_loading(&mut self, audio: &mut AudioEngine) -> Result<()> {
        let Some(mut loading) = self.loading.take() else {
            return Ok(());
        };

        loading.advance_spinner();
        match loading.receiver.try_recv() {
            Ok(result) => self.handle_background_result(audio, result),
            Err(TryRecvError::Empty) => {
                self.loading = Some(loading);
                Ok(())
            }
            Err(TryRecvError::Disconnected) => {
                self.playback = PlaybackState::Stopped;
                self.playing_track = None;
                self.started_at = None;
                self.elapsed_before_pause = Duration::ZERO;
                self.current_duration = None;
                self.status = String::from("background media preparation stopped unexpectedly");
                Ok(())
            }
        }
    }

    fn handle_background_result(
        &mut self,
        audio: &mut AudioEngine,
        result: BackgroundResult,
    ) -> Result<()> {
        self.loading = None;

        match result {
            BackgroundResult::QueueTrackReady { index, track } => {
                let slot = self
                    .playback_queue
                    .get_mut(index)
                    .context("prepared track is no longer in the queue")?;
                *slot = track.clone();
                self.queue_index = Some(index);
                self.start_track_playback(audio, track)
            }
            BackgroundResult::YoutubeTrackReady { track } => {
                self.playback_queue = vec![track.clone()];
                self.queue_index = Some(0);
                self.queue_label = String::from("youtube");
                self.start_track_playback(audio, track)
            }
            BackgroundResult::Error { message } => {
                self.playback = PlaybackState::Stopped;
                self.playing_track = None;
                self.started_at = None;
                self.elapsed_before_pause = Duration::ZERO;
                self.current_duration = None;
                if let Some(warning) = dependency_warning_from_message(&message) {
                    self.warning = Some(warning);
                }
                self.status = message;
                Ok(())
            }
        }
    }

    fn toggle_pause(&mut self, audio: &mut AudioEngine) -> Result<()> {
        match self.playback {
            PlaybackState::Stopped => {
                if self.queue_index.is_some() && !self.playback_queue.is_empty() {
                    self.play_current_queue_track(audio)
                } else {
                    self.play_selected(audio)
                }
            }
            PlaybackState::Playing => {
                audio.pause();
                self.elapsed_before_pause = self.elapsed();
                self.started_at = None;
                self.playback = PlaybackState::Paused;
                self.status = String::from("Paused playback");
                Ok(())
            }
            PlaybackState::Paused => {
                audio.play();
                self.started_at = Some(Instant::now());
                self.playback = PlaybackState::Playing;
                self.status = String::from("Resumed playback");
                Ok(())
            }
            PlaybackState::Loading => {
                self.status = String::from("Still preparing media");
                Ok(())
            }
        }
    }

    fn next_track(&mut self, audio: &mut AudioEngine, wrap: bool) -> Result<()> {
        if self.playback_queue.is_empty() {
            self.status = String::from("No active queue");
            return Ok(());
        }

        let next_index = match self.queue_index {
            Some(index) if index + 1 < self.playback_queue.len() => Some(index + 1),
            Some(_) if wrap => Some(0),
            Some(_) => None,
            None => Some(0),
        };

        match next_index {
            Some(index) => {
                self.queue_index = Some(index);
                self.play_current_queue_track(audio)
            }
            None => {
                self.stop(audio)?;
                self.status = String::from("Reached end of queue");
                Ok(())
            }
        }
    }

    fn previous_track(&mut self, audio: &mut AudioEngine, wrap: bool) -> Result<()> {
        if self.playback_queue.is_empty() {
            self.status = String::from("No active queue");
            return Ok(());
        }

        let previous_index = match self.queue_index {
            Some(index) if index > 0 => Some(index - 1),
            Some(0) if wrap => Some(self.playback_queue.len() - 1),
            Some(_) => Some(0),
            None if wrap => Some(self.playback_queue.len() - 1),
            None => Some(0),
        };

        if let Some(index) = previous_index {
            self.queue_index = Some(index);
            self.play_current_queue_track(audio)
        } else {
            Ok(())
        }
    }

    fn stop(&mut self, audio: &mut AudioEngine) -> Result<()> {
        audio.reset_sink(self.volume)?;
        self.loading = None;
        self.playing_track = None;
        self.playback = PlaybackState::Stopped;
        self.started_at = None;
        self.elapsed_before_pause = Duration::ZERO;
        self.current_duration = None;
        Ok(())
    }

    fn increase_volume(&mut self, audio: &AudioEngine) {
        self.volume = (self.volume + 0.05).min(1.5);
        audio.set_volume(self.volume);
        self.status = format!("Volume {}%", (self.volume * 100.0).round() as u8);
    }

    fn decrease_volume(&mut self, audio: &AudioEngine) {
        self.volume = (self.volume - 0.05).max(0.0);
        audio.set_volume(self.volume);
        self.status = format!("Volume {}%", (self.volume * 100.0).round() as u8);
    }

    fn rescan(&mut self) -> Result<()> {
        let selected_path = self.selected_entry().map(|entry| entry.path.clone());
        self.entries = scan_browser_entries(&self.library_root, &self.current_dir)?;
        self.selected = selected_path
            .as_ref()
            .and_then(|path| self.entries.iter().position(|entry| entry.path == *path))
            .unwrap_or(0);
        self.ensure_browser_selection_visible();
        self.status = format!("Rescanned {}", self.current_dir_label());
        Ok(())
    }

    fn export_selected_playlist_file(&mut self) -> Result<()> {
        let Some(entry) = self.selected_entry().cloned() else {
            bail!("nothing is selected");
        };

        let (tracks, base_output) = match entry.kind {
            BrowserEntryKind::Parent => bail!("select a directory, playlist, or media file first"),
            BrowserEntryKind::Directory => (
                scan_tracks_recursive(&self.library_root, &entry.path)?,
                entry.path.with_extension("m3u"),
            ),
            BrowserEntryKind::Playlist => (
                load_playlist_tracks(&self.library_root, &entry.path)?,
                entry.path.with_file_name(format!(
                    "{}-copy.m3u",
                    entry
                        .path
                        .file_stem()
                        .and_then(|value| value.to_str())
                        .filter(|value| !value.is_empty())
                        .unwrap_or("playlist")
                )),
            ),
            BrowserEntryKind::Track => (
                vec![Track::from_path(&self.library_root, entry.path.clone())],
                entry.path.with_extension("m3u"),
            ),
        };

        if tracks.is_empty() {
            bail!("no playable tracks found for this playlist export");
        }

        let output = unique_playlist_path(base_output);
        write_m3u_playlist(&output, &tracks)?;
        self.status = format!(
            "Saved playlist {} ({} tracks)",
            display_relative_path(&self.library_root, &output),
            tracks.len()
        );
        Ok(())
    }

    fn save_active_queue_playlist(&mut self) -> Result<()> {
        if self.playback_queue.is_empty() {
            bail!("no active queue to save");
        }

        let base_name = sanitize_playlist_name(&self.queue_label);
        let output = unique_playlist_path(self.current_dir.join(format!("{base_name}.m3u")));
        write_m3u_playlist(&output, &self.playback_queue)?;
        self.status = format!(
            "Saved queue playlist {} ({} tracks)",
            display_relative_path(&self.library_root, &output),
            self.playback_queue.len()
        );
        Ok(())
    }

    fn tick(&mut self, audio: &mut AudioEngine) -> Result<()> {
        self.poll_loading(audio)?;

        if self.playback == PlaybackState::Playing && audio.is_empty() {
            self.next_track(audio, false)?;
        }
        Ok(())
    }

    fn elapsed(&self) -> Duration {
        let live_elapsed = self
            .started_at
            .map(|started_at| started_at.elapsed())
            .unwrap_or(Duration::ZERO);
        self.elapsed_before_pause + live_elapsed
    }

    fn progress_ratio(&self) -> f64 {
        match self.current_duration {
            Some(duration) if !duration.is_zero() => {
                (self.elapsed().as_secs_f64() / duration.as_secs_f64()).clamp(0.0, 1.0)
            }
            _ => 0.0,
        }
    }

    fn progress_label(&self) -> String {
        let elapsed = format_duration(self.elapsed());
        let total = self
            .current_duration
            .map(format_duration)
            .unwrap_or_else(|| String::from("--:--"));
        format!("{elapsed} / {total}")
    }
}

fn browser_entry_item(entry: &BrowserEntry, is_playing: bool) -> ListItem<'static> {
    let name_style = if is_playing {
        Style::default()
            .fg(Color::LightGreen)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::White)
    };

    let line = match entry.kind {
        BrowserEntryKind::Parent => Line::from(vec![
            Span::styled(
                "[up]",
                Style::default()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" "),
            Span::styled("../", Style::default().fg(Color::DarkGray)),
        ]),
        BrowserEntryKind::Directory => {
            let name = entry
                .path
                .file_name()
                .and_then(|value| value.to_str())
                .filter(|value| !value.is_empty())
                .unwrap_or("directory");
            Line::from(vec![
                Span::styled(
                    "[dir]",
                    Style::default()
                        .fg(Color::LightCyan)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(" "),
                Span::styled(format!("{name}/"), name_style),
            ])
        }
        BrowserEntryKind::Playlist => {
            let name = entry
                .path
                .file_stem()
                .and_then(|value| value.to_str())
                .filter(|value| !value.is_empty())
                .map(|value| value.replace('_', " "))
                .unwrap_or_else(|| entry.relative_path.clone());
            Line::from(vec![
                Span::styled(
                    "[pls]",
                    Style::default()
                        .fg(Color::LightMagenta)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(" "),
                Span::styled(name, name_style),
            ])
        }
        BrowserEntryKind::Track => {
            let name = entry
                .path
                .file_stem()
                .and_then(|value| value.to_str())
                .filter(|value| !value.is_empty())
                .map(|value| value.replace('_', " "))
                .unwrap_or_else(|| entry.relative_path.clone());
            Line::from(vec![
                Span::styled(
                    "[med]",
                    if is_playing {
                        Style::default()
                            .fg(Color::LightGreen)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default()
                            .fg(Color::Gray)
                            .add_modifier(Modifier::BOLD)
                    },
                ),
                Span::raw(" "),
                Span::styled(name, name_style),
            ])
        }
    };

    ListItem::new(line)
}

fn help_lines() -> Vec<Line<'static>> {
    let key_style = Style::default()
        .fg(Color::LightCyan)
        .add_modifier(Modifier::BOLD);
    let desc_style = Style::default().fg(Color::Gray);

    vec![
        Line::from(vec![
            Span::styled("j/k or wheel", key_style),
            Span::styled(" move", desc_style),
        ]),
        Line::from(vec![
            Span::styled("h", key_style),
            Span::styled(" go up", desc_style),
        ]),
        Line::from(vec![
            Span::styled("l or Enter", key_style),
            Span::styled(" open dir or play file", desc_style),
        ]),
        Line::from(vec![
            Span::styled("Left click", key_style),
            Span::styled(
                " browser select, or click Now Playing to play or pause",
                desc_style,
            ),
        ]),
        Line::from(vec![
            Span::styled("Right click", key_style),
            Span::styled(" browser play, or click Now Playing to stop", desc_style),
        ]),
        Line::from(vec![
            Span::styled("p", key_style),
            Span::styled(" play selection, directories recurse", desc_style),
        ]),
        Line::from(vec![
            Span::styled("y", key_style),
            Span::styled(" paste a YouTube URL", desc_style),
        ]),
        Line::from(vec![
            Span::styled("m", key_style),
            Span::styled(" make playlist from selection", desc_style),
        ]),
        Line::from(vec![
            Span::styled("M", key_style),
            Span::styled(" save active queue as playlist", desc_style),
        ]),
        Line::from(vec![
            Span::styled("n/b", key_style),
            Span::styled(" next or previous in queue", desc_style),
        ]),
        Line::from(vec![
            Span::styled("H/L", key_style),
            Span::styled(" seek -/+5s", desc_style),
        ]),
        Line::from(vec![
            Span::styled("Progress click", key_style),
            Span::styled(" seek to position", desc_style),
        ]),
        Line::from(vec![
            Span::styled("gg/G", key_style),
            Span::styled(" top or bottom", desc_style),
        ]),
        Line::from(vec![
            Span::styled("Space", key_style),
            Span::styled(" pause or resume", desc_style),
        ]),
        Line::from(vec![
            Span::styled("+/-", key_style),
            Span::styled(" volume", desc_style),
        ]),
        Line::from(vec![
            Span::styled("r", key_style),
            Span::styled(" rescan", desc_style),
        ]),
        Line::from(vec![
            Span::styled("q", key_style),
            Span::styled(" quit", desc_style),
        ]),
    ]
}

fn centered_rect(percent_x: u16, percent_y: u16, area: Rect) -> Rect {
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .flex(Flex::Center)
        .split(area);

    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .flex(Flex::Center)
        .split(vertical[1])[1]
}

fn inner_block_area(area: Rect) -> Rect {
    Rect::new(
        area.x.saturating_add(1),
        area.y.saturating_add(1),
        area.width.saturating_sub(2),
        area.height.saturating_sub(2),
    )
}

fn rect_contains(area: Rect, column: u16, row: u16) -> bool {
    column >= area.x
        && column < area.x.saturating_add(area.width)
        && row >= area.y
        && row < area.y.saturating_add(area.height)
}

fn browser_index_at(app: &App, browser_area: Rect, column: u16, row: u16) -> Option<usize> {
    let list_area = inner_block_area(browser_area);
    if !rect_contains(list_area, column, row) {
        return None;
    }

    let row_index = usize::from(row.saturating_sub(list_area.y));
    let index = app.browser_offset + row_index;
    (index < app.entries.len()).then_some(index)
}

fn progress_ratio_at(progress_area: Rect, column: u16, row: u16) -> Option<f64> {
    let bar_area = inner_block_area(progress_area);
    if bar_area.width == 0 || bar_area.height == 0 || !rect_contains(bar_area, column, row) {
        return None;
    }

    let relative_x = column.saturating_sub(bar_area.x);
    let denominator = bar_area.width.saturating_sub(1).max(1);
    Some(f64::from(relative_x) / f64::from(denominator))
}

fn entry_kind_style(kind: BrowserEntryKind) -> Style {
    match kind {
        BrowserEntryKind::Parent => Style::default().fg(Color::DarkGray),
        BrowserEntryKind::Directory => Style::default().fg(Color::LightCyan),
        BrowserEntryKind::Playlist => Style::default().fg(Color::LightMagenta),
        BrowserEntryKind::Track => Style::default().fg(Color::White),
    }
}

fn playback_style(playback: PlaybackState) -> Style {
    match playback {
        PlaybackState::Stopped => Style::default().fg(Color::DarkGray),
        PlaybackState::Loading => Style::default().fg(Color::LightCyan),
        PlaybackState::Playing => Style::default().fg(Color::LightGreen),
        PlaybackState::Paused => Style::default().fg(Color::LightYellow),
    }
}

fn status_style(status: &str) -> Style {
    let status_lower = status.to_ascii_lowercase();

    if [
        "failed",
        "error",
        "could not",
        "no media",
        "only youtube links",
    ]
    .iter()
    .any(|needle| status_lower.contains(needle))
    {
        Style::default().fg(Color::LightRed)
    } else if status.starts_with("Playing") || status.starts_with("Resumed") {
        Style::default().fg(Color::LightGreen)
    } else if status.starts_with("Paused") {
        Style::default().fg(Color::LightYellow)
    } else if status.starts_with("Seek")
        || status.starts_with("Extracting")
        || status.starts_with("Downloading")
        || status.starts_with("Saved playlist")
        || status.starts_with("Saved queue playlist")
    {
        Style::default().fg(Color::LightMagenta)
    } else if status.starts_with("Volume")
        || status.starts_with("Browsing")
        || status.starts_with("Rescanned")
        || status.starts_with("Still preparing")
        || status.starts_with("Paste a YouTube URL")
    {
        Style::default().fg(Color::LightCyan)
    } else {
        Style::default().fg(Color::White)
    }
}

struct AudioEngine {
    _stream: OutputStream,
    handle: OutputStreamHandle,
    sink: Sink,
}

impl AudioEngine {
    fn new() -> Result<Self> {
        let (_stream, handle) =
            OutputStream::try_default().context("no audio output device is available")?;
        let sink = Sink::try_new(&handle).context("failed to create audio sink")?;

        Ok(Self {
            _stream,
            handle,
            sink,
        })
    }

    fn load_and_play(&mut self, path: &Path, volume: f32) -> Result<Option<Duration>> {
        self.reset_sink(volume)?;

        let file =
            File::open(path).with_context(|| format!("could not open {}", path.display()))?;
        let decoder = Decoder::new(BufReader::new(file))
            .with_context(|| format!("could not decode {}", path.display()))?;
        let duration = decoder.total_duration();

        self.sink.append(decoder);
        self.sink.play();

        Ok(duration)
    }

    fn reset_sink(&mut self, volume: f32) -> Result<()> {
        self.sink.stop();
        self.sink = Sink::try_new(&self.handle).context("failed to recreate audio sink")?;
        self.sink.set_volume(volume);
        Ok(())
    }

    fn pause(&self) {
        self.sink.pause();
    }

    fn play(&self) {
        self.sink.play();
    }

    fn set_volume(&self, volume: f32) {
        self.sink.set_volume(volume);
    }

    fn seek_to(&self, position: Duration) -> Result<()> {
        self.sink
            .try_seek(position)
            .map_err(|error| anyhow!("failed to seek within the current track: {error:?}"))
    }

    fn is_empty(&self) -> bool {
        self.sink.empty()
    }
}

fn scan_browser_entries(root: &Path, dir: &Path) -> Result<Vec<BrowserEntry>> {
    let mut directories = Vec::new();
    let mut playlists = Vec::new();
    let mut tracks = Vec::new();

    for entry in
        fs::read_dir(dir).with_context(|| format!("failed to read directory {}", dir.display()))?
    {
        let entry = entry.with_context(|| format!("failed to read entry in {}", dir.display()))?;
        let path = entry.path();
        if path.is_dir() {
            directories.push(BrowserEntry::directory(root, path));
        } else if is_playlist_file(&path) {
            playlists.push(BrowserEntry::playlist(root, path));
        } else if is_media_file(&path) {
            tracks.push(BrowserEntry::track(root, path));
        }
    }

    directories.sort_by(|left, right| left.label.cmp(&right.label));
    playlists.sort_by(|left, right| left.label.cmp(&right.label));
    tracks.sort_by(|left, right| left.label.cmp(&right.label));

    let mut entries = Vec::new();
    if dir != root {
        let parent = dir
            .parent()
            .map(Path::to_path_buf)
            .context("directory has no parent")?;
        entries.push(BrowserEntry::parent(parent));
    }
    entries.extend(directories);
    entries.extend(playlists);
    entries.extend(tracks);
    Ok(entries)
}

fn scan_tracks_in_directory(root: &Path, dir: &Path) -> Result<Vec<Track>> {
    let mut tracks = Vec::new();

    for entry in
        fs::read_dir(dir).with_context(|| format!("failed to read directory {}", dir.display()))?
    {
        let entry = entry.with_context(|| format!("failed to read entry in {}", dir.display()))?;
        let path = entry.path();
        if path.is_file() && is_media_file(&path) {
            tracks.push(Track::from_path(root, path));
        }
    }

    tracks.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
    Ok(tracks)
}

fn scan_tracks_recursive(root: &Path, dir: &Path) -> Result<Vec<Track>> {
    let mut tracks = Vec::new();
    collect_tracks(root, dir, &mut tracks)?;
    tracks.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
    Ok(tracks)
}

fn collect_tracks(root: &Path, path: &Path, tracks: &mut Vec<Track>) -> Result<()> {
    if path.is_file() {
        if is_media_file(path) {
            tracks.push(Track::from_path(root, path.to_path_buf()));
        }
        return Ok(());
    }

    for entry in fs::read_dir(path)
        .with_context(|| format!("failed to read directory {}", path.display()))?
    {
        let entry = entry.with_context(|| format!("failed to read entry in {}", path.display()))?;
        let entry_path = entry.path();
        if entry_path.is_dir() {
            collect_tracks(root, &entry_path, tracks)?;
        } else if is_media_file(&entry_path) {
            tracks.push(Track::from_path(root, entry_path));
        }
    }

    Ok(())
}

fn is_media_file(path: &Path) -> bool {
    path.extension()
        .and_then(|value| value.to_str())
        .map(|extension| {
            MEDIA_EXTENSIONS
                .iter()
                .any(|allowed| extension.eq_ignore_ascii_case(allowed))
        })
        .unwrap_or(false)
}

fn is_playlist_file(path: &Path) -> bool {
    path.extension()
        .and_then(|value| value.to_str())
        .map(|extension| {
            PLAYLIST_EXTENSIONS
                .iter()
                .any(|allowed| extension.eq_ignore_ascii_case(allowed))
        })
        .unwrap_or(false)
}

fn load_playlist_tracks(root: &Path, playlist_path: &Path) -> Result<Vec<Track>> {
    let playlist_dir = playlist_path
        .parent()
        .context("playlist file does not have a parent directory")?;
    let content = fs::read_to_string(playlist_path)
        .with_context(|| format!("failed to read playlist {}", playlist_path.display()))?;

    let mut tracks = Vec::new();
    for line in content.lines() {
        let entry = line.trim();
        if entry.is_empty() || entry.starts_with('#') {
            continue;
        }

        if looks_like_youtube_url(entry) {
            tracks.push(Track::from_pending_youtube(entry.to_string()));
            continue;
        }

        let raw_path = PathBuf::from(entry);
        let resolved = if raw_path.is_absolute() {
            raw_path
        } else {
            playlist_dir.join(raw_path)
        };

        if !resolved.exists() {
            continue;
        }

        let resolved = fs::canonicalize(&resolved).unwrap_or(resolved);
        if resolved.is_dir() {
            tracks.extend(scan_tracks_recursive(root, &resolved)?);
        } else if is_media_file(&resolved) {
            tracks.push(Track::from_path(root, resolved));
        }
    }

    if tracks.is_empty() {
        bail!(
            "playlist {} has no playable entries",
            playlist_path.display()
        );
    }

    Ok(tracks)
}

fn write_m3u_playlist(path: &Path, tracks: &[Track]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create playlist directory {}", parent.display()))?;
    }

    let mut content = String::from("#EXTM3U\n");
    for track in tracks {
        content.push_str("#EXTINF:-1,");
        content.push_str(&track.display_name.replace('\n', " "));
        content.push('\n');
        content.push_str(&playlist_entry_value(track));
        content.push('\n');
    }

    fs::write(path, content).with_context(|| format!("failed to write {}", path.display()))
}

fn playlist_entry_value(track: &Track) -> String {
    match &track.source {
        TrackSource::Local { path } => path.display().to_string(),
        TrackSource::Extracted { original_path, .. } => original_path.display().to_string(),
        TrackSource::YoutubePending { url } => url.clone(),
        TrackSource::Youtube { url, .. } => url.clone(),
    }
}

fn unique_playlist_path(base_path: PathBuf) -> PathBuf {
    if !base_path.exists() {
        return base_path;
    }

    let parent = base_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let stem = base_path
        .file_stem()
        .and_then(|value| value.to_str())
        .filter(|value| !value.is_empty())
        .unwrap_or("playlist");
    let extension = base_path
        .extension()
        .and_then(|value| value.to_str())
        .filter(|value| !value.is_empty())
        .unwrap_or("m3u");

    for index in 2.. {
        let candidate = parent.join(format!("{stem}-{index}.{extension}"));
        if !candidate.exists() {
            return candidate;
        }
    }

    unreachable!("playlist path generation should always find a free name")
}

fn sanitize_playlist_name(value: &str) -> String {
    let mut sanitized = String::new();

    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() {
            sanitized.push(ch.to_ascii_lowercase());
        } else if !sanitized.ends_with('-') {
            sanitized.push('-');
        }
    }

    let sanitized = sanitized.trim_matches('-').to_string();
    if sanitized.is_empty() {
        String::from("playlist")
    } else {
        sanitized
    }
}

fn needs_ffmpeg_transcode(path: &Path) -> bool {
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default();

    !DIRECT_PLAY_EXTENSIONS
        .iter()
        .any(|allowed| extension.eq_ignore_ascii_case(allowed))
}

fn cached_local_media_path(cache_dir: &Path, source_path: &Path) -> PathBuf {
    let mut hasher = DefaultHasher::new();
    source_path.to_string_lossy().hash(&mut hasher);
    let hash = hasher.finish();
    cache_dir.join(format!("local-{hash:016x}.mp3"))
}

fn prepare_local_track(cache_dir: &Path, mut track: Track) -> Result<Track> {
    if !track.needs_transcode() {
        return Ok(track);
    }

    let source_path = track
        .local_source_path()
        .context("track does not have a local source path")?
        .to_path_buf();
    let playable_path = cached_local_media_path(cache_dir, &source_path);

    if !playable_path.exists() {
        transcode_media_to_mp3(&source_path, &playable_path)?;
    }

    track.source = TrackSource::Extracted {
        original_path: source_path,
        playable_path,
    };
    Ok(track)
}

fn fetch_youtube_track(cache_dir: &Path, url: &str) -> Result<Track> {
    let options = youtube_video_options();
    let video = YoutubeVideo::new_with_options(url, options.clone())
        .with_context(|| format!("failed to open YouTube link {url}"))?;
    let info = video
        .get_info()
        .context("failed to fetch YouTube video metadata")?;

    let video_id = info.video_details.video_id.clone();
    let title = info.video_details.title.trim().to_string();
    let channel = info.video_details.owner_channel_name.trim().to_string();
    let source_path = cache_dir.join(format!("youtube-{video_id}-source.bin"));
    let playable_path = cache_dir.join(format!("youtube-{video_id}.mp3"));

    if !playable_path.exists() {
        if !source_path.exists() {
            download_youtube_source(cache_dir, url, &source_path)?;
        }
        transcode_media_to_mp3(&source_path, &playable_path)?;
    }

    Ok(Track::from_youtube(
        title,
        channel,
        url.to_string(),
        video_id,
        playable_path,
    ))
}

fn transcode_media_to_mp3(input: &Path, output: &Path) -> Result<()> {
    if let Some(parent) = output.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create cache directory {}", parent.display()))?;
    }

    let temp_output = output.with_extension("part.mp3");
    let result = Command::new("ffmpeg")
        .arg("-y")
        .arg("-loglevel")
        .arg("error")
        .arg("-i")
        .arg(input)
        .arg("-vn")
        .arg("-acodec")
        .arg("libmp3lame")
        .arg("-q:a")
        .arg("2")
        .arg(&temp_output)
        .output()
        .with_context(|| format!("failed to start ffmpeg for {}", input.display()))?;

    if !result.status.success() {
        let stderr = String::from_utf8_lossy(&result.stderr);
        let _ = fs::remove_file(&temp_output);
        bail!(
            "ffmpeg could not extract audio from {}: {}",
            input.display(),
            stderr.trim()
        );
    }

    fs::rename(&temp_output, output).with_context(|| {
        format!(
            "failed to move transcoded audio into cache {}",
            output.display()
        )
    })?;

    Ok(())
}

fn download_youtube_source(cache_dir: &Path, url: &str, output: &Path) -> Result<()> {
    if let Some(parent) = output.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create cache directory {}", parent.display()))?;
    }

    let ytdlp_path = ensure_ytdlp_binary(cache_dir)?;
    let download_stem = output.with_extension("");
    let output_template = format!("{}.%(ext)s", download_stem.display());
    remove_existing_youtube_downloads(&download_stem)?;

    let result = Command::new(&ytdlp_path)
        .arg("--no-playlist")
        .arg("--no-progress")
        .arg("--no-warnings")
        .arg("--no-part")
        .arg("--force-overwrites")
        .arg("--format")
        .arg("bestaudio/best")
        .arg("--output")
        .arg(&output_template)
        .arg(url)
        .output()
        .with_context(|| {
            format!(
                "failed to start {} for YouTube download",
                ytdlp_path.display()
            )
        })?;

    if !result.status.success() {
        let stderr = String::from_utf8_lossy(&result.stderr);
        let stdout = String::from_utf8_lossy(&result.stdout);
        remove_existing_youtube_downloads(&download_stem)?;
        let detail = stderr
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .or_else(|| stdout.lines().rev().find(|line| !line.trim().is_empty()))
            .unwrap_or("yt-dlp returned an unknown error");
        bail!("failed to download YouTube media: {detail}");
    }

    let downloaded_path = resolve_youtube_download_path(&download_stem, output)?;

    if downloaded_path != output {
        if output.exists() {
            let _ = fs::remove_file(output);
        }
        fs::rename(&downloaded_path, output).with_context(|| {
            format!(
                "failed to move downloaded YouTube media into cache {}",
                output.display()
            )
        })?;
    }

    Ok(())
}

fn remove_existing_youtube_downloads(download_stem: &Path) -> Result<()> {
    let parent = download_stem
        .parent()
        .context("youtube download stem is missing a parent directory")?;
    let prefix = download_stem
        .file_name()
        .and_then(|value| value.to_str())
        .context("youtube download stem is not valid UTF-8")?;

    for entry in fs::read_dir(parent)
        .with_context(|| format!("failed to read cache directory {}", parent.display()))?
    {
        let entry =
            entry.with_context(|| format!("failed to read entry in {}", parent.display()))?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }

        let Some(name) = path.file_name().and_then(|value| value.to_str()) else {
            continue;
        };
        if name == prefix || name.starts_with(&format!("{prefix}.")) {
            let _ = fs::remove_file(path);
        }
    }

    Ok(())
}

fn resolve_youtube_download_path(download_stem: &Path, fallback_output: &Path) -> Result<PathBuf> {
    if download_stem.exists() {
        return Ok(download_stem.to_path_buf());
    }
    if fallback_output.exists() {
        return Ok(fallback_output.to_path_buf());
    }

    let parent = download_stem
        .parent()
        .context("youtube download stem is missing a parent directory")?;
    let prefix = download_stem
        .file_name()
        .and_then(|value| value.to_str())
        .context("youtube download stem is not valid UTF-8")?;

    let mut candidates = fs::read_dir(parent)
        .with_context(|| format!("failed to read cache directory {}", parent.display()))?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.is_file())
        .filter(|path| {
            path.file_name()
                .and_then(|value| value.to_str())
                .map(|name| name == prefix || name.starts_with(&format!("{prefix}.")))
                .unwrap_or(false)
        })
        .collect::<Vec<_>>();

    candidates.sort();
    candidates.into_iter().next().with_context(|| {
        format!(
            "yt-dlp reported success but no downloaded file matching {} was found",
            download_stem.display()
        )
    })
}

fn ensure_ytdlp_binary(cache_dir: &Path) -> Result<PathBuf> {
    let ytdlp_path = cache_dir.join(executable_name("yt-dlp"));
    if ytdlp_path.exists() {
        return Ok(ytdlp_path);
    }

    let runtime = tokio::runtime::Runtime::new()
        .context("failed to start tokio runtime for yt-dlp installation")?;
    let installed_path = runtime.block_on(async {
        let libraries = YtDlpLibraries::new(ytdlp_path.clone(), PathBuf::from("ffmpeg"));
        libraries
            .install_youtube()
            .await
            .map_err(|error| anyhow!("failed to install yt-dlp: {error}"))
    })?;

    Ok(installed_path)
}

fn command_available(command: &str) -> bool {
    Command::new(command).arg("-version").output().is_ok()
}

fn dependency_warning_from_message(message: &str) -> Option<DependencyWarning> {
    let lower = message.to_ascii_lowercase();

    if lower.contains("failed to start ffmpeg")
        || lower.contains("ffmpeg not found")
        || lower.contains("ffmpeg is required")
    {
        Some(DependencyWarning::missing_ffmpeg(
            "ffmpeg is required for media extraction and YouTube conversion, but it is not available right now.",
        ))
    } else if lower.contains("failed to install yt-dlp")
        || (lower.contains("failed to start") && lower.contains("yt-dlp"))
    {
        Some(DependencyWarning::missing_ytdlp(
            "yt-dlp could not be installed or started, so YouTube downloads cannot continue.",
        ))
    } else {
        None
    }
}

fn youtube_video_options() -> VideoOptions {
    VideoOptions {
        quality: VideoQuality::HighestAudio,
        filter: VideoSearchOptions::Audio,
        ..Default::default()
    }
}

fn executable_name(base: &str) -> String {
    format!("{base}{}", std::env::consts::EXE_SUFFIX)
}

fn looks_like_youtube_url(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    lower.contains("youtube.com/")
        || lower.contains("youtu.be/")
        || lower.contains("music.youtube.com/")
}

fn display_relative_path(root: &Path, path: &Path) -> String {
    if path == root {
        ".".to_string()
    } else {
        path.strip_prefix(root)
            .map(|value| value.display().to_string())
            .unwrap_or_else(|_| path.display().to_string())
    }
}

fn format_duration(duration: Duration) -> String {
    let total_seconds = duration.as_secs();
    let hours = total_seconds / 3600;
    let minutes = (total_seconds % 3600) / 60;
    let seconds = total_seconds % 60;

    if hours > 0 {
        format!("{hours:02}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes:02}:{seconds:02}")
    }
}

fn modifier_parts(modifiers: KeyModifiers) -> Vec<String> {
    let mut parts = Vec::new();

    if modifiers.contains(KeyModifiers::CONTROL) {
        parts.push(String::from("C"));
    }
    if modifiers.contains(KeyModifiers::ALT) {
        parts.push(String::from("A"));
    }
    if modifiers.contains(KeyModifiers::SHIFT) {
        parts.push(String::from("S"));
    }

    parts
}

fn format_key(key: KeyEvent) -> String {
    let mut parts = modifier_parts(key.modifiers);

    let key_name = match key.code {
        KeyCode::Backspace => String::from("Backspace"),
        KeyCode::Enter => String::from("Enter"),
        KeyCode::Left => String::from("Left"),
        KeyCode::Right => String::from("Right"),
        KeyCode::Up => String::from("Up"),
        KeyCode::Down => String::from("Down"),
        KeyCode::Home => String::from("Home"),
        KeyCode::End => String::from("End"),
        KeyCode::PageUp => String::from("PageUp"),
        KeyCode::PageDown => String::from("PageDown"),
        KeyCode::Tab => String::from("Tab"),
        KeyCode::BackTab => String::from("BackTab"),
        KeyCode::Delete => String::from("Delete"),
        KeyCode::Insert => String::from("Insert"),
        KeyCode::Esc => String::from("Esc"),
        KeyCode::Char(' ') => String::from("Space"),
        KeyCode::Char(ch) => ch.to_string(),
        other => format!("{other:?}"),
    };
    parts.push(key_name);

    parts.join("-")
}

fn format_mouse(mouse: MouseEvent) -> String {
    let mut parts = modifier_parts(mouse.modifiers);

    let action = match mouse.kind {
        MouseEventKind::Down(button) => format!("Mouse-{}", mouse_button_name(button)),
        MouseEventKind::Up(button) => format!("MouseUp-{}", mouse_button_name(button)),
        MouseEventKind::Drag(button) => format!("Drag-{}", mouse_button_name(button)),
        MouseEventKind::Moved => String::from("MouseMove"),
        MouseEventKind::ScrollDown => String::from("WheelDown"),
        MouseEventKind::ScrollUp => String::from("WheelUp"),
        MouseEventKind::ScrollLeft => String::from("WheelLeft"),
        MouseEventKind::ScrollRight => String::from("WheelRight"),
    };
    parts.push(action);

    parts.join("-")
}

fn mouse_button_name(button: MouseButton) -> &'static str {
    match button {
        MouseButton::Left => "Left",
        MouseButton::Right => "Right",
        MouseButton::Middle => "Middle",
    }
}
