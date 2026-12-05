//! Adaptive `system` theme generator derived from the terminal's own colors.
//!
//! Ported 1:1 from `legacy/pi/packages/coding-agent/src/modes/interactive/theme/system-theme.ts`.
//!
//! Generates the 56 semantic tokens in one of three tiers depending on what the terminal reports:
//! - Tier 1 (background + 16-color palette): hues/saturation anchored to ANSI palette slots,
//!   lightness solved from OKLab contrast curves + WCAG >= 4.5:1 body-text guarantee.
//! - Tier 2 (background only): built-in color families + OKLab contrast curves + WCAG guarantee.
//! - Tier 3 (no background): ANSI palette indices + SGR 2 `DIM` neutrals + no panel fills.

use ratatui::style::Color;

use super::terminal::{RgbColor, TerminalAppearance};
use super::theme::{
    BgToken, FgToken, SYSTEM_THEME_NAME, Theme, okhsl_to_rgb, oklab_to_okhsl_lightness,
    oklch_to_rgb, rgb_to_okhsl, rgb_to_oklab, rgb_to_oklch,
};

/// Colors reported by the terminal via OSC 10 (fg), OSC 11 (bg), and OSC 4 (ANSI 0-15).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct TerminalColors {
    pub(crate) foreground: Option<RgbColor>,
    pub(crate) background: Option<RgbColor>,
    pub(crate) palette: Option<[RgbColor; 16]>,
}

/// Inputs to the adaptive `system` theme generator.
#[derive(Clone, Debug, Default)]
pub(crate) struct SystemThemeInput {
    pub(crate) foreground: Option<RgbColor>,
    pub(crate) background: Option<RgbColor>,
    pub(crate) palette: Option<[RgbColor; 16]>,
    /// Saturation multiplier in `0.0..=1.0` (`0.0` produces grayscale while waiting for probe).
    pub(crate) saturation: f64,
    /// Fallback appearance when the terminal did not report its background.
    pub(crate) appearance_hint: TerminalAppearance,
}

impl SystemThemeInput {
    pub(crate) fn from_terminal_colors(
        colors: &TerminalColors,
        appearance_hint: TerminalAppearance,
    ) -> Self {
        Self {
            foreground: colors.foreground,
            background: colors.background,
            palette: colors.palette,
            saturation: 1.0,
            appearance_hint,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum AnyToken {
    Fg(FgToken),
    Bg(BgToken),
}

impl AnyToken {
    const COUNT: usize = FgToken::ALL.len() + BgToken::ALL.len();

    const fn index(self) -> usize {
        match self {
            Self::Fg(token) => token as usize,
            Self::Bg(token) => FgToken::ALL.len() + (token as usize),
        }
    }

    const fn is_panel(self) -> bool {
        matches!(self, Self::Bg(_))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Surface {
    Background,
    Token(AnyToken),
}

#[derive(Clone, Copy)]
struct Family {
    hue: f64,
    sat_min: f64,
    sat_max: f64,
    slot: usize,
}

#[derive(Clone, Copy)]
enum FamilyName {
    Neutral,
    Blue,
    Green,
    Red,
    Yellow,
    Orange,
    Violet,
    Calamine,
    ThinkingSlate,
    ThinkingBlue,
    ThinkingPeriwinkle,
    ThinkingViolet,
    ThinkingMagenta,
    ThinkingRed,
}

impl FamilyName {
    const fn spec(self) -> Family {
        match self {
            Self::Neutral => Family {
                hue: 231.49,
                sat_min: 0.02,
                sat_max: 0.08,
                slot: 8,
            },
            Self::Blue => Family {
                hue: 231.49,
                sat_min: 0.1,
                sat_max: 0.68,
                slot: 4,
            },
            Self::Green => Family {
                hue: 158.68,
                sat_min: 0.1,
                sat_max: 0.76,
                slot: 2,
            },
            Self::Red => Family {
                hue: 20.0,
                sat_min: 0.1,
                sat_max: 0.92,
                slot: 1,
            },
            Self::Yellow => Family {
                hue: 82.36,
                sat_min: 0.5,
                sat_max: 1.0,
                slot: 3,
            },
            Self::Orange => Family {
                hue: 52.0,
                sat_min: 0.12,
                sat_max: 0.85,
                slot: 3,
            },
            Self::Violet => Family {
                hue: 295.0,
                sat_min: 0.2,
                sat_max: 0.6,
                slot: 5,
            },
            Self::Calamine => Family {
                hue: 202.43,
                sat_min: 0.1,
                sat_max: 0.74,
                slot: 6,
            },
            Self::ThinkingSlate => Family {
                hue: 231.49,
                sat_min: 0.08,
                sat_max: 0.2,
                slot: 4,
            },
            Self::ThinkingBlue => Family {
                hue: 231.49,
                sat_min: 0.2,
                sat_max: 0.45,
                slot: 4,
            },
            Self::ThinkingPeriwinkle => Family {
                hue: 263.25,
                sat_min: 0.3,
                sat_max: 0.6,
                slot: 6,
            },
            Self::ThinkingViolet => Family {
                hue: 295.0,
                sat_min: 0.4,
                sat_max: 0.75,
                slot: 5,
            },
            Self::ThinkingMagenta => Family {
                hue: 337.5,
                sat_min: 0.5,
                sat_max: 0.85,
                slot: 13,
            },
            Self::ThinkingRed => Family {
                hue: 20.0,
                sat_min: 0.95,
                sat_max: 1.0,
                slot: 1,
            },
        }
    }
}

const fn token_family(token: AnyToken) -> FamilyName {
    match token {
        AnyToken::Bg(BgToken::SelectedBg | BgToken::UserMessageBg) => FamilyName::Blue,
        AnyToken::Bg(BgToken::SearchMatchBg) => FamilyName::Orange,
        AnyToken::Bg(BgToken::CustomMessageBg) => FamilyName::Violet,
        AnyToken::Bg(BgToken::ToolPendingBg) => FamilyName::Neutral,
        AnyToken::Bg(BgToken::ToolSuccessBg) => FamilyName::Green,
        AnyToken::Bg(BgToken::ToolErrorBg) => FamilyName::Red,
        AnyToken::Fg(fg) => match fg {
            FgToken::Text
            | FgToken::UserMessageText
            | FgToken::CustomMessageText
            | FgToken::ToolTitle
            | FgToken::SyntaxOperator
            | FgToken::SyntaxPunctuation
            | FgToken::Muted
            | FgToken::Dim
            | FgToken::ThinkingText
            | FgToken::ToolOutput
            | FgToken::MdLinkUrl
            | FgToken::MdQuote
            | FgToken::MdQuoteBorder
            | FgToken::MdHr
            | FgToken::MdCodeBlockBorder
            | FgToken::ToolDiffContext
            | FgToken::SyntaxComment
            | FgToken::ScrollbarTrack
            | FgToken::ScrollbarThumb
            | FgToken::SearchMatchText
            | FgToken::BorderMuted
            | FgToken::ThinkingOff => FamilyName::Neutral,
            FgToken::Accent
            | FgToken::BorderAccent
            | FgToken::CustomMessageLabel
            | FgToken::MdCode
            | FgToken::MdListBullet
            | FgToken::SyntaxType => FamilyName::Violet,
            FgToken::Border | FgToken::MdLink | FgToken::SyntaxKeyword => FamilyName::Blue,
            FgToken::SyntaxVariable => FamilyName::Calamine,
            FgToken::Success
            | FgToken::MdCodeBlock
            | FgToken::ToolDiffAdded
            | FgToken::BashMode
            | FgToken::SyntaxNumber => FamilyName::Green,
            FgToken::Error | FgToken::ToolDiffRemoved => FamilyName::Red,
            FgToken::Warning | FgToken::MdHeading | FgToken::SyntaxFunction => FamilyName::Yellow,
            FgToken::SyntaxString => FamilyName::Orange,
            FgToken::ThinkingMinimal => FamilyName::ThinkingSlate,
            FgToken::ThinkingLow => FamilyName::ThinkingBlue,
            FgToken::ThinkingMedium => FamilyName::ThinkingPeriwinkle,
            FgToken::ThinkingHigh => FamilyName::ThinkingViolet,
            FgToken::ThinkingXhigh => FamilyName::ThinkingMagenta,
            FgToken::ThinkingMax => FamilyName::ThinkingRed,
        },
    }
}

const fn token_slot_override(token: AnyToken) -> Option<usize> {
    match token {
        AnyToken::Fg(FgToken::SyntaxString) => Some(2),
        AnyToken::Fg(FgToken::SyntaxNumber) => Some(5),
        AnyToken::Bg(BgToken::SearchMatchBg) => Some(3),
        _ => None,
    }
}

#[derive(Clone, Copy)]
struct Curve {
    coefficients: [f64; 6],
    reachable: (f64, f64),
}

#[derive(Clone, Copy)]
enum Level {
    Panel,
    Track,
    Thinking0,
    Thinking1,
    Thinking2,
    Thinking3,
    Thinking4,
    Thinking5,
    Thinking6,
    Subtle,
    Thumb,
    Readable,
    Emphasis,
    TextOnPanel,
    Text,
}

impl Level {
    const fn curve(self, appearance: TerminalAppearance) -> Curve {
        match (self, appearance) {
            (Self::Panel, TerminalAppearance::Dark) => Curve {
                coefficients: [0.29131, -0.39746, 2.33185, -0.85524, -1.2076, 0.86276],
                reachable: (0.0, 0.979),
            },
            (Self::Panel, TerminalAppearance::Light) => Curve {
                coefficients: [-3.74073, 27.94549, -78.44258, 112.6798, -79.60015, 22.11277],
                reachable: (0.348, 1.0),
            },
            (Self::Track, TerminalAppearance::Dark) => Curve {
                coefficients: [0.39028, -0.23015, 0.83573, 2.43829, -4.38292, 2.01582],
                reachable: (0.0, 0.946),
            },
            (Self::Track, TerminalAppearance::Light) => Curve {
                coefficients: [
                    -5.24921, 38.37322, -107.28833, 152.10005, -106.17127, 29.18061,
                ],
                reachable: (0.368, 1.0),
            },
            (Self::Thinking0, TerminalAppearance::Dark) => Curve {
                coefficients: [0.52988, -0.05809, -0.30924, 4.63567, -6.52933, 2.89108],
                reachable: (0.0, 0.873),
            },
            (Self::Thinking0, TerminalAppearance::Light) => Curve {
                coefficients: [
                    -28.27749, 182.85284, -469.62416, 603.15916, -384.59976, 97.35147,
                ],
                reachable: (0.51, 1.0),
            },
            (Self::Thinking1, TerminalAppearance::Dark) => Curve {
                coefficients: [0.55278, -0.03667, -0.45659, 4.95347, -6.90265, 3.0706],
                reachable: (0.0, 0.858),
            },
            (Self::Thinking1, TerminalAppearance::Light) => Curve {
                coefficients: [
                    -37.10484, 235.86282, -596.62344, 754.3633, -474.00763, 118.3551,
                ],
                reachable: (0.535, 1.0),
            },
            (Self::Thinking2, TerminalAppearance::Dark) => Curve {
                coefficients: [0.57486, -0.01765, -0.58987, 5.25227, -7.27175, 3.25532],
                reachable: (0.0, 0.842),
            },
            (Self::Thinking2, TerminalAppearance::Light) => Curve {
                coefficients: [
                    -59.89653, 377.05024, -945.07843, 1182.03145, -734.96375, 181.68658,
                ],
                reachable: (0.556, 1.0),
            },
            (Self::Thinking3, TerminalAppearance::Dark) => Curve {
                coefficients: [0.59621, -0.00062, -0.71148, 5.53588, -7.6392, 3.44606],
                reachable: (0.0, 0.827),
            },
            (Self::Thinking3, TerminalAppearance::Light) => Curve {
                coefficients: [
                    -72.07122,
                    445.84082,
                    -1099.57352,
                    1353.88793,
                    -829.53392,
                    202.26164,
                ],
                reachable: (0.58, 1.0),
            },
            (Self::Thinking4, TerminalAppearance::Dark) => Curve {
                coefficients: [0.61691, 0.01462, -0.82288, 5.80651, -8.00641, 3.64333],
                reachable: (0.0, 0.811),
            },
            (Self::Thinking4, TerminalAppearance::Light) => Curve {
                coefficients: [
                    -110.14338,
                    674.21488,
                    -1645.75941,
                    2004.32367,
                    -1215.15899,
                    293.3183,
                ],
                reachable: (0.6, 1.0),
            },
            (Self::Thinking5, TerminalAppearance::Dark) => Curve {
                coefficients: [0.63702, 0.02826, -0.92498, 6.06465, -8.37246, 3.84651],
                reachable: (0.0, 0.795),
            },
            (Self::Thinking5, TerminalAppearance::Light) => Curve {
                coefficients: [
                    -175.47701,
                    1063.54495,
                    -2570.70594,
                    3098.80776,
                    -1860.15527,
                    444.76392,
                ],
                reachable: (0.62, 1.0),
            },
            (Self::Thinking6, TerminalAppearance::Dark) => Curve {
                coefficients: [0.65658, 0.04044, -1.01835, 6.30989, -8.73529, 4.05439],
                reachable: (0.0, 0.779),
            },
            (Self::Thinking6, TerminalAppearance::Light) => Curve {
                coefficients: [
                    -183.81712,
                    1094.70055,
                    -2602.68539,
                    3088.71276,
                    -1826.91131,
                    430.75931,
                ],
                reachable: (0.643, 1.0),
            },
            (Self::Subtle, TerminalAppearance::Dark) => Curve {
                coefficients: [0.56762, -0.02475, -0.5383, 5.12628, -7.10931, 3.17324],
                reachable: (0.0, 0.848),
            },
            (Self::Subtle, TerminalAppearance::Light) => Curve {
                coefficients: [
                    -232.85459,
                    1376.54473,
                    -3249.11801,
                    3827.91186,
                    -2248.29472,
                    526.55751,
                ],
                reachable: (0.657, 1.0),
            },
            (Self::Thumb, TerminalAppearance::Dark) => Curve {
                coefficients: [0.60323, 0.00278, -0.73328, 5.57157, -7.68067, 3.46933],
                reachable: (0.0, 0.823),
            },
            (Self::Thumb, TerminalAppearance::Light) => Curve {
                coefficients: [
                    -82.89897,
                    511.01355,
                    -1255.98095,
                    1540.76821,
                    -940.68087,
                    228.58523,
                ],
                reachable: (0.586, 1.0),
            },
            (Self::Readable, TerminalAppearance::Dark) => Curve {
                coefficients: [0.66937, 0.04704, -1.06871, 6.43941, -8.9332, 4.17229],
                reachable: (0.0, 0.77),
            },
            (Self::Readable, TerminalAppearance::Light) => Curve {
                coefficients: [
                    -1554.52576,
                    8733.56817,
                    -19604.93507,
                    21977.72696,
                    -12300.99599,
                    2749.81288,
                ],
                reachable: (0.751, 1.0),
            },
            (Self::Emphasis, TerminalAppearance::Dark) => Curve {
                coefficients: [0.7303, 0.07695, -1.31626, 7.1681, -10.14436, 4.92846],
                reachable: (0.0, 0.712),
            },
            (Self::Emphasis, TerminalAppearance::Light) => Curve {
                coefficients: [
                    -4948.31942,
                    26870.91986,
                    -58334.48399,
                    63280.17197,
                    -34298.01053,
                    7430.30146,
                ],
                reachable: (0.811, 1.0),
            },
            (Self::TextOnPanel, TerminalAppearance::Dark) => Curve {
                coefficients: [0.86713, 0.05232, -0.89428, 4.79014, -5.5432, 1.75023],
                reachable: (0.0, 0.542),
            },
            (Self::TextOnPanel, TerminalAppearance::Light) => Curve {
                coefficients: [
                    -8570.89457,
                    43954.60805,
                    -90084.00702,
                    92220.6791,
                    -47152.15802,
                    9632.27113,
                ],
                reachable: (0.867, 1.0),
            },
            (Self::Text, TerminalAppearance::Dark) => Curve {
                coefficients: [0.89242, 0.02311, -0.44862, 2.34417, -0.06084, -2.63844],
                reachable: (0.0, 0.5),
            },
            (Self::Text, TerminalAppearance::Light) => Curve {
                coefficients: [
                    -2004.67048,
                    6664.47299,
                    -6060.70202,
                    -1792.61209,
                    5133.82359,
                    -1939.85583,
                ],
                reachable: (0.894, 1.0),
            },
        }
    }
}

const TEXT_MINIMUM_WCAG_CONTRAST: f64 = 4.5;

const FOREGROUND_TOKENS: [FgToken; 3] =
    [FgToken::Text, FgToken::UserMessageText, FgToken::ToolTitle];

#[derive(Clone, Copy)]
struct Rule {
    token: AnyToken,
    surfaces: &'static [Surface],
    level: Level,
}

const BG_ONLY: &[Surface] = &[Surface::Background];
const SELECTED_ONLY: &[Surface] = &[Surface::Token(AnyToken::Bg(BgToken::SelectedBg))];
const USER_BG_ONLY: &[Surface] = &[Surface::Token(AnyToken::Bg(BgToken::UserMessageBg))];
const SEARCH_BG_ONLY: &[Surface] = &[Surface::Token(AnyToken::Bg(BgToken::SearchMatchBg))];
const TRACK_ONLY: &[Surface] = &[Surface::Token(AnyToken::Fg(FgToken::ScrollbarTrack))];
const TOOL_PANELS: &[Surface] = &[
    Surface::Token(AnyToken::Bg(BgToken::ToolPendingBg)),
    Surface::Token(AnyToken::Bg(BgToken::ToolSuccessBg)),
    Surface::Token(AnyToken::Bg(BgToken::ToolErrorBg)),
];
const BG_SELECTED_TOOLS: &[Surface] = &[
    Surface::Background,
    Surface::Token(AnyToken::Bg(BgToken::SelectedBg)),
    Surface::Token(AnyToken::Bg(BgToken::ToolPendingBg)),
    Surface::Token(AnyToken::Bg(BgToken::ToolSuccessBg)),
    Surface::Token(AnyToken::Bg(BgToken::ToolErrorBg)),
];
const BG_SELECTED_CUSTOM_TOOLS: &[Surface] = &[
    Surface::Background,
    Surface::Token(AnyToken::Bg(BgToken::SelectedBg)),
    Surface::Token(AnyToken::Bg(BgToken::CustomMessageBg)),
    Surface::Token(AnyToken::Bg(BgToken::ToolPendingBg)),
    Surface::Token(AnyToken::Bg(BgToken::ToolSuccessBg)),
    Surface::Token(AnyToken::Bg(BgToken::ToolErrorBg)),
];
const CUSTOM_TOOLS: &[Surface] = &[
    Surface::Token(AnyToken::Bg(BgToken::CustomMessageBg)),
    Surface::Token(AnyToken::Bg(BgToken::ToolPendingBg)),
    Surface::Token(AnyToken::Bg(BgToken::ToolSuccessBg)),
    Surface::Token(AnyToken::Bg(BgToken::ToolErrorBg)),
];
const BG_TOOLS: &[Surface] = &[
    Surface::Background,
    Surface::Token(AnyToken::Bg(BgToken::ToolPendingBg)),
    Surface::Token(AnyToken::Bg(BgToken::ToolSuccessBg)),
    Surface::Token(AnyToken::Bg(BgToken::ToolErrorBg)),
];
const BG_MESSAGES: &[Surface] = &[
    Surface::Background,
    Surface::Token(AnyToken::Bg(BgToken::UserMessageBg)),
    Surface::Token(AnyToken::Bg(BgToken::CustomMessageBg)),
];
const BG_MESSAGES_TOOLS: &[Surface] = &[
    Surface::Background,
    Surface::Token(AnyToken::Bg(BgToken::UserMessageBg)),
    Surface::Token(AnyToken::Bg(BgToken::CustomMessageBg)),
    Surface::Token(AnyToken::Bg(BgToken::ToolPendingBg)),
    Surface::Token(AnyToken::Bg(BgToken::ToolSuccessBg)),
    Surface::Token(AnyToken::Bg(BgToken::ToolErrorBg)),
];

/// Every token rule in dependency order (panels & scrollbarTrack solved before tokens drawn on them).
const RULES: &[Rule] = &[
    // Panels first
    Rule {
        token: AnyToken::Bg(BgToken::UserMessageBg),
        surfaces: BG_ONLY,
        level: Level::Panel,
    },
    Rule {
        token: AnyToken::Bg(BgToken::ToolPendingBg),
        surfaces: BG_ONLY,
        level: Level::Panel,
    },
    Rule {
        token: AnyToken::Bg(BgToken::ToolSuccessBg),
        surfaces: BG_ONLY,
        level: Level::Panel,
    },
    Rule {
        token: AnyToken::Bg(BgToken::ToolErrorBg),
        surfaces: BG_ONLY,
        level: Level::Panel,
    },
    Rule {
        token: AnyToken::Bg(BgToken::SelectedBg),
        surfaces: BG_ONLY,
        level: Level::Panel,
    },
    Rule {
        token: AnyToken::Bg(BgToken::SearchMatchBg),
        surfaces: BG_ONLY,
        level: Level::Panel,
    },
    Rule {
        token: AnyToken::Bg(BgToken::CustomMessageBg),
        surfaces: BG_ONLY,
        level: Level::Panel,
    },
    // Scrollbar track before thumb
    Rule {
        token: AnyToken::Fg(FgToken::ScrollbarTrack),
        surfaces: BG_ONLY,
        level: Level::Track,
    },
    Rule {
        token: AnyToken::Fg(FgToken::ScrollbarThumb),
        surfaces: TRACK_ONLY,
        level: Level::Thumb,
    },
    // Body text tokens
    Rule {
        token: AnyToken::Fg(FgToken::Text),
        surfaces: BG_ONLY,
        level: Level::Text,
    },
    Rule {
        token: AnyToken::Fg(FgToken::Text),
        surfaces: SELECTED_ONLY,
        level: Level::TextOnPanel,
    },
    Rule {
        token: AnyToken::Fg(FgToken::UserMessageText),
        surfaces: USER_BG_ONLY,
        level: Level::TextOnPanel,
    },
    Rule {
        token: AnyToken::Fg(FgToken::ToolTitle),
        surfaces: TOOL_PANELS,
        level: Level::TextOnPanel,
    },
    // Semantic foregrounds
    Rule {
        token: AnyToken::Fg(FgToken::Accent),
        surfaces: BG_SELECTED_TOOLS,
        level: Level::Readable,
    },
    Rule {
        token: AnyToken::Fg(FgToken::Success),
        surfaces: BG_SELECTED_TOOLS,
        level: Level::Readable,
    },
    Rule {
        token: AnyToken::Fg(FgToken::Error),
        surfaces: BG_SELECTED_TOOLS,
        level: Level::Readable,
    },
    Rule {
        token: AnyToken::Fg(FgToken::Warning),
        surfaces: BG_SELECTED_TOOLS,
        level: Level::Readable,
    },
    Rule {
        token: AnyToken::Fg(FgToken::Muted),
        surfaces: BG_SELECTED_CUSTOM_TOOLS,
        level: Level::Readable,
    },
    Rule {
        token: AnyToken::Fg(FgToken::Dim),
        surfaces: BG_SELECTED_CUSTOM_TOOLS,
        level: Level::Subtle,
    },
    Rule {
        token: AnyToken::Fg(FgToken::ThinkingText),
        surfaces: BG_ONLY,
        level: Level::Readable,
    },
    Rule {
        token: AnyToken::Fg(FgToken::CustomMessageText),
        surfaces: CUSTOM_TOOLS,
        level: Level::Readable,
    },
    Rule {
        token: AnyToken::Fg(FgToken::CustomMessageLabel),
        surfaces: BG_SELECTED_CUSTOM_TOOLS,
        level: Level::Readable,
    },
    Rule {
        token: AnyToken::Fg(FgToken::ToolOutput),
        surfaces: BG_TOOLS,
        level: Level::Readable,
    },
    // Markdown
    Rule {
        token: AnyToken::Fg(FgToken::MdHeading),
        surfaces: BG_MESSAGES,
        level: Level::Readable,
    },
    Rule {
        token: AnyToken::Fg(FgToken::MdLink),
        surfaces: BG_MESSAGES,
        level: Level::Readable,
    },
    Rule {
        token: AnyToken::Fg(FgToken::MdLinkUrl),
        surfaces: BG_MESSAGES,
        level: Level::Readable,
    },
    Rule {
        token: AnyToken::Fg(FgToken::MdCode),
        surfaces: BG_MESSAGES,
        level: Level::Readable,
    },
    Rule {
        token: AnyToken::Fg(FgToken::MdQuote),
        surfaces: BG_MESSAGES,
        level: Level::Readable,
    },
    Rule {
        token: AnyToken::Fg(FgToken::MdCodeBlockBorder),
        surfaces: BG_MESSAGES,
        level: Level::Readable,
    },
    Rule {
        token: AnyToken::Fg(FgToken::MdListBullet),
        surfaces: BG_MESSAGES,
        level: Level::Readable,
    },
    Rule {
        token: AnyToken::Fg(FgToken::MdCodeBlock),
        surfaces: BG_MESSAGES_TOOLS,
        level: Level::Readable,
    },
    Rule {
        token: AnyToken::Fg(FgToken::MdQuoteBorder),
        surfaces: BG_MESSAGES_TOOLS,
        level: Level::Readable,
    },
    Rule {
        token: AnyToken::Fg(FgToken::MdHr),
        surfaces: BG_MESSAGES_TOOLS,
        level: Level::Readable,
    },
    // Diff
    Rule {
        token: AnyToken::Fg(FgToken::ToolDiffAdded),
        surfaces: BG_TOOLS,
        level: Level::Readable,
    },
    Rule {
        token: AnyToken::Fg(FgToken::ToolDiffRemoved),
        surfaces: BG_TOOLS,
        level: Level::Readable,
    },
    Rule {
        token: AnyToken::Fg(FgToken::ToolDiffContext),
        surfaces: BG_TOOLS,
        level: Level::Readable,
    },
    // Syntax
    Rule {
        token: AnyToken::Fg(FgToken::SyntaxComment),
        surfaces: BG_MESSAGES_TOOLS,
        level: Level::Readable,
    },
    Rule {
        token: AnyToken::Fg(FgToken::SyntaxKeyword),
        surfaces: BG_MESSAGES_TOOLS,
        level: Level::Readable,
    },
    Rule {
        token: AnyToken::Fg(FgToken::SyntaxFunction),
        surfaces: BG_MESSAGES_TOOLS,
        level: Level::Readable,
    },
    Rule {
        token: AnyToken::Fg(FgToken::SyntaxVariable),
        surfaces: BG_MESSAGES_TOOLS,
        level: Level::Readable,
    },
    Rule {
        token: AnyToken::Fg(FgToken::SyntaxString),
        surfaces: BG_MESSAGES_TOOLS,
        level: Level::Readable,
    },
    Rule {
        token: AnyToken::Fg(FgToken::SyntaxNumber),
        surfaces: BG_MESSAGES_TOOLS,
        level: Level::Readable,
    },
    Rule {
        token: AnyToken::Fg(FgToken::SyntaxType),
        surfaces: BG_MESSAGES_TOOLS,
        level: Level::Readable,
    },
    Rule {
        token: AnyToken::Fg(FgToken::SyntaxOperator),
        surfaces: BG_MESSAGES_TOOLS,
        level: Level::Readable,
    },
    Rule {
        token: AnyToken::Fg(FgToken::SyntaxPunctuation),
        surfaces: BG_MESSAGES_TOOLS,
        level: Level::Readable,
    },
    // Search & borders
    Rule {
        token: AnyToken::Fg(FgToken::SearchMatchText),
        surfaces: SEARCH_BG_ONLY,
        level: Level::Readable,
    },
    Rule {
        token: AnyToken::Fg(FgToken::BashMode),
        surfaces: BG_ONLY,
        level: Level::Readable,
    },
    Rule {
        token: AnyToken::Fg(FgToken::Border),
        surfaces: BG_ONLY,
        level: Level::Readable,
    },
    Rule {
        token: AnyToken::Fg(FgToken::BorderAccent),
        surfaces: BG_ONLY,
        level: Level::Readable,
    },
    Rule {
        token: AnyToken::Fg(FgToken::BorderMuted),
        surfaces: BG_ONLY,
        level: Level::Subtle,
    },
    // Thinking ladder
    Rule {
        token: AnyToken::Fg(FgToken::ThinkingOff),
        surfaces: BG_ONLY,
        level: Level::Thinking0,
    },
    Rule {
        token: AnyToken::Fg(FgToken::ThinkingMinimal),
        surfaces: BG_ONLY,
        level: Level::Thinking1,
    },
    Rule {
        token: AnyToken::Fg(FgToken::ThinkingLow),
        surfaces: BG_ONLY,
        level: Level::Thinking2,
    },
    Rule {
        token: AnyToken::Fg(FgToken::ThinkingMedium),
        surfaces: BG_ONLY,
        level: Level::Thinking3,
    },
    Rule {
        token: AnyToken::Fg(FgToken::ThinkingHigh),
        surfaces: BG_ONLY,
        level: Level::Thinking4,
    },
    Rule {
        token: AnyToken::Fg(FgToken::ThinkingXhigh),
        surfaces: BG_ONLY,
        level: Level::Thinking5,
    },
    Rule {
        token: AnyToken::Fg(FgToken::ThinkingMax),
        surfaces: BG_ONLY,
        level: Level::Thinking6,
    },
];

/// WCAG 2 relative luminance.
pub(crate) fn relative_luminance(rgb: RgbColor) -> f64 {
    let linear = |channel: u8| -> f64 {
        let value = f64::from(channel) / 255.0;
        if value <= 0.04045 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * linear(rgb.red) + 0.7152 * linear(rgb.green) + 0.0722 * linear(rgb.blue)
}

/// WCAG 2 contrast ratio (`1.0..=21.0`).
pub(crate) fn wcag_contrast(first: RgbColor, second: RgbColor) -> f64 {
    let a = relative_luminance(first);
    let b = relative_luminance(second);
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

fn oklab_lightness(rgb: RgbColor) -> f64 {
    rgb_to_oklab(rgb.red, rgb.green, rgb.blue)[0]
}

/// Classify a terminal as dark or light from its reported background and optional foreground.
pub(crate) fn detect_terminal_appearance(
    background: RgbColor,
    foreground: Option<RgbColor>,
) -> TerminalAppearance {
    let white = RgbColor::new(255, 255, 255);
    let black = RgbColor::new(0, 0, 0);
    let white_contrast = wcag_contrast(white, background);
    let black_contrast = wcag_contrast(black, background);
    if let Some(fg) = foreground {
        let fg_l = oklab_lightness(fg);
        let bg_l = oklab_lightness(background);
        if (fg_l - bg_l).abs() > 0.05 {
            let appearance = if fg_l > bg_l {
                TerminalAppearance::Dark
            } else {
                TerminalAppearance::Light
            };
            let best = match appearance {
                TerminalAppearance::Dark => white_contrast,
                TerminalAppearance::Light => black_contrast,
            };
            if best >= TEXT_MINIMUM_WCAG_CONTRAST {
                return appearance;
            }
        }
    }
    if white_contrast >= black_contrast {
        TerminalAppearance::Dark
    } else {
        TerminalAppearance::Light
    }
}

fn bell_weight(lightness: f64) -> f64 {
    let gaussian = |x: f64| -> f64 { (-((x - 0.5).powi(2)) / (2.0 * 0.25_f64.powi(2))).exp() };
    (gaussian(lightness) - gaussian(0.0)) / (1.0 - gaussian(0.0))
}

fn saturation_curve(family: Family, lightness: f64) -> f64 {
    let floor = if family.sat_max > 0.0 {
        family.sat_min / family.sat_max
    } else {
        1.0
    };
    floor + (1.0 - floor) * bell_weight(lightness)
}

fn level_target(level: Level, appearance: TerminalAppearance, surface_l: f64) -> Option<f64> {
    let curve = level.curve(appearance);
    if surface_l < curve.reachable.0 || surface_l > curve.reachable.1 {
        return None;
    }
    let mut sum = 0.0;
    let mut power = 1.0;
    for coefficient in curve.coefficients {
        sum += coefficient * power;
        power *= surface_l;
    }
    Some(sum)
}

#[derive(Clone, Copy)]
struct SourceColor {
    h: f64,
    s: f64,
    l: f64,
    chroma: f64,
}

fn source_of(rgb: RgbColor) -> SourceColor {
    let (h, s, l) = rgb_to_okhsl(rgb.red, rgb.green, rgb.blue);
    let (_, chroma, _) = rgb_to_oklch(rgb.red, rgb.green, rgb.blue);
    SourceColor { h, s, l, chroma }
}

fn anchored(source: SourceColor, family: Family, lightness: f64, saturation: f64) -> RgbColor {
    let anchor = saturation_curve(family, source.l);
    let falloff = if anchor > 0.0 {
        (saturation_curve(family, lightness) / anchor).min(1.0)
    } else {
        1.0
    };
    let (r, g, b) = okhsl_to_rgb(source.h, source.s * falloff * saturation, lightness);
    let cap = source.chroma * falloff * saturation;
    let (l, c, _) = rgb_to_oklch(r, g, b);
    if c <= cap {
        RgbColor::new(r, g, b)
    } else {
        let (cr, cg, cb) = oklch_to_rgb(l, cap, source.h);
        RgbColor::new(cr, cg, cb)
    }
}

fn with_text_contrast(color: RgbColor, surfaces: &[RgbColor], lighter: bool) -> RgbColor {
    let meets = |candidate: RgbColor| {
        surfaces
            .iter()
            .all(|&surface| wcag_contrast(candidate, surface) >= TEXT_MINIMUM_WCAG_CONTRAST)
    };
    if meets(color) {
        return color;
    }
    let (h, s, l) = rgb_to_okhsl(color.red, color.green, color.blue);
    let at = |lightness: f64| {
        let (r, g, b) = okhsl_to_rgb(h, s, lightness);
        RgbColor::new(r, g, b)
    };
    let extreme = if lighter { 1.0 } else { 0.0 };
    if !meets(at(extreme)) {
        return at(extreme);
    }
    let mut low = l;
    let mut high = extreme;
    for _ in 0..20 {
        let mid = 0.5 * (low + high);
        if meets(at(mid)) {
            high = mid;
        } else {
            low = mid;
        }
    }
    at(high)
}

/// Generate the adaptive `system` theme from terminal colors (3 tiers).
pub(crate) fn generate_system_theme(input: &SystemThemeInput) -> Theme {
    let saturation = input.saturation.clamp(0.0, 1.0);
    let Some(background) = input.background else {
        let mut theme = Theme::system_ansi(input.appearance_hint);
        if saturation <= 0.0 {
            // Grayscale pending state: drop ANSI hue slots while keeping dim neutrals.
            theme.clear_ansi_hues_for_pending();
        }
        return theme;
    };

    let palette_sources = input.palette.map(|palette| palette.map(source_of));
    let appearance = detect_terminal_appearance(background, input.foreground);
    let lighter = appearance == TerminalAppearance::Dark;
    let extreme = if lighter { 1.0 } else { 0.0 };
    let background_l = oklab_lightness(background);
    let readable_floor = match appearance {
        TerminalAppearance::Dark => Level::Readable,
        TerminalAppearance::Light => Level::Subtle,
    };

    let paint = |token: AnyToken, oklab_l: f64| -> RgbColor {
        let lightness = oklab_to_okhsl_lightness(oklab_l);
        let family = token_family(token).spec();
        match palette_sources {
            None => {
                let sat = (family.sat_min
                    + (family.sat_max - family.sat_min) * bell_weight(lightness))
                    * saturation;
                let (r, g, b) = okhsl_to_rgb(family.hue, sat, lightness);
                RgbColor::new(r, g, b)
            }
            Some(sources) => {
                let slot = token_slot_override(token).unwrap_or(family.slot);
                anchored(sources[slot], family, lightness, saturation)
            }
        }
    };

    let target = |level: Level, surface_l: f64, t: f64| -> Option<f64> {
        let reached = level_target(level, appearance, surface_l);
        if reached.is_none() && t == 0.0 {
            return None;
        }
        let distance = reached.unwrap_or(extreme) - surface_l;
        let floor =
            level_target(readable_floor, appearance, surface_l).unwrap_or(extreme) - surface_l;
        let compressed = if distance.abs() > floor.abs() {
            distance - (distance - floor) * t.min(1.0)
        } else {
            distance
        };
        Some(surface_l + compressed * (1.0 - (t - 1.0).max(0.0)))
    };

    let extreme_text = if lighter {
        RgbColor::new(255, 255, 255)
    } else {
        RgbColor::new(0, 0, 0)
    };
    let readable_panel =
        |color: RgbColor| wcag_contrast(extreme_text, color) >= TEXT_MINIMUM_WCAG_CONTRAST;
    let limit_panel = |token: AnyToken, l: f64| -> RgbColor {
        let color = paint(token, l);
        if readable_panel(color) {
            return color;
        }
        let mut low = background_l;
        let mut high = l;
        for _ in 0..20 {
            let mid = 0.5 * (low + high);
            if readable_panel(paint(token, mid)) {
                low = mid;
            } else {
                high = mid;
            }
        }
        paint(token, low)
    };

    // Unique tokens in dependency solve order (matching RULES order).
    let mut solve_order = Vec::with_capacity(AnyToken::COUNT);
    for rule in RULES {
        if !solve_order.contains(&rule.token) {
            solve_order.push(rule.token);
        }
    }

    let solve = |t: f64| -> Option<[Option<RgbColor>; AnyToken::COUNT]> {
        let mut solved = [None; AnyToken::COUNT];
        for &token in &solve_order {
            let mut best: Option<f64> = None;
            for rule in RULES {
                if rule.token != token {
                    continue;
                }
                for &surface in rule.surfaces {
                    let surface_rgb = match surface {
                        Surface::Background => background,
                        Surface::Token(t_surf) => solved[t_surf.index()].unwrap_or(background),
                    };
                    let value = target(rule.level, oklab_lightness(surface_rgb), t)?;
                    if !(0.0..=1.0).contains(&value) {
                        return None;
                    }
                    best = Some(match best {
                        None => value,
                        Some(prev) if lighter => prev.max(value),
                        Some(prev) => prev.min(value),
                    });
                }
            }
            let l = best?;
            let color = if token.is_panel() {
                limit_panel(token, l)
            } else {
                paint(token, l)
            };
            solved[token.index()] = Some(color);
        }
        Some(solved)
    };

    let (relaxation, solved) = if let Some(exact) = solve(0.0) {
        (0.0, exact)
    } else {
        let mut low = 0.0;
        let mut high = 2.0;
        let mut best = solve(high).unwrap_or([None; AnyToken::COUNT]);
        for _ in 0..20 {
            let mid = 0.5 * (low + high);
            if let Some(attempt) = solve(mid) {
                high = mid;
                best = attempt;
            } else {
                low = mid;
            }
        }
        (high, best)
    };

    let mut fg_colors = [None; FgToken::ALL.len()];
    let mut bg_colors = [None; BgToken::ALL.len()];
    for &token in FgToken::ALL {
        if let Some(rgb) = solved[AnyToken::Fg(token).index()] {
            fg_colors[token as usize] = Some(Color::Rgb(rgb.red, rgb.green, rgb.blue));
        }
    }
    for &token in BgToken::ALL {
        if let Some(rgb) = solved[AnyToken::Bg(token).index()] {
            bg_colors[token as usize] = Some(Color::Rgb(rgb.red, rgb.green, rgb.blue));
        }
    }

    for token in FOREGROUND_TOKENS {
        let any = AnyToken::Fg(token);
        let mut surfaces = Vec::new();
        for rule in RULES {
            if rule.token == any {
                for &surface in rule.surfaces {
                    let rgb = match surface {
                        Surface::Background => background,
                        Surface::Token(t_surf) => solved[t_surf.index()].unwrap_or(background),
                    };
                    surfaces.push(rgb);
                }
            }
        }
        let mut text = solved[any.index()];
        if let Some(foreground) = input.foreground {
            let mut needed: Option<f64> = None;
            let mut all_valid = true;
            for &surface in &surfaces {
                if let Some(v) = target(Level::Emphasis, oklab_lightness(surface), relaxation)
                    && (0.0..=1.0).contains(&v)
                {
                    needed = Some(match needed {
                        None => v,
                        Some(prev) if lighter => prev.max(v),
                        Some(prev) => prev.min(v),
                    });
                } else {
                    all_valid = false;
                    break;
                }
            }
            if all_valid && let Some(needed) = needed {
                let fg_l = oklab_lightness(foreground);
                if (lighter && fg_l >= needed) || (!lighter && fg_l <= needed) {
                    fg_colors[token as usize] = None;
                    continue;
                }
                text = Some(anchored(
                    source_of(foreground),
                    FamilyName::Neutral.spec(),
                    oklab_to_okhsl_lightness(needed),
                    saturation,
                ));
            }
        }
        if let Some(text_rgb) = text {
            let enforced = with_text_contrast(text_rgb, &surfaces, lighter);
            fg_colors[token as usize] =
                Some(Color::Rgb(enforced.red, enforced.green, enforced.blue));
        }
    }

    Theme::from_raw_tokens(
        SYSTEM_THEME_NAME.to_string(),
        appearance,
        fg_colors,
        bg_colors,
        [false; FgToken::ALL.len()],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn to_rgb(color: Color) -> RgbColor {
        match color {
            Color::Rgb(r, g, b) => RgbColor::new(r, g, b),
            other => panic!("expected Color::Rgb, got {other:?}"),
        }
    }

    #[test]
    fn system_theme_enforces_wcag_body_contrast_across_dark_light_and_midgray() {
        for (bg, expected) in [
            (RgbColor::new(18, 20, 26), TerminalAppearance::Dark),
            (RgbColor::new(248, 248, 250), TerminalAppearance::Light),
            (RgbColor::new(110, 110, 110), TerminalAppearance::Dark),
            (RgbColor::new(124, 124, 124), TerminalAppearance::Light),
        ] {
            let theme = generate_system_theme(&SystemThemeInput {
                background: Some(bg),
                foreground: None,
                palette: None,
                saturation: 1.0,
                appearance_hint: TerminalAppearance::Dark,
            });
            assert_eq!(theme.appearance, expected);
            let text_rgb = to_rgb(theme.fg_color(FgToken::Text).unwrap());
            assert!(
                wcag_contrast(text_rgb, bg) >= 4.5,
                "expected >= 4.5 contrast for bg {bg:?}, got {}",
                wcag_contrast(text_rgb, bg)
            );
            let user_bg = to_rgb(theme.bg_color(BgToken::UserMessageBg).unwrap());
            let user_fg = to_rgb(theme.fg_color(FgToken::UserMessageText).unwrap());
            assert!(
                wcag_contrast(user_fg, user_bg) >= 4.5,
                "expected >= 4.5 user text contrast on user panel"
            );
        }
    }

    #[test]
    fn system_theme_tier1_palette_preserves_pastel_chroma_and_terminal_fg() {
        let bg = RgbColor::new(48, 52, 70); // Catppuccin Frappe base
        let fg = RgbColor::new(198, 208, 245);
        let mut palette = [RgbColor::new(128, 128, 128); 16];
        palette[1] = RgbColor::new(231, 130, 132);
        palette[2] = RgbColor::new(166, 209, 137);
        palette[3] = RgbColor::new(229, 200, 144);
        palette[4] = RgbColor::new(140, 170, 238);
        palette[5] = RgbColor::new(244, 184, 228); // pastel pink
        palette[6] = RgbColor::new(129, 200, 190);
        palette[8] = RgbColor::new(98, 104, 128);
        palette[13] = RgbColor::new(244, 184, 228);

        let theme = generate_system_theme(&SystemThemeInput {
            background: Some(bg),
            foreground: Some(fg),
            palette: Some(palette),
            saturation: 1.0,
            appearance_hint: TerminalAppearance::Dark,
        });
        assert_eq!(theme.appearance, TerminalAppearance::Dark);
        // Strong terminal foreground keeps Color::Reset (None) for body text.
        assert_eq!(theme.fg_color(FgToken::Text), None);
        // Accent chroma stays capped near pastel pink source chroma.
        let accent = to_rgb(theme.fg_color(FgToken::Accent).unwrap());
        let (_, src_c, _) = rgb_to_oklch(244, 184, 228);
        let (_, acc_c, _) = rgb_to_oklch(accent.red, accent.green, accent.blue);
        assert!(acc_c <= src_c + 0.015);
    }

    #[test]
    fn system_theme_tier3_no_bg_uses_ansi_and_grayscale_when_pending() {
        let ansi = generate_system_theme(&SystemThemeInput {
            background: None,
            foreground: None,
            palette: None,
            saturation: 1.0,
            appearance_hint: TerminalAppearance::Dark,
        });
        assert_eq!(ansi.fg_color(FgToken::Accent), Some(Color::Indexed(5)));
        assert_eq!(ansi.bg_color(BgToken::UserMessageBg), None);

        let pending = generate_system_theme(&SystemThemeInput {
            background: None,
            foreground: None,
            palette: None,
            saturation: 0.0,
            appearance_hint: TerminalAppearance::Dark,
        });
        assert_eq!(pending.fg_color(FgToken::Accent), None);
    }
}
