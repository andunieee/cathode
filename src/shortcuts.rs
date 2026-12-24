//! The list of keyboard shortcuts shown in the middle of the window with `?`.

/// A heading, then the keys and what they do.
pub const GROUPS: &[(&str, &[(&str, &str)])] = &[
    (
        "Playback",
        &[
            ("Space / P", "Play or pause"),
            ("M", "Mute"),
            ("0 / 9", "Volume up / down"),
            ("[ / ]", "Slower / faster"),
            ("Backspace", "Normal speed"),
        ],
    ),
    (
        "Seeking",
        &[
            ("← / →", "Back / forward 5 seconds"),
            ("Shift+← / →", "Back / forward 1 second"),
            ("↑ / ↓", "Forward / back 1 minute"),
            ("PgUp / PgDn", "Next / previous chapter"),
            (", / .", "Previous / next frame"),
        ],
    ),
    ("Queue", &[("< / >", "Previous / next video")]),
    (
        "View",
        &[
            ("C", "Subtitles"),
            ("F", "Fullscreen"),
            ("Shift+F", "Theater mode"),
            ("Esc", "Leave fullscreen or theater mode"),
            ("?", "This list"),
        ],
    ),
    ("Navigation", &[("Alt+← / →", "Back / forward")]),
];
