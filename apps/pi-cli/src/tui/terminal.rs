//! Terminal mode ownership, alternate-screen/raw guards, panic recovery, and OSC appearance probes.

use std::io::{self, Stdout, Write as _};
use std::path::Path;
use std::time::Duration;

use crossterm::event::{
    DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEventKind, KeyModifiers,
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
#[cfg(not(unix))]
use crossterm::event::{DisableMouseCapture, EnableMouseCapture};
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

pub(in crate::tui) type TuiTerminal = Terminal<CrosstermBackend<io::BufWriter<Stdout>>>;

const TERMINAL_COLOR_QUERY_TIMEOUT: Duration = Duration::from_millis(100);
pub(in crate::tui) const MOUSE_SCROLL_LINES_PER_TICK: usize = 3;

const TERMINAL_MODE_INACTIVE: u8 = 0;
const TERMINAL_MODE_MAIN_RAW: u8 = 1;
const TERMINAL_MODE_FULLSCREEN_RAW: u8 = 2;

static ACTIVE_TERMINAL_MODE: std::sync::atomic::AtomicU8 =
    std::sync::atomic::AtomicU8::new(TERMINAL_MODE_INACTIVE);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::tui) enum PointerShape {
    #[default]
    Default,
    Pointer,
    Grab,
    Grabbing,
}

impl PointerShape {
    pub(in crate::tui) const fn osc22_name(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Pointer => "pointer",
            Self::Grab => "grab",
            Self::Grabbing => "grabbing",
        }
    }
}

pub(in crate::tui) fn write_osc22_pointer_shape(
    writer: &mut impl io::Write,
    shape: PointerShape,
    in_tmux: bool,
) -> io::Result<()> {
    let name = shape.osc22_name();
    if in_tmux {
        write!(writer, "\x1bPtmux;\x1b\x1b]22;{name}\x1b\x1b\\\x1b\\")
    } else {
        write!(writer, "\x1b]22;{name}\x1b\\")
    }
}

pub(in crate::tui) struct TerminalSession {
    terminal: TuiTerminal,
    pub(in crate::tui) fullscreen: bool,
    active: bool,
    pointer_shape: PointerShape,
    in_tmux: bool,
    progress_owner: Option<String>,
    program_status: Option<(String, String, Option<String>, Option<u8>)>,
}

impl TerminalSession {
    pub(in crate::tui) fn new(fullscreen: bool) -> io::Result<Self> {
        Ok(Self {
            terminal: setup_terminal(fullscreen)?,
            fullscreen,
            active: true,
            pointer_shape: PointerShape::Default,
            in_tmux: std::env::var_os("TMUX").is_some(),
            progress_owner: None,
            program_status: None,
        })
    }

    /// Emit OSC 22 pointer shape (`pointer` over clickable/expandable targets, `grab`/`grabbing`
    /// over the scrollbar, `default` otherwise), writing only on state transitions so pointer
    /// movement within the same region writes nothing.
    pub(in crate::tui) fn set_pointer_shape(&mut self, shape: PointerShape) -> io::Result<()> {
        if !self.active || !self.fullscreen || self.pointer_shape == shape {
            return Ok(());
        }
        self.pointer_shape = shape;
        let backend = self.terminal.backend_mut();
        write_osc22_pointer_shape(backend, shape, self.in_tmux)?;
        backend.flush()
    }

    pub(in crate::tui) fn terminal_mut(&mut self) -> &mut TuiTerminal {
        &mut self.terminal
    }

    pub(in crate::tui) fn finish(mut self) -> io::Result<()> {
        self.restore()
    }

    /// Leave the active terminal session, optionally printing a post-exit payload (e.g.
    /// `fullscreenExitOutput: "transcript"`) after restoring the main screen.
    pub(in crate::tui) fn finish_with_output(
        mut self,
        post_exit_output: Option<&str>,
    ) -> io::Result<()> {
        self.restore()?;
        if let Some(output) = post_exit_output
            && !output.is_empty()
        {
            let mut stdout = io::stdout();
            write!(stdout, "{output}")?;
            stdout.flush()?;
        }
        Ok(())
    }

    /// Switch live between fullscreen alternate-screen and main-screen (`tuiMode`).
    pub(in crate::tui) fn set_fullscreen(&mut self, fullscreen: bool) -> io::Result<()> {
        if self.fullscreen == fullscreen {
            return Ok(());
        }
        if self.active {
            self.restore()?;
        }
        self.fullscreen = fullscreen;
        self.resume()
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
        self.pointer_shape = PointerShape::Default;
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum TerminalAppearance {
    Light,
    #[default]
    Dark,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::tui) struct UiPalette {
    pub(in crate::tui) composer_background: Option<Color>,
    pub(in crate::tui) accent: Color,
    pub(in crate::tui) terminal_appearance: TerminalAppearance,
    has_background: bool,
    pub(in crate::tui) terminal_colors: super::system_theme::TerminalColors,
}

impl UiPalette {
    pub(in crate::tui) fn detect() -> Self {
        let mut colors = query_terminal_colors();
        if colors.background.is_none() {
            colors.background = background_from_colorfgbg();
        }
        Self::from_terminal_colors(colors)
    }

    pub(in crate::tui) fn from_background(background: Option<RgbColor>) -> Self {
        Self::from_terminal_colors(super::system_theme::TerminalColors {
            foreground: None,
            background,
            palette: None,
        })
    }

    pub(in crate::tui) fn from_terminal_colors(
        terminal_colors: super::system_theme::TerminalColors,
    ) -> Self {
        let appearance = terminal_colors
            .background
            .map(|bg| {
                super::system_theme::detect_terminal_appearance(bg, terminal_colors.foreground)
            })
            .unwrap_or(TerminalAppearance::Dark);
        Self {
            composer_background: terminal_colors.background.map(composer_surface_color),
            accent: Self::accent_for(appearance),
            terminal_appearance: appearance,
            has_background: terminal_colors.background.is_some(),
            terminal_colors,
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
            terminal_colors: self.terminal_colors,
        }
    }
}

/// Target reported by an OSC 10, OSC 11, or OSC 4 color response.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tui) enum OscColorTarget {
    Foreground,
    Background,
    Palette(u8),
}

/// Parse an OSC 10 (fg), OSC 11 (bg), or OSC 4 (ANSI palette) color reply.
/// Ported from `legacy/pi/packages/tui/src/terminal-colors.ts`.
pub(in crate::tui) fn parse_osc_color_response(
    data: &str,
) -> Option<(OscColorTarget, Option<RgbColor>)> {
    let body = data.strip_prefix("\x1b]")?;
    let body = body
        .strip_suffix('\x07')
        .or_else(|| body.strip_suffix("\x1b\\"))?;
    let (target, raw_val) = if let Some(rest) = body.strip_prefix("10;") {
        (OscColorTarget::Foreground, rest)
    } else if let Some(rest) = body.strip_prefix("11;") {
        (OscColorTarget::Background, rest)
    } else {
        let rest = body.strip_prefix("4;")?;
        let (idx_str, val) = rest.split_once(';')?;
        let idx = idx_str.parse::<u8>().ok()?;
        (OscColorTarget::Palette(idx), val)
    };
    Some((target, parse_osc_color_value(raw_val)))
}

fn parse_osc_hex_channel(channel: &str) -> Option<u8> {
    if channel.is_empty() || channel.len() > 4 || !channel.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let max = (16_u32.pow(channel.len() as u32)).saturating_sub(1);
    if max == 0 {
        return None;
    }
    let val = u32::from_str_radix(channel, 16).ok()?;
    Some(((f64::from(val) / f64::from(max)) * 255.0).round() as u8)
}

fn parse_osc_color_value(raw: &str) -> Option<RgbColor> {
    let value = raw.trim();
    if let Some(hex) = value.strip_prefix('#') {
        if hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            return Some(RgbColor::new(r, g, b));
        }
        if hex.len() == 12 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Some(RgbColor::new(
                parse_osc_hex_channel(&hex[0..4])?,
                parse_osc_hex_channel(&hex[4..8])?,
                parse_osc_hex_channel(&hex[8..12])?,
            ));
        }
        return None;
    }
    let rgb_str = value
        .strip_prefix("rgb:")
        .or_else(|| value.strip_prefix("RGB:"))
        .or_else(|| value.strip_prefix("rgba:"))
        .or_else(|| value.strip_prefix("RGBA:"))
        .unwrap_or(value);
    let mut parts = rgb_str.split('/');
    let r = parse_osc_hex_channel(parts.next()?)?;
    let g = parse_osc_hex_channel(parts.next()?)?;
    let b = parse_osc_hex_channel(parts.next()?)?;
    Some(RgbColor::new(r, g, b))
}

/// Parse DEC mode 2031 live OS color-scheme report (`\x1b[?997;1n` = dark, `\x1b[?997;2n` = light).
pub(in crate::tui) fn parse_color_scheme_report(data: &str) -> Option<TerminalAppearance> {
    let mut rest = data;
    let mut result = None;
    while !rest.is_empty() {
        let after = rest.strip_prefix("\x1b[?997;")?;
        if let Some(tail) = after.strip_prefix("1n") {
            result = Some(TerminalAppearance::Dark);
            rest = tail;
        } else {
            let tail = after.strip_prefix("2n")?;
            result = Some(TerminalAppearance::Light);
            rest = tail;
        }
    }
    result
}

/// Detect whether the active terminal supports OSC 8 clickable hyperlinks.
pub(in crate::tui) fn supports_osc8_hyperlinks() -> bool {
    if std::env::var("NO_HYPERLINKS").ok().as_deref() == Some("1") {
        return false;
    }
    if matches!(
        std::env::var("TERM_PROGRAM").as_deref(),
        Ok("iTerm.app"
            | "WezTerm"
            | "ghostty"
            | "kitty"
            | "vscode"
            | "WarpTerminal"
            | "Hyper"
            | "Tabby")
    ) {
        return true;
    }
    if std::env::var("KITTY_WINDOW_ID").is_ok()
        || std::env::var("GHOSTTY_RESOURCES_DIR").is_ok()
        || std::env::var("WT_SESSION").is_ok()
        || std::env::var("VTE_VERSION").is_ok()
    {
        return true;
    }
    false
}

/// Query OSC 10 (fg) and OSC 11 (bg) fenced by DA1 (`\x1b[c`), bounded by
/// `TERMINAL_COLOR_QUERY_TIMEOUT`. ANSI palette slots (OSC 4;0..15) are queried
/// non-blockingly once the interactive input stream is active.
fn query_terminal_colors() -> super::system_theme::TerminalColors {
    let mut result = super::system_theme::TerminalColors::default();
    let Ok(mut terminal) = PlatformTerminal::new() else {
        return result;
    };
    if terminal.enter_raw_mode().is_err() {
        return result;
    }
    let _ = (|| -> io::Result<()> {
        write!(terminal, "\x1b]10;?\x07\x1b]11;?\x07\x1b[c")?;
        terminal.flush()?;

        let deadline = std::time::Instant::now() + TERMINAL_COLOR_QUERY_TIMEOUT;
        while let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) {
            if remaining.is_zero() {
                break;
            }
            if !terminal.poll(|_| true, Some(remaining))? {
                break;
            }
            let event = terminal.read(|_| true)?;
            match event {
                TerminaEvent::Osc(Osc::ChangeDynamicColors(
                    DynamicColorNumber::TextForegroundColor,
                    colors,
                )) => {
                    if let Some(rgb) = colors.into_iter().find_map(|c| match c {
                        ColorOrQuery::Color(rgb) => Some(rgb),
                        ColorOrQuery::Query => None,
                    }) {
                        result.foreground = Some(rgb);
                    }
                }
                TerminaEvent::Osc(Osc::ChangeDynamicColors(
                    DynamicColorNumber::TextBackgroundColor,
                    colors,
                )) => {
                    if let Some(rgb) = colors.into_iter().find_map(|c| match c {
                        ColorOrQuery::Color(rgb) => Some(rgb),
                        ColorOrQuery::Query => None,
                    }) {
                        result.background = Some(rgb);
                    }
                }
                TerminaEvent::Csi(termina::escape::csi::Csi::Device(
                    termina::escape::csi::Device::DeviceAttributes(_),
                )) => {
                    break;
                }
                _ => {}
            }
        }
        Ok(())
    })();
    let _ = terminal.enter_cooked_mode();
    result
}

/// Emit non-blocking OSC 4;0..15 palette queries so live `InputStream` receives the
/// terminal's 16-color palette for Tier-1 adaptive `system` theme synthesis.
pub(in crate::tui) fn emit_palette_query(writer: &mut impl io::Write) -> io::Result<()> {
    let mut query = String::with_capacity(16 * 10);
    for idx in 0..16 {
        use std::fmt::Write as _;
        let _ = write!(query, "\x1b]4;{idx};?\x07");
    }
    writer.write_all(query.as_bytes())?;
    writer.flush()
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
    super::system_theme::detect_terminal_appearance(background, None)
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
        write!(stdout, "\x1b[>4;2m\x1b[?2031h")?;
    }
    stdout.flush()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::BufWriter::with_capacity(
        64 * 1024,
        stdout,
    )))?;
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
            "\x1b]22;default\x1b\\\x1b]9;4;0;0\x07\x1b]7501;state=clear\x1b\\\x1b[>4;0m\x1b[?2031l"
        ),
    );
    if std::env::var_os("TMUX").is_some() {
        record_terminal_cleanup_error(
            &mut first_error,
            write_osc22_pointer_shape(writer, PointerShape::Default, true),
        );
    }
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

/// Whether the real terminal hardware cursor should be shown when `settings.showHardwareCursor`
/// is unset.
///
/// Deliberate `pi-rs` divergence from `legacy/pi` (which defaulted to `false` with an SGR 7 fake
/// block cursor): showing the native terminal hardware cursor by default avoids terminals with
/// `window-padding-color = extend` (e.g. Ghostty) bleeding a column-0 reverse-video cell into the
/// left window margin, while still respecting explicit `settings.showHardwareCursor = false` or
/// `PI_HARDWARE_CURSOR=0`.
pub(in crate::tui) fn hardware_cursor_enabled() -> bool {
    !matches!(
        std::env::var("PI_HARDWARE_CURSOR").ok().as_deref(),
        Some("0" | "false" | "FALSE" | "no" | "NO")
    )
}

pub(in crate::tui) fn sync_ime_cursor<B: ratatui::backend::Backend>(
    terminal: &mut Terminal<B>,
    cursor: Option<ratatui::layout::Position>,
    show_hardware_cursor: bool,
) -> Result<(), B::Error> {
    match cursor {
        Some(position) => {
            terminal.set_cursor_position(position)?;
            if show_hardware_cursor {
                terminal.show_cursor()?;
            } else {
                terminal.hide_cursor()?;
            }
        }
        None => {
            terminal.hide_cursor()?;
        }
    }
    terminal.backend_mut().flush()
}

const DISABLE_AUTOWRAP: &str = "\x1b[?7l";
const ENABLE_AUTOWRAP: &str = "\x1b[?7h";

#[cfg(unix)]
const ENABLE_ALL_MOTION_SGR_MOUSE: &str = "\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1006h";
#[cfg(unix)]
const ENABLE_BUTTON_MOTION_SGR_MOUSE: &str = "\x1b[?1000h\x1b[?1002h\x1b[?1006h";
#[cfg(unix)]
const DISABLE_SGR_MOUSE: &str = "\x1b[?1006l\x1b[?1003l\x1b[?1002l\x1b[?1000l";

#[cfg(unix)]
fn running_in_multiplexer() -> bool {
    if std::env::var_os("TMUX").is_some()
        || std::env::var_os("ZELLIJ").is_some()
        || std::env::var_os("STY").is_some()
    {
        return true;
    }
    std::env::var("TERM")
        .ok()
        .map(|term| term.to_ascii_lowercase())
        .is_some_and(|term| term.starts_with("tmux") || term.starts_with("screen"))
}

pub(in crate::tui) fn write_disable_autowrap(writer: &mut impl io::Write) -> io::Result<()> {
    writer.write_all(DISABLE_AUTOWRAP.as_bytes())
}

fn enable_fullscreen_mouse(writer: &mut impl io::Write) -> io::Result<()> {
    #[cfg(unix)]
    {
        // Match legacy/pi (`tui-alt-screen.ts`): emit SGR-only mouse tracking without legacy
        // URXVT (?1015h), and avoid all-motion (?1003h) spam inside terminal multiplexers.
        let seq = if running_in_multiplexer() {
            ENABLE_BUTTON_MOTION_SGR_MOUSE
        } else {
            ENABLE_ALL_MOTION_SGR_MOUSE
        };
        writer.write_all(seq.as_bytes())
    }
    #[cfg(not(unix))]
    {
        execute!(writer, EnableMouseCapture)
    }
}

fn disable_fullscreen_mouse(writer: &mut impl io::Write) -> io::Result<()> {
    #[cfg(unix)]
    {
        writer.write_all(DISABLE_SGR_MOUSE.as_bytes())
    }
    #[cfg(not(unix))]
    {
        execute!(writer, DisableMouseCapture)
    }
}

pub(in crate::tui) fn enter_fullscreen(writer: &mut impl io::Write) -> io::Result<()> {
    execute!(
        writer,
        EnterAlternateScreen,
        EnableBracketedPaste,
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
    )?;
    enable_fullscreen_mouse(writer)?;
    write!(writer, "{DISABLE_AUTOWRAP}\x1b[>4;2m\x1b[?2031h")?;
    writer.flush()
}

pub(in crate::tui) fn leave_fullscreen(writer: &mut impl io::Write) -> io::Result<()> {
    let _ = write!(writer, "\x1b[>4;0m\x1b[?2031l{ENABLE_AUTOWRAP}");
    let _ = disable_fullscreen_mouse(writer);
    execute!(
        writer,
        PopKeyboardEnhancementFlags,
        DisableBracketedPaste,
        LeaveAlternateScreen
    )
}
