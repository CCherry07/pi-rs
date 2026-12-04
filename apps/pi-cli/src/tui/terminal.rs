//! Terminal mode ownership, alternate-screen/raw guards, panic recovery, and OSC appearance probes.

use std::io::{self, Stdout, Write as _};
use std::path::Path;
use std::time::Duration;

use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event,
    KeyCode, KeyEventKind, KeyModifiers, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use pi_coding::ProjectTrustOption;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::style::Color;
use termina::escape::osc::{ColorOrQuery, DynamicColorNumber, Osc};
pub(in crate::tui) use termina::style::RgbColor;
use termina::{Event as TerminaEvent, PlatformTerminal, Terminal as _};

use super::extensions;
use super::input::InputStream as EventStream;
use super::view::draw_project_trust_prompt;

pub(in crate::tui) type TuiTerminal = Terminal<CrosstermBackend<Stdout>>;

const TERMINAL_COLOR_QUERY_TIMEOUT: Duration = Duration::from_millis(80);
pub(in crate::tui) const MOUSE_SCROLL_LINES_PER_TICK: usize = 3;

const TERMINAL_MODE_INACTIVE: u8 = 0;
const TERMINAL_MODE_MAIN_RAW: u8 = 1;
const TERMINAL_MODE_FULLSCREEN_RAW: u8 = 2;

static ACTIVE_TERMINAL_MODE: std::sync::atomic::AtomicU8 =
    std::sync::atomic::AtomicU8::new(TERMINAL_MODE_INACTIVE);

pub(in crate::tui) struct TerminalSession {
    terminal: TuiTerminal,
    pub(in crate::tui) fullscreen: bool,
    active: bool,
    progress_owner: Option<String>,
    program_status: Option<(String, String, Option<String>, Option<u8>)>,
}

impl TerminalSession {
    pub(in crate::tui) fn new(fullscreen: bool) -> io::Result<Self> {
        Ok(Self {
            terminal: setup_terminal(fullscreen)?,
            fullscreen,
            active: true,
            progress_owner: None,
            program_status: None,
        })
    }

    pub(in crate::tui) fn terminal_mut(&mut self) -> &mut TuiTerminal {
        &mut self.terminal
    }

    pub(in crate::tui) fn finish(mut self) -> io::Result<()> {
        self.restore()
    }

    pub(in crate::tui) fn set_progress(&mut self, owner: &str, active: bool) -> Result<(), String> {
        extensions::host::set_progress(active)?;
        self.progress_owner = active.then(|| owner.to_owned());
        Ok(())
    }

    pub(in crate::tui) fn set_program_status(
        &mut self,
        owner: &str,
        state: String,
        text: Option<String>,
        progress: Option<u8>,
    ) -> Result<(), String> {
        extensions::host::set_program_status(&state, text.as_deref(), progress)?;
        self.program_status =
            (state != "clear").then_some((owner.to_owned(), state, text, progress));
        Ok(())
    }

    pub(in crate::tui) fn clear_owner(&mut self, owner: &str) -> Result<(), String> {
        if self.progress_owner.as_deref() == Some(owner) {
            self.set_progress(owner, false)?;
        }
        if self
            .program_status
            .as_ref()
            .is_some_and(|(current, ..)| current == owner)
        {
            self.set_program_status(owner, "clear".into(), None, None)?;
        }
        Ok(())
    }

    pub(in crate::tui) fn restore(&mut self) -> io::Result<()> {
        if !self.active {
            return Ok(());
        }
        self.active = false;
        restore_terminal(&mut self.terminal, self.fullscreen)
    }

    pub(in crate::tui) fn resume(&mut self) -> io::Result<()> {
        if self.active {
            return Ok(());
        }
        self.terminal = setup_terminal(self.fullscreen)?;
        self.active = true;
        extensions::host::set_progress(self.progress_owner.is_some()).map_err(io::Error::other)?;
        if let Some((_, state, text, progress)) = &self.program_status {
            extensions::host::set_program_status(state, text.as_deref(), *progress)
                .map_err(io::Error::other)?;
        }
        Ok(())
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tui) enum ScrollDirection {
    Up,
    Down,
}

#[derive(Debug)]
pub(in crate::tui) struct ScrollInputNormalizer {
    events_per_tick: usize,
    carried_lines: usize,
    direction: Option<ScrollDirection>,
}

impl ScrollInputNormalizer {
    pub(in crate::tui) fn for_terminal() -> Self {
        let events_per_tick = match std::env::var("TERM_PROGRAM").as_deref() {
            Ok("WarpTerminal") => 9,
            Ok("WezTerm" | "iTerm.app" | "vscode") => 1,
            Ok("Apple_Terminal" | "ghostty" | "kitty") => 3,
            _ => 3,
        };
        Self::with_events_per_tick(events_per_tick)
    }

    pub(in crate::tui) fn with_events_per_tick(events_per_tick: usize) -> Self {
        Self {
            events_per_tick: events_per_tick.max(1),
            carried_lines: 0,
            direction: None,
        }
    }

    pub(in crate::tui) fn lines(&mut self, direction: ScrollDirection) -> usize {
        if self.direction != Some(direction) {
            self.carried_lines = 0;
            self.direction = Some(direction);
        }
        self.carried_lines = self
            .carried_lines
            .saturating_add(MOUSE_SCROLL_LINES_PER_TICK);
        let lines = self.carried_lines / self.events_per_tick;
        self.carried_lines %= self.events_per_tick;
        lines
    }
}

pub(crate) async fn select_project_trust(
    fullscreen: bool,
    cwd: &Path,
    options: &[ProjectTrustOption],
) -> Result<Option<usize>, String> {
    let mut terminal = TerminalSession::new(fullscreen).map_err(|error| error.to_string())?;
    let result = select_project_trust_loop(terminal.terminal_mut(), cwd, options).await;
    let restored = terminal.finish().map_err(|error| error.to_string());
    match (result, restored) {
        (Err(error), _) | (_, Err(error)) => Err(error),
        (Ok(selected), Ok(())) => Ok(selected),
    }
}

async fn select_project_trust_loop(
    terminal: &mut TuiTerminal,
    cwd: &Path,
    options: &[ProjectTrustOption],
) -> Result<Option<usize>, String> {
    let mut selected = 0usize;
    let mut events = EventStream::new();
    loop {
        terminal
            .draw(|frame| draw_project_trust_prompt(frame, cwd, options, selected))
            .map_err(|error| error.to_string())?;
        match events.next_native().await {
            Some(Ok(Event::Key(key))) if key.kind == KeyEventKind::Press => match key.code {
                KeyCode::Up => {
                    selected = selected
                        .checked_sub(1)
                        .unwrap_or_else(|| options.len().saturating_sub(1));
                }
                KeyCode::Down => {
                    selected = if selected + 1 >= options.len() {
                        0
                    } else {
                        selected + 1
                    };
                }
                KeyCode::Enter => return Ok(Some(selected)),
                KeyCode::Esc => return Ok(None),
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    return Ok(None);
                }
                _ => {}
            },
            Some(Ok(_)) => {}
            Some(Err(error)) => return Err(error.to_string()),
            None => return Ok(None),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TerminalAppearance {
    Light,
    Dark,
}

pub(in crate::tui) fn code_block_background(appearance: TerminalAppearance) -> Color {
    markdown_theme(appearance).code_background()
}

pub(in crate::tui) fn markdown_theme(
    appearance: TerminalAppearance,
) -> crate::markdown::MarkdownTheme {
    let appearance = match appearance {
        TerminalAppearance::Light => crate::markdown::Appearance::Light,
        TerminalAppearance::Dark => crate::markdown::Appearance::Dark,
    };
    crate::markdown::MarkdownTheme::new(appearance)
}

pub(in crate::tui) fn markdown_theme_for(
    appearance: crate::markdown::Appearance,
) -> crate::markdown::MarkdownTheme {
    crate::markdown::MarkdownTheme::new(appearance)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::tui) struct UiPalette {
    pub(in crate::tui) composer_background: Option<Color>,
    pub(in crate::tui) accent: Color,
    pub(in crate::tui) terminal_appearance: TerminalAppearance,
    has_background: bool,
}

impl UiPalette {
    pub(in crate::tui) fn detect() -> Self {
        let background = query_terminal_background().or_else(background_from_colorfgbg);
        Self::from_background(background)
    }

    pub(in crate::tui) fn from_background(background: Option<RgbColor>) -> Self {
        let appearance = background
            .map(terminal_appearance)
            .unwrap_or(TerminalAppearance::Dark);
        Self {
            composer_background: background.map(composer_surface_color),
            accent: Self::accent_for(appearance),
            terminal_appearance: appearance,
            has_background: background.is_some(),
        }
    }

    pub(in crate::tui) const fn has_background(self) -> bool {
        self.has_background
    }

    pub(in crate::tui) const fn accent_for(appearance: TerminalAppearance) -> Color {
        match appearance {
            TerminalAppearance::Light => Color::Rgb(0, 95, 135),
            TerminalAppearance::Dark => Color::Cyan,
        }
    }

    pub(in crate::tui) fn with_effective_appearance(
        self,
        appearance: TerminalAppearance,
        explicit_theme: bool,
    ) -> Self {
        if !explicit_theme {
            return self;
        }
        Self {
            composer_background: (self.terminal_appearance == appearance)
                .then_some(self.composer_background)
                .flatten(),
            accent: Self::accent_for(appearance),
            terminal_appearance: appearance,
            has_background: true,
        }
    }
}

pub(in crate::tui) fn selection_background(appearance: TerminalAppearance) -> Color {
    match appearance {
        TerminalAppearance::Light => Color::Rgb(161, 204, 251),
        TerminalAppearance::Dark => Color::Rgb(10, 78, 152),
    }
}

fn query_terminal_background() -> Option<RgbColor> {
    let mut terminal = PlatformTerminal::new().ok()?;
    terminal.enter_raw_mode().ok()?;
    let result = (|| -> io::Result<Option<RgbColor>> {
        let query = Osc::ChangeDynamicColors(
            DynamicColorNumber::TextBackgroundColor,
            vec![ColorOrQuery::Query],
        );
        write!(terminal, "{query}")?;
        terminal.flush()?;
        if !terminal.poll(
            is_background_color_response,
            Some(TERMINAL_COLOR_QUERY_TIMEOUT),
        )? {
            return Ok(None);
        }
        Ok(background_from_terminal_event(
            terminal.read(is_background_color_response)?,
        ))
    })();
    let _ = terminal.enter_cooked_mode();
    result.ok().flatten()
}

fn is_background_color_response(event: &TerminaEvent) -> bool {
    matches!(
        event,
        TerminaEvent::Osc(Osc::ChangeDynamicColors(
            DynamicColorNumber::TextBackgroundColor,
            colors,
        )) if colors.iter().any(|color| matches!(color, ColorOrQuery::Color(_)))
    )
}

fn background_from_terminal_event(event: TerminaEvent) -> Option<RgbColor> {
    let TerminaEvent::Osc(Osc::ChangeDynamicColors(
        DynamicColorNumber::TextBackgroundColor,
        colors,
    )) = event
    else {
        return None;
    };
    colors.into_iter().find_map(|color| match color {
        ColorOrQuery::Color(color) => Some(color),
        ColorOrQuery::Query => None,
    })
}

pub(in crate::tui) fn background_from_colorfgbg() -> Option<RgbColor> {
    let value = std::env::var("COLORFGBG").ok()?;
    colorfgbg_background(&value)
}

pub(in crate::tui) fn colorfgbg_background(value: &str) -> Option<RgbColor> {
    let index = value.rsplit(';').next()?.trim().parse::<u8>().ok()?;
    const ANSI: [RgbColor; 16] = [
        RgbColor::new(0, 0, 0),
        RgbColor::new(128, 0, 0),
        RgbColor::new(0, 128, 0),
        RgbColor::new(128, 128, 0),
        RgbColor::new(0, 0, 128),
        RgbColor::new(128, 0, 128),
        RgbColor::new(0, 128, 128),
        RgbColor::new(192, 192, 192),
        RgbColor::new(128, 128, 128),
        RgbColor::new(255, 0, 0),
        RgbColor::new(0, 255, 0),
        RgbColor::new(255, 255, 0),
        RgbColor::new(0, 0, 255),
        RgbColor::new(255, 0, 255),
        RgbColor::new(0, 255, 255),
        RgbColor::new(255, 255, 255),
    ];
    ANSI.get(usize::from(index)).copied()
}

pub(in crate::tui) fn composer_surface_color(background: RgbColor) -> Color {
    let (target, amount) = if terminal_appearance(background) == TerminalAppearance::Light {
        (0, 4)
    } else {
        (255, 12)
    };
    Color::Rgb(
        blend_channel(background.red, target, amount),
        blend_channel(background.green, target, amount),
        blend_channel(background.blue, target, amount),
    )
}

pub(in crate::tui) fn terminal_appearance(background: RgbColor) -> TerminalAppearance {
    let luminance = u32::from(background.red) * 299
        + u32::from(background.green) * 587
        + u32::from(background.blue) * 114;
    if luminance >= 128_000 {
        TerminalAppearance::Light
    } else {
        TerminalAppearance::Dark
    }
}

fn blend_channel(value: u8, target: u8, percent: u16) -> u8 {
    let value = i32::from(value);
    let target = i32::from(target);
    let blended = value + (target - value) * i32::from(percent) / 100;
    u8::try_from(blended).unwrap_or(target as u8)
}

pub(crate) fn install_terminal_panic_hook_once() {
    static INSTALL: std::sync::Once = std::sync::Once::new();
    INSTALL.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |panic_info| {
            if let Some(fullscreen) = take_active_terminal_fullscreen() {
                let mut stdout = io::stdout();
                let _ = restore_terminal_writer(&mut stdout, fullscreen, disable_raw_mode);
            }
            previous(panic_info);
        }));
    });
}

pub(crate) fn mark_raw_terminal_active(fullscreen: bool) {
    let mode = if fullscreen {
        TERMINAL_MODE_FULLSCREEN_RAW
    } else {
        TERMINAL_MODE_MAIN_RAW
    };
    ACTIVE_TERMINAL_MODE.store(mode, std::sync::atomic::Ordering::Release);
}

pub(crate) fn take_active_terminal_fullscreen() -> Option<bool> {
    match ACTIVE_TERMINAL_MODE.swap(TERMINAL_MODE_INACTIVE, std::sync::atomic::Ordering::AcqRel) {
        TERMINAL_MODE_INACTIVE => None,
        TERMINAL_MODE_MAIN_RAW => Some(false),
        TERMINAL_MODE_FULLSCREEN_RAW => Some(true),
        _ => None,
    }
}

struct TerminalInitializationGuard {
    fullscreen: bool,
    active: bool,
}

impl Drop for TerminalInitializationGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let _ = take_active_terminal_fullscreen();
        let mut stdout = io::stdout();
        if self.fullscreen {
            let _ = leave_fullscreen(&mut stdout);
        }
        let _ = execute!(stdout, crossterm::cursor::Show);
        let _ = disable_raw_mode();
    }
}

pub(in crate::tui) fn setup_terminal(fullscreen: bool) -> io::Result<TuiTerminal> {
    install_terminal_panic_hook_once();
    enable_raw_mode()?;
    mark_raw_terminal_active(fullscreen);
    let mut restore_guard = TerminalInitializationGuard {
        fullscreen,
        active: true,
    };
    let mut stdout = io::stdout();
    if fullscreen {
        enter_fullscreen(&mut stdout)?;
    } else {
        write!(stdout, "\x1b[>4;2m")?;
    }
    let mut terminal = Terminal::new(CrosstermBackend::new(stdout))?;
    terminal.clear()?;
    restore_guard.active = false;
    Ok(terminal)
}

pub(in crate::tui) fn restore_terminal(
    terminal: &mut TuiTerminal,
    fullscreen: bool,
) -> io::Result<()> {
    if take_active_terminal_fullscreen().is_none() {
        return Ok(());
    }
    restore_terminal_writer(terminal.backend_mut(), fullscreen, disable_raw_mode)
}

pub(in crate::tui) fn restore_terminal_writer(
    writer: &mut impl io::Write,
    fullscreen: bool,
    disable_raw: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let mut first_error = None;
    record_terminal_cleanup_error(
        &mut first_error,
        write!(
            writer,
            "\x1b]9;4;0;0\x07\x1b]7501;state=clear\x1b\\\x1b[>4;0m"
        ),
    );
    if fullscreen {
        record_terminal_cleanup_error(&mut first_error, leave_fullscreen(writer));
    } else if let Err(error) = write!(writer, "\r\n") {
        first_error.get_or_insert(error);
    }
    record_terminal_cleanup_error(&mut first_error, disable_raw());
    record_terminal_cleanup_error(&mut first_error, execute!(writer, crossterm::cursor::Show));
    record_terminal_cleanup_error(&mut first_error, writer.flush());
    first_error.map_or(Ok(()), Err)
}

fn record_terminal_cleanup_error(first_error: &mut Option<io::Error>, result: io::Result<()>) {
    if let Err(error) = result {
        first_error.get_or_insert(error);
    }
}

pub(in crate::tui) fn enter_fullscreen(writer: &mut impl io::Write) -> io::Result<()> {
    execute!(
        writer,
        EnterAlternateScreen,
        EnableMouseCapture,
        EnableBracketedPaste,
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
    )?;
    write!(writer, "\x1b[>4;2m")
}

pub(in crate::tui) fn leave_fullscreen(writer: &mut impl io::Write) -> io::Result<()> {
    let _ = write!(writer, "\x1b[>4;0m");
    execute!(
        writer,
        PopKeyboardEnhancementFlags,
        DisableBracketedPaste,
        DisableMouseCapture,
        LeaveAlternateScreen
    )
}
