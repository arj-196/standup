//! `theme`: role → style expectations produced by running
//! the Python build's `theme.py` and rendering each rich `Style` at truecolor
//! (`Style.render("x")`). The tables below are generated from Python.

use std::sync::Mutex;

use standup::theme::*;

/// Env-mutating tests run one at a time: cargo runs tests on threads, and the
/// process environment is shared.
static ENV: Mutex<()> = Mutex::new(());

const STYLES: &[(Depth, &str, &str, &str)] = &[
    (
        Depth::Truecolor,
        "surface",
        "\x1b[38;2;16;20;24mx\x1b[0m",
        "\x1b[1;3;38;2;16;20;24mx\x1b[0m",
    ),
    (
        Depth::Truecolor,
        "raised",
        "\x1b[38;2;26;32;40mx\x1b[0m",
        "\x1b[1;3;38;2;26;32;40mx\x1b[0m",
    ),
    (
        Depth::Truecolor,
        "primary",
        "\x1b[38;2;214;219;227mx\x1b[0m",
        "\x1b[1;3;38;2;214;219;227mx\x1b[0m",
    ),
    (
        Depth::Truecolor,
        "muted",
        "\x1b[38;2;138;147;162mx\x1b[0m",
        "\x1b[1;3;38;2;138;147;162mx\x1b[0m",
    ),
    (
        Depth::Truecolor,
        "faint",
        "\x1b[38;2;99;109;124mx\x1b[0m",
        "\x1b[1;3;38;2;99;109;124mx\x1b[0m",
    ),
    (
        Depth::Truecolor,
        "address",
        "\x1b[38;2;86;212;232mx\x1b[0m",
        "\x1b[1;3;38;2;86;212;232mx\x1b[0m",
    ),
    (
        Depth::Truecolor,
        "reference",
        "\x1b[38;2;125;133;144mx\x1b[0m",
        "\x1b[1;3;38;2;125;133;144mx\x1b[0m",
    ),
    (
        Depth::Truecolor,
        "claim",
        "\x1b[3;38;2;199;169;107mx\x1b[0m",
        "\x1b[1;3;38;2;199;169;107mx\x1b[0m",
    ),
    (
        Depth::Truecolor,
        "chapter",
        "\x1b[38;2;180;157;247mx\x1b[0m",
        "\x1b[1;3;38;2;180;157;247mx\x1b[0m",
    ),
    (
        Depth::Truecolor,
        "added",
        "\x1b[38;2;111;207;124mx\x1b[0m",
        "\x1b[1;3;38;2;111;207;124mx\x1b[0m",
    ),
    (
        Depth::Truecolor,
        "removed",
        "\x1b[38;2;240;113;120mx\x1b[0m",
        "\x1b[1;3;38;2;240;113;120mx\x1b[0m",
    ),
    (
        Depth::Truecolor,
        "file",
        "\x1b[38;2;220;227;236mx\x1b[0m",
        "\x1b[1;3;38;2;220;227;236mx\x1b[0m",
    ),
    (
        Depth::Truecolor,
        "git",
        "\x1b[38;2;229;184;77mx\x1b[0m",
        "\x1b[1;3;38;2;229;184;77mx\x1b[0m",
    ),
    (
        Depth::Truecolor,
        "live",
        "\x1b[38;2;111;207;124mx\x1b[0m",
        "\x1b[1;3;38;2;111;207;124mx\x1b[0m",
    ),
    (
        Depth::Truecolor,
        "selection",
        "\x1b[38;2;44;58;77mx\x1b[0m",
        "\x1b[1;3;38;2;44;58;77mx\x1b[0m",
    ),
    (
        Depth::Truecolor,
        "ext",
        "\x1b[38;2;111;168;184mx\x1b[0m",
        "\x1b[1;3;38;2;111;168;184mx\x1b[0m",
    ),
    (
        Depth::Truecolor,
        "removed_bg",
        "\x1b[38;2;41;26;30mx\x1b[0m",
        "\x1b[1;3;38;2;41;26;30mx\x1b[0m",
    ),
    (
        Depth::Ansi256,
        "surface",
        "\x1b[38;5;233mx\x1b[0m",
        "\x1b[1;3;38;5;233mx\x1b[0m",
    ),
    (
        Depth::Ansi256,
        "raised",
        "\x1b[38;5;235mx\x1b[0m",
        "\x1b[1;3;38;5;235mx\x1b[0m",
    ),
    (
        Depth::Ansi256,
        "primary",
        "\x1b[38;5;253mx\x1b[0m",
        "\x1b[1;3;38;5;253mx\x1b[0m",
    ),
    (
        Depth::Ansi256,
        "muted",
        "\x1b[38;5;246mx\x1b[0m",
        "\x1b[1;3;38;5;246mx\x1b[0m",
    ),
    (
        Depth::Ansi256,
        "faint",
        "\x1b[38;5;242mx\x1b[0m",
        "\x1b[1;3;38;5;242mx\x1b[0m",
    ),
    (
        Depth::Ansi256,
        "address",
        "\x1b[38;5;80mx\x1b[0m",
        "\x1b[1;3;38;5;80mx\x1b[0m",
    ),
    (
        Depth::Ansi256,
        "reference",
        "\x1b[38;5;245mx\x1b[0m",
        "\x1b[1;3;38;5;245mx\x1b[0m",
    ),
    (
        Depth::Ansi256,
        "claim",
        "\x1b[3;38;5;179mx\x1b[0m",
        "\x1b[1;3;38;5;179mx\x1b[0m",
    ),
    (
        Depth::Ansi256,
        "chapter",
        "\x1b[38;5;141mx\x1b[0m",
        "\x1b[1;3;38;5;141mx\x1b[0m",
    ),
    (
        Depth::Ansi256,
        "added",
        "\x1b[38;5;114mx\x1b[0m",
        "\x1b[1;3;38;5;114mx\x1b[0m",
    ),
    (
        Depth::Ansi256,
        "removed",
        "\x1b[38;5;210mx\x1b[0m",
        "\x1b[1;3;38;5;210mx\x1b[0m",
    ),
    (
        Depth::Ansi256,
        "file",
        "\x1b[38;5;254mx\x1b[0m",
        "\x1b[1;3;38;5;254mx\x1b[0m",
    ),
    (
        Depth::Ansi256,
        "git",
        "\x1b[38;5;221mx\x1b[0m",
        "\x1b[1;3;38;5;221mx\x1b[0m",
    ),
    (
        Depth::Ansi256,
        "live",
        "\x1b[38;5;114mx\x1b[0m",
        "\x1b[1;3;38;5;114mx\x1b[0m",
    ),
    (
        Depth::Ansi256,
        "selection",
        "\x1b[38;5;237mx\x1b[0m",
        "\x1b[1;3;38;5;237mx\x1b[0m",
    ),
    (
        Depth::Ansi256,
        "ext",
        "\x1b[38;5;109mx\x1b[0m",
        "\x1b[1;3;38;5;109mx\x1b[0m",
    ),
    (
        Depth::Ansi256,
        "removed_bg",
        "\x1b[38;5;52mx\x1b[0m",
        "\x1b[1;3;38;5;52mx\x1b[0m",
    ),
    (Depth::Ansi16, "surface", "x", "\x1b[1;3mx\x1b[0m"),
    (Depth::Ansi16, "raised", "x", "\x1b[1;3mx\x1b[0m"),
    (
        Depth::Ansi16,
        "primary",
        "\x1b[37mx\x1b[0m",
        "\x1b[1;3;37mx\x1b[0m",
    ),
    (
        Depth::Ansi16,
        "muted",
        "\x1b[90mx\x1b[0m",
        "\x1b[1;3;90mx\x1b[0m",
    ),
    (
        Depth::Ansi16,
        "faint",
        "\x1b[2;90mx\x1b[0m",
        "\x1b[1;2;3;90mx\x1b[0m",
    ),
    (
        Depth::Ansi16,
        "address",
        "\x1b[36mx\x1b[0m",
        "\x1b[1;3;36mx\x1b[0m",
    ),
    (
        Depth::Ansi16,
        "reference",
        "\x1b[90mx\x1b[0m",
        "\x1b[1;3;90mx\x1b[0m",
    ),
    (
        Depth::Ansi16,
        "claim",
        "\x1b[3;33mx\x1b[0m",
        "\x1b[1;3;33mx\x1b[0m",
    ),
    (
        Depth::Ansi16,
        "chapter",
        "\x1b[35mx\x1b[0m",
        "\x1b[1;3;35mx\x1b[0m",
    ),
    (
        Depth::Ansi16,
        "added",
        "\x1b[32mx\x1b[0m",
        "\x1b[1;3;32mx\x1b[0m",
    ),
    (
        Depth::Ansi16,
        "removed",
        "\x1b[31mx\x1b[0m",
        "\x1b[1;3;31mx\x1b[0m",
    ),
    (
        Depth::Ansi16,
        "file",
        "\x1b[37mx\x1b[0m",
        "\x1b[1;3;37mx\x1b[0m",
    ),
    (
        Depth::Ansi16,
        "git",
        "\x1b[93mx\x1b[0m",
        "\x1b[1;3;93mx\x1b[0m",
    ),
    (
        Depth::Ansi16,
        "live",
        "\x1b[32mx\x1b[0m",
        "\x1b[1;3;32mx\x1b[0m",
    ),
    (Depth::Ansi16, "selection", "x", "\x1b[1;3mx\x1b[0m"),
    (
        Depth::Ansi16,
        "ext",
        "\x1b[36mx\x1b[0m",
        "\x1b[1;3;36mx\x1b[0m",
    ),
    (Depth::Ansi16, "removed_bg", "x", "\x1b[1;3mx\x1b[0m"),
    (Depth::None, "surface", "x", "\x1b[1;3mx\x1b[0m"),
    (Depth::None, "raised", "x", "\x1b[1;3mx\x1b[0m"),
    (Depth::None, "primary", "x", "\x1b[1;3mx\x1b[0m"),
    (Depth::None, "muted", "x", "\x1b[1;3mx\x1b[0m"),
    (
        Depth::None,
        "faint",
        "\x1b[2mx\x1b[0m",
        "\x1b[1;2;3mx\x1b[0m",
    ),
    (Depth::None, "address", "x", "\x1b[1;3mx\x1b[0m"),
    (Depth::None, "reference", "x", "\x1b[1;3mx\x1b[0m"),
    (Depth::None, "claim", "\x1b[3mx\x1b[0m", "\x1b[1;3mx\x1b[0m"),
    (Depth::None, "chapter", "x", "\x1b[1;3mx\x1b[0m"),
    (Depth::None, "added", "x", "\x1b[1;3mx\x1b[0m"),
    (Depth::None, "removed", "x", "\x1b[1;3mx\x1b[0m"),
    (Depth::None, "file", "x", "\x1b[1;3mx\x1b[0m"),
    (Depth::None, "git", "x", "\x1b[1;3mx\x1b[0m"),
    (Depth::None, "live", "x", "\x1b[1;3mx\x1b[0m"),
    (Depth::None, "selection", "x", "\x1b[1;3mx\x1b[0m"),
    (Depth::None, "ext", "x", "\x1b[1;3mx\x1b[0m"),
    (Depth::None, "removed_bg", "x", "\x1b[1;3mx\x1b[0m"),
];

const BACKGROUNDS: &[(Depth, &str, Option<&str>)] = &[
    (
        Depth::Truecolor,
        "surface",
        Some("\x1b[48;2;16;20;24mx\x1b[0m"),
    ),
    (
        Depth::Truecolor,
        "raised",
        Some("\x1b[48;2;26;32;40mx\x1b[0m"),
    ),
    (
        Depth::Truecolor,
        "primary",
        Some("\x1b[48;2;214;219;227mx\x1b[0m"),
    ),
    (
        Depth::Truecolor,
        "muted",
        Some("\x1b[48;2;138;147;162mx\x1b[0m"),
    ),
    (
        Depth::Truecolor,
        "faint",
        Some("\x1b[48;2;99;109;124mx\x1b[0m"),
    ),
    (
        Depth::Truecolor,
        "address",
        Some("\x1b[48;2;86;212;232mx\x1b[0m"),
    ),
    (
        Depth::Truecolor,
        "reference",
        Some("\x1b[48;2;125;133;144mx\x1b[0m"),
    ),
    (
        Depth::Truecolor,
        "claim",
        Some("\x1b[48;2;199;169;107mx\x1b[0m"),
    ),
    (
        Depth::Truecolor,
        "chapter",
        Some("\x1b[48;2;180;157;247mx\x1b[0m"),
    ),
    (
        Depth::Truecolor,
        "added",
        Some("\x1b[48;2;111;207;124mx\x1b[0m"),
    ),
    (
        Depth::Truecolor,
        "removed",
        Some("\x1b[48;2;240;113;120mx\x1b[0m"),
    ),
    (
        Depth::Truecolor,
        "file",
        Some("\x1b[48;2;220;227;236mx\x1b[0m"),
    ),
    (
        Depth::Truecolor,
        "git",
        Some("\x1b[48;2;229;184;77mx\x1b[0m"),
    ),
    (
        Depth::Truecolor,
        "live",
        Some("\x1b[48;2;111;207;124mx\x1b[0m"),
    ),
    (
        Depth::Truecolor,
        "selection",
        Some("\x1b[48;2;44;58;77mx\x1b[0m"),
    ),
    (
        Depth::Truecolor,
        "ext",
        Some("\x1b[48;2;111;168;184mx\x1b[0m"),
    ),
    (
        Depth::Truecolor,
        "removed_bg",
        Some("\x1b[48;2;41;26;30mx\x1b[0m"),
    ),
    (Depth::Ansi256, "surface", Some("\x1b[48;5;233mx\x1b[0m")),
    (Depth::Ansi256, "raised", Some("\x1b[48;5;235mx\x1b[0m")),
    (Depth::Ansi256, "primary", Some("\x1b[48;5;253mx\x1b[0m")),
    (Depth::Ansi256, "muted", Some("\x1b[48;5;246mx\x1b[0m")),
    (Depth::Ansi256, "faint", Some("\x1b[48;5;242mx\x1b[0m")),
    (Depth::Ansi256, "address", Some("\x1b[48;5;80mx\x1b[0m")),
    (Depth::Ansi256, "reference", Some("\x1b[48;5;245mx\x1b[0m")),
    (Depth::Ansi256, "claim", Some("\x1b[48;5;179mx\x1b[0m")),
    (Depth::Ansi256, "chapter", Some("\x1b[48;5;141mx\x1b[0m")),
    (Depth::Ansi256, "added", Some("\x1b[48;5;114mx\x1b[0m")),
    (Depth::Ansi256, "removed", Some("\x1b[48;5;210mx\x1b[0m")),
    (Depth::Ansi256, "file", Some("\x1b[48;5;254mx\x1b[0m")),
    (Depth::Ansi256, "git", Some("\x1b[48;5;221mx\x1b[0m")),
    (Depth::Ansi256, "live", Some("\x1b[48;5;114mx\x1b[0m")),
    (Depth::Ansi256, "selection", Some("\x1b[48;5;237mx\x1b[0m")),
    (Depth::Ansi256, "ext", Some("\x1b[48;5;109mx\x1b[0m")),
    (Depth::Ansi256, "removed_bg", Some("\x1b[48;5;52mx\x1b[0m")),
    (Depth::Ansi16, "surface", None),
    (Depth::Ansi16, "raised", None),
    (Depth::Ansi16, "primary", None),
    (Depth::Ansi16, "muted", None),
    (Depth::Ansi16, "faint", None),
    (Depth::Ansi16, "address", None),
    (Depth::Ansi16, "reference", None),
    (Depth::Ansi16, "claim", None),
    (Depth::Ansi16, "chapter", None),
    (Depth::Ansi16, "added", None),
    (Depth::Ansi16, "removed", None),
    (Depth::Ansi16, "file", None),
    (Depth::Ansi16, "git", None),
    (Depth::Ansi16, "live", None),
    (Depth::Ansi16, "selection", None),
    (Depth::Ansi16, "ext", None),
    (Depth::Ansi16, "removed_bg", None),
    (Depth::None, "surface", None),
    (Depth::None, "raised", None),
    (Depth::None, "primary", None),
    (Depth::None, "muted", None),
    (Depth::None, "faint", None),
    (Depth::None, "address", None),
    (Depth::None, "reference", None),
    (Depth::None, "claim", None),
    (Depth::None, "chapter", None),
    (Depth::None, "added", None),
    (Depth::None, "removed", None),
    (Depth::None, "file", None),
    (Depth::None, "git", None),
    (Depth::None, "live", None),
    (Depth::None, "selection", None),
    (Depth::None, "ext", None),
    (Depth::None, "removed_bg", None),
];

const SESSIONS: &[(Depth, i64, &str, &str)] = &[
    (Depth::Truecolor, 0, "x", "\x1b[1mx\x1b[0m"),
    (
        Depth::Truecolor,
        1,
        "\x1b[38;2;108;166;232mx\x1b[0m",
        "\x1b[1;38;2;108;166;232mx\x1b[0m",
    ),
    (
        Depth::Truecolor,
        2,
        "\x1b[38;2;224;139;200mx\x1b[0m",
        "\x1b[1;38;2;224;139;200mx\x1b[0m",
    ),
    (
        Depth::Truecolor,
        3,
        "\x1b[38;2;102;199;168mx\x1b[0m",
        "\x1b[1;38;2;102;199;168mx\x1b[0m",
    ),
    (Depth::Truecolor, 4, "x", "\x1b[1mx\x1b[0m"),
    (Depth::Ansi256, 0, "x", "\x1b[1mx\x1b[0m"),
    (
        Depth::Ansi256,
        1,
        "\x1b[38;5;110mx\x1b[0m",
        "\x1b[1;38;5;110mx\x1b[0m",
    ),
    (
        Depth::Ansi256,
        2,
        "\x1b[38;5;175mx\x1b[0m",
        "\x1b[1;38;5;175mx\x1b[0m",
    ),
    (
        Depth::Ansi256,
        3,
        "\x1b[38;5;79mx\x1b[0m",
        "\x1b[1;38;5;79mx\x1b[0m",
    ),
    (Depth::Ansi256, 4, "x", "\x1b[1mx\x1b[0m"),
    (Depth::Ansi16, 0, "x", "\x1b[1mx\x1b[0m"),
    (Depth::Ansi16, 1, "x", "\x1b[1mx\x1b[0m"),
    (Depth::Ansi16, 2, "x", "\x1b[1mx\x1b[0m"),
    (Depth::Ansi16, 3, "x", "\x1b[1mx\x1b[0m"),
    (Depth::Ansi16, 4, "x", "\x1b[1mx\x1b[0m"),
    (Depth::None, 0, "x", "\x1b[1mx\x1b[0m"),
    (Depth::None, 1, "x", "\x1b[1mx\x1b[0m"),
    (Depth::None, 2, "x", "\x1b[1mx\x1b[0m"),
    (Depth::None, 3, "x", "\x1b[1mx\x1b[0m"),
    (Depth::None, 4, "x", "\x1b[1mx\x1b[0m"),
];

const CSS: &[(Depth, &str, &str)] = &[
    (Depth::Truecolor, "surface", "#101418"),
    (Depth::Truecolor, "raised", "#1A2028"),
    (Depth::Truecolor, "primary", "#D6DBE3"),
    (Depth::Truecolor, "muted", "#8A93A2"),
    (Depth::Truecolor, "faint", "#636D7C"),
    (Depth::Truecolor, "address", "#56D4E8"),
    (Depth::Truecolor, "reference", "#7D8590"),
    (Depth::Truecolor, "claim", "#C7A96B"),
    (Depth::Truecolor, "chapter", "#B49DF7"),
    (Depth::Truecolor, "added", "#6FCF7C"),
    (Depth::Truecolor, "removed", "#F07178"),
    (Depth::Truecolor, "file", "#DCE3EC"),
    (Depth::Truecolor, "git", "#E5B84D"),
    (Depth::Truecolor, "live", "#6FCF7C"),
    (Depth::Truecolor, "selection", "#2C3A4D"),
    (Depth::Truecolor, "ext", "#6FA8B8"),
    (Depth::Truecolor, "removed_bg", "#291A1E"),
    (Depth::Ansi256, "surface", "#121212"),
    (Depth::Ansi256, "raised", "#262626"),
    (Depth::Ansi256, "primary", "#dadada"),
    (Depth::Ansi256, "muted", "#949494"),
    (Depth::Ansi256, "faint", "#6c6c6c"),
    (Depth::Ansi256, "address", "#5fd7d7"),
    (Depth::Ansi256, "reference", "#8a8a8a"),
    (Depth::Ansi256, "claim", "#d7af5f"),
    (Depth::Ansi256, "chapter", "#af87ff"),
    (Depth::Ansi256, "added", "#87d787"),
    (Depth::Ansi256, "removed", "#ff8787"),
    (Depth::Ansi256, "file", "#e4e4e4"),
    (Depth::Ansi256, "git", "#ffd75f"),
    (Depth::Ansi256, "live", "#87d787"),
    (Depth::Ansi256, "selection", "#3a3a3a"),
    (Depth::Ansi256, "ext", "#87afaf"),
    (Depth::Ansi256, "removed_bg", "#5f0000"),
    (Depth::Ansi16, "surface", "#101418"),
    (Depth::Ansi16, "raised", "#1A2028"),
    (Depth::Ansi16, "primary", "#D6DBE3"),
    (Depth::Ansi16, "muted", "#8A93A2"),
    (Depth::Ansi16, "faint", "#636D7C"),
    (Depth::Ansi16, "address", "#56D4E8"),
    (Depth::Ansi16, "reference", "#7D8590"),
    (Depth::Ansi16, "claim", "#C7A96B"),
    (Depth::Ansi16, "chapter", "#B49DF7"),
    (Depth::Ansi16, "added", "#6FCF7C"),
    (Depth::Ansi16, "removed", "#F07178"),
    (Depth::Ansi16, "file", "#DCE3EC"),
    (Depth::Ansi16, "git", "#E5B84D"),
    (Depth::Ansi16, "live", "#6FCF7C"),
    (Depth::Ansi16, "selection", "#2C3A4D"),
    (Depth::Ansi16, "ext", "#6FA8B8"),
    (Depth::Ansi16, "removed_bg", "#291A1E"),
    (Depth::None, "surface", "#101418"),
    (Depth::None, "raised", "#1A2028"),
    (Depth::None, "primary", "#D6DBE3"),
    (Depth::None, "muted", "#8A93A2"),
    (Depth::None, "faint", "#636D7C"),
    (Depth::None, "address", "#56D4E8"),
    (Depth::None, "reference", "#7D8590"),
    (Depth::None, "claim", "#C7A96B"),
    (Depth::None, "chapter", "#B49DF7"),
    (Depth::None, "added", "#6FCF7C"),
    (Depth::None, "removed", "#F07178"),
    (Depth::None, "file", "#DCE3EC"),
    (Depth::None, "git", "#E5B84D"),
    (Depth::None, "live", "#6FCF7C"),
    (Depth::None, "selection", "#2C3A4D"),
    (Depth::None, "ext", "#6FA8B8"),
    (Depth::None, "removed_bg", "#291A1E"),
];

const PALETTE_256: &str = "#000000 #800000 #008000 #808000 #000080 #800080 #008080 #c0c0c0 #808080 #ff0000 #00ff00 #ffff00 #0000ff #ff00ff #00ffff #ffffff #000000 #00005f #000087 #0000af #0000d7 #0000ff #005f00 #005f5f #005f87 #005faf #005fd7 #005fff #008700 #00875f #008787 #0087af #0087d7 #0087ff #00af00 #00af5f #00af87 #00afaf #00afd7 #00afff #00d700 #00d75f #00d787 #00d7af #00d7d7 #00d7ff #00ff00 #00ff5f #00ff87 #00ffaf #00ffd7 #00ffff #5f0000 #5f005f #5f0087 #5f00af #5f00d7 #5f00ff #5f5f00 #5f5f5f #5f5f87 #5f5faf #5f5fd7 #5f5fff #5f8700 #5f875f #5f8787 #5f87af #5f87d7 #5f87ff #5faf00 #5faf5f #5faf87 #5fafaf #5fafd7 #5fafff #5fd700 #5fd75f #5fd787 #5fd7af #5fd7d7 #5fd7ff #5fff00 #5fff5f #5fff87 #5fffaf #5fffd7 #5fffff #870000 #87005f #870087 #8700af #8700d7 #8700ff #875f00 #875f5f #875f87 #875faf #875fd7 #875fff #878700 #87875f #878787 #8787af #8787d7 #8787ff #87af00 #87af5f #87af87 #87afaf #87afd7 #87afff #87d700 #87d75f #87d787 #87d7af #87d7d7 #87d7ff #87ff00 #87ff5f #87ff87 #87ffaf #87ffd7 #87ffff #af0000 #af005f #af0087 #af00af #af00d7 #af00ff #af5f00 #af5f5f #af5f87 #af5faf #af5fd7 #af5fff #af8700 #af875f #af8787 #af87af #af87d7 #af87ff #afaf00 #afaf5f #afaf87 #afafaf #afafd7 #afafff #afd700 #afd75f #afd787 #afd7af #afd7d7 #afd7ff #afff00 #afff5f #afff87 #afffaf #afffd7 #afffff #d70000 #d7005f #d70087 #d700af #d700d7 #d700ff #d75f00 #d75f5f #d75f87 #d75faf #d75fd7 #d75fff #d78700 #d7875f #d78787 #d787af #d787d7 #d787ff #d7af00 #d7af5f #d7af87 #d7afaf #d7afd7 #d7afff #d7d700 #d7d75f #d7d787 #d7d7af #d7d7d7 #d7d7ff #d7ff00 #d7ff5f #d7ff87 #d7ffaf #d7ffd7 #d7ffff #ff0000 #ff005f #ff0087 #ff00af #ff00d7 #ff00ff #ff5f00 #ff5f5f #ff5f87 #ff5faf #ff5fd7 #ff5fff #ff8700 #ff875f #ff8787 #ff87af #ff87d7 #ff87ff #ffaf00 #ffaf5f #ffaf87 #ffafaf #ffafd7 #ffafff #ffd700 #ffd75f #ffd787 #ffd7af #ffd7d7 #ffd7ff #ffff00 #ffff5f #ffff87 #ffffaf #ffffd7 #ffffff #080808 #121212 #1c1c1c #262626 #303030 #3a3a3a #444444 #4e4e4e #585858 #626262 #6c6c6c #767676 #808080 #8a8a8a #949494 #9e9e9e #a8a8a8 #b2b2b2 #bcbcbc #c6c6c6 #d0d0d0 #dadada #e4e4e4 #eeeeee";

#[test]
fn role_to_style_every_depth() {
    for (depth, name, plain, bold_italic) in STYLES {
        let t = Theme::new(false, Some(*depth));
        assert_eq!(t.style(name).render("x"), *plain, "{depth:?} {name}");
        assert_eq!(
            t.style_with(name, true, true).render("x"),
            *bold_italic,
            "{depth:?} {name} bold+italic"
        );
    }
}

#[test]
fn background_every_depth() {
    for (depth, name, want) in BACKGROUNDS {
        let t = Theme::new(false, Some(*depth));
        assert_eq!(
            t.background(name).map(|s| s.render("x")).as_deref(),
            *want,
            "{depth:?} {name}"
        );
    }
}

#[test]
fn session_hues() {
    for (depth, num, plain, bold) in SESSIONS {
        let t = Theme::new(false, Some(*depth));
        assert_eq!(
            t.session(*num, false).render("x"),
            *plain,
            "{depth:?} {num}"
        );
        assert_eq!(
            t.session(*num, true).render("x"),
            *bold,
            "{depth:?} {num} bold"
        );
    }
}

#[test]
fn css_colors_and_hex() {
    for (depth, name, want) in CSS {
        let t = Theme::new(false, Some(*depth));
        assert_eq!(t.css_color(name), *want, "{depth:?} {name}");
    }
    assert_eq!(
        Theme::new(false, Some(Depth::Ansi256)).hex("claim"),
        "#C7A96B"
    );
    assert_eq!(
        Theme::new(true, Some(Depth::Truecolor)).hex("claim"),
        "#7A6224"
    );
    assert!(Theme::new(false, Some(Depth::Truecolor)).paints_backgrounds());
    assert!(Theme::new(false, Some(Depth::Ansi256)).paints_backgrounds());
    assert!(!Theme::new(false, Some(Depth::Ansi16)).paints_backgrounds());
    assert!(!Theme::new(false, Some(Depth::None)).paints_backgrounds());
}

#[test]
fn light_variant_still_resolves() {
    let t = Theme::new(true, Some(Depth::Truecolor));
    assert_eq!(
        t.style("surface").render("x"),
        "\x1b[38;2;250;251;252mx\x1b[0m"
    );
    assert_eq!(
        Theme::new(true, Some(Depth::Ansi256)).css_color("surface"),
        "#eeeeee"
    );
}

#[test]
fn eight_bit_palette_matches_rich() {
    let got: Vec<String> = (0..=255u8).map(|n| Color::from_ansi(n).hex()).collect();
    assert_eq!(got.join(" "), PALETTE_256);
}

#[test]
fn combining_styles() {
    // watchui's cursor: `t.style("added", bold=True) + Style(blink=True)`
    let t = Theme::new(false, Some(Depth::Truecolor));
    let cursor = t.style_with("added", true, false)
        + Style {
            blink: Some(true),
            ..Style::null()
        };
    assert_eq!(cursor.render("x"), "\x1b[1;5;38;2;111;207;124mx\x1b[0m");
    // an explicit False switches an inherited attribute off
    let a = Style {
        bold: Some(true),
        color: Color::parse("red"),
        ..Style::null()
    };
    let b = Style {
        bold: Some(false),
        bgcolor: Color::parse("#101418"),
        ..Style::null()
    };
    assert_eq!((a + b).render("x"), "\x1b[31;48;2;16;20;24mx\x1b[0m");
    assert_eq!(
        Style {
            reverse: Some(true),
            bold: Some(true),
            ..Style::null()
        }
        .render("x"),
        "\x1b[1;7mx\x1b[0m"
    );
    // the status-bar chip: fg and bg from `t.hex`
    let chip = Style {
        color: Color::parse(t.hex("surface")),
        bgcolor: Color::parse(t.hex("live")),
        bold: Some(true),
        ..Style::null()
    };
    assert_eq!(
        chip.render("x"),
        "\x1b[1;38;2;16;20;24;48;2;111;207;124mx\x1b[0m"
    );
    assert_eq!(Style::null().render("x"), "x");
    assert_eq!(chip.render(""), "");
    assert_eq!(Span::new("x", chip).render(), chip.render("x"));
}

#[test]
fn color_parsing() {
    assert_eq!(Color::parse("#D6DBE3"), Some(Color::Rgb(214, 219, 227)));
    assert_eq!(Color::parse("white"), Some(Color::Standard(7)));
    assert_eq!(Color::parse("bright_black"), Some(Color::Standard(8)));
    assert_eq!(Color::parse("bright_yellow"), Some(Color::Standard(11)));
    assert_eq!(Color::from_ansi(15), Color::Standard(15));
    assert_eq!(Color::from_ansi(16), Color::EightBit(16));
    assert_eq!(Color::parse("nope"), None);
}

#[test]
#[should_panic(expected = "KeyError")]
fn unknown_role_panics_like_keyerror() {
    Theme::new(false, Some(Depth::Truecolor)).style("nope");
}

const DEPTH_VARS: [&str; 6] = [
    "NO_COLOR",
    "TTY_COMPATIBLE",
    "FORCE_COLOR",
    "TERM",
    "COLORTERM",
    "TTY_INTERACTIVE",
];

/// Run `f` with exactly `vars` set among the depth-relevant variables.
fn with_env(vars: &[(&str, &str)], f: impl FnOnce()) {
    let _g = ENV.lock().unwrap_or_else(|e| e.into_inner());
    let saved: Vec<_> = DEPTH_VARS
        .iter()
        .map(|k| (*k, std::env::var_os(k)))
        .collect();
    for k in DEPTH_VARS {
        std::env::remove_var(k);
    }
    for (k, v) in vars {
        std::env::set_var(k, v);
    }
    f();
    for (k, v) in saved {
        match v {
            Some(v) => std::env::set_var(k, v),
            None => std::env::remove_var(k),
        }
    }
}

#[test]
fn depth_detection_follows_rich() {
    // values checked against `Console().color_system` with the same env
    let d = || Theme::default().depth;
    with_env(
        &[
            ("NO_COLOR", "1"),
            ("FORCE_COLOR", "1"),
            ("COLORTERM", "truecolor"),
        ],
        || assert_eq!(d(), Depth::None),
    );
    with_env(&[("FORCE_COLOR", "1"), ("COLORTERM", "truecolor")], || {
        assert_eq!(d(), Depth::Truecolor)
    });
    with_env(&[("FORCE_COLOR", "1"), ("COLORTERM", " 24BIT ")], || {
        assert_eq!(d(), Depth::Truecolor)
    });
    with_env(&[("FORCE_COLOR", "1"), ("TERM", "xterm-256color")], || {
        assert_eq!(d(), Depth::Ansi256)
    });
    with_env(&[("FORCE_COLOR", "1"), ("TERM", "xterm-kitty")], || {
        assert_eq!(d(), Depth::Ansi256)
    });
    with_env(&[("FORCE_COLOR", "1"), ("TERM", "kitty")], || {
        assert_eq!(d(), Depth::Ansi256)
    });
    with_env(&[("FORCE_COLOR", "1"), ("TERM", "xterm")], || {
        assert_eq!(d(), Depth::Ansi16)
    });
    with_env(
        &[
            ("FORCE_COLOR", "1"),
            ("TERM", "dumb"),
            ("COLORTERM", "truecolor"),
        ],
        || assert_eq!(d(), Depth::None),
    );
    with_env(&[("FORCE_COLOR", ""), ("COLORTERM", "truecolor")], || {
        assert_eq!(d(), Depth::None)
    });
    with_env(
        &[
            ("TTY_COMPATIBLE", "0"),
            ("FORCE_COLOR", "1"),
            ("COLORTERM", "truecolor"),
        ],
        || assert_eq!(d(), Depth::None),
    );
    with_env(
        &[
            ("TTY_COMPATIBLE", "1"),
            ("FORCE_COLOR", ""),
            ("COLORTERM", "truecolor"),
        ],
        || assert_eq!(d(), Depth::Truecolor),
    );
    with_env(
        &[
            ("NO_COLOR", ""),
            ("FORCE_COLOR", "1"),
            ("TERM", "xterm-256color"),
        ],
        || assert_eq!(d(), Depth::Ansi256),
    );
}

#[test]
fn depth_spellings() {
    for s in ["truecolor", "256", "16", "none"] {
        assert_eq!(Depth::parse(s).unwrap().as_str(), s);
    }
    assert_eq!(Depth::parse("8"), None);
}
