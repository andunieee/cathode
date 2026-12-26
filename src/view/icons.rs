//! The icons Rune's kit doesn't have.

use rune::Icon;

macro_rules! icons {
    ($($name:ident = $body:literal;)*) => {
        $(pub static $name: Icon = Icon {
            name: concat!("cathode-", stringify!($name)),
            view: 16.0,
            body: $body,
        };)*
    };
}

icons! {
    PLAY = r#"<path d="M4.5 2.8V13.2L13 8Z" fill="currentColor"/>"#;
    PAUSE = r#"<path d="M4 3H7V13H4ZM9 3H12V13H9Z" fill="currentColor"/>"#;
    STOP = r#"<path d="M3.5 3.5H12.5V12.5H3.5Z" fill="currentColor"/>"#;
    BACK = r#"<path d="M10 3L5 8L10 13" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#;
    FORWARD = r#"<path d="M6 3L11 8L6 13" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#;
    HOME = r#"<path d="M2.5 7.5L8 2.8L13.5 7.5M4 6.5V13H12V6.5" stroke="currentColor" stroke-width="1.3" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#;
    LIBRARY = r#"<path d="M3 3V13M6 3V13M9 3.4L12.6 12.8" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" fill="none"/>"#;
    PEOPLE = r#"<circle cx="6" cy="5.2" r="2.3" stroke="currentColor" stroke-width="1.3" fill="none"/><path d="M1.8 13C1.8 10.4 3.6 9 6 9S10.2 10.4 10.2 13M10.4 3.2A2.2 2.2 0 0 1 10.4 7.2M12 9.5C13.4 10.1 14.2 11.3 14.2 13" stroke="currentColor" stroke-width="1.3" stroke-linecap="round" fill="none"/>"#;
    QUEUE = r#"<path d="M2.5 4H13.5M2.5 8H9M2.5 12H9M11 8.4V13L14.4 10.7Z" stroke="currentColor" stroke-width="1.3" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#;
    LIST = r#"<path d="M5.5 4H13.5M5.5 8H13.5M5.5 12H13.5M2.5 4H2.6M2.5 8H2.6M2.5 12H2.6" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" fill="none"/>"#;
    DOWNLOAD = r#"<path d="M8 2.5V10M4.8 7L8 10.2L11.2 7M3 13.3H13" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#;
    SAVE = r#"<path d="M4 2.8H12V13.4L8 10.4L4 13.4Z" stroke="currentColor" stroke-width="1.3" stroke-linejoin="round" fill="none"/>"#;
    HISTORY = r#"<circle cx="8" cy="8" r="5.5" stroke="currentColor" stroke-width="1.3" fill="none"/><path d="M8 4.8V8L10.3 9.6" stroke="currentColor" stroke-width="1.3" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#;
    SETTINGS = r#"<path d="M6.40 3.47L6.56 1.56L9.44 1.56L9.60 3.47L11.12 4.35L12.86 3.53L14.30 6.03L12.72 7.12L12.72 8.88L14.30 9.97L12.86 12.47L11.12 11.65L9.60 12.53L9.44 14.44L6.56 14.44L6.40 12.53L4.88 11.65L3.14 12.47L1.70 9.97L3.28 8.88L3.28 7.12L1.70 6.03L3.14 3.53L4.88 4.35Z" stroke="currentColor" stroke-width="1.2" stroke-linejoin="round" fill="none"/><circle cx="8" cy="8" r="2" stroke="currentColor" stroke-width="1.2" fill="none"/>"#;
    REFRESH = r#"<path d="M13 8A5 5 0 1 1 11.3 4.2M11.6 1.8V4.6H8.8" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#;
    TRASH = r#"<path d="M2.8 4.2H13.2M6 4V2.6H10V4M4.2 4.4L4.8 13.4H11.2L11.8 4.4M6.7 6.8V11M9.3 6.8V11" stroke="currentColor" stroke-width="1.2" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#;
    RELATED = r#"<circle cx="4" cy="8" r="1.8" stroke="currentColor" stroke-width="1.3" fill="none"/><circle cx="12" cy="3.8" r="1.8" stroke="currentColor" stroke-width="1.3" fill="none"/><circle cx="12" cy="12.2" r="1.8" stroke="currentColor" stroke-width="1.3" fill="none"/><path d="M5.6 7.1L10.4 4.7M5.6 8.9L10.4 11.3" stroke="currentColor" stroke-width="1.3" fill="none"/>"#;
    VOLUME = r#"<path d="M2 6V10H4.4L8 13V3L4.4 6Z" fill="currentColor"/><path d="M10.2 5.8A3 3 0 0 1 10.2 10.2M12 3.8A5.8 5.8 0 0 1 12 12.2" stroke="currentColor" stroke-width="1.3" stroke-linecap="round" fill="none"/>"#;
    VOLUME_LOW = r#"<path d="M2 6V10H4.4L8 13V3L4.4 6Z" fill="currentColor"/><path d="M10.2 5.8A3 3 0 0 1 10.2 10.2" stroke="currentColor" stroke-width="1.3" stroke-linecap="round" fill="none"/>"#;
    MUTED = r#"<path d="M2 6V10H4.4L8 13V3L4.4 6Z" fill="currentColor"/><path d="M10.4 6.2L14 9.8M14 6.2L10.4 9.8" stroke="currentColor" stroke-width="1.3" stroke-linecap="round" fill="none"/>"#;
    CAPTIONS = r#"<path d="M2 3.5H14V12.5H2ZM4.4 7.8H8M9.8 7.8H11.6M4.4 10.1H6.2M8 10.1H11.6" stroke="currentColor" stroke-width="1.3" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#;
    FULLSCREEN = r#"<path d="M2.8 6V2.8H6M10 2.8H13.2V6M13.2 10V13.2H10M6 13.2H2.8V10" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#;
    UNFULLSCREEN = r#"<path d="M6 2.8V6H2.8M13.2 6H10V2.8M10 13.2V10H13.2M2.8 10H6V13.2" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#;
    THEATER = r#"<path d="M1.8 4H14.2V12H1.8Z" stroke="currentColor" stroke-width="1.4" stroke-linejoin="round" fill="none"/>"#;
    POPOUT = r#"<path d="M7 3.2H2.8V13.2H12.8V9M9.4 2.8H13.2V6.6M13 3L7.6 8.4" stroke="currentColor" stroke-width="1.3" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#;
    POPIN = r#"<path d="M7 3.2H2.8V13.2H12.8V9M11.4 8.4H7.6V4.6M7.8 8.2L13.2 2.8" stroke="currentColor" stroke-width="1.3" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#;
    CAST = r#"<path d="M2.2 5.5V3.2H13.8V12.8H9.6M2.2 7.8A5 5 0 0 1 7.2 12.8M2.2 10.3A2.5 2.5 0 0 1 4.7 12.8M2.3 12.7H2.4" stroke="currentColor" stroke-width="1.3" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#;
    PHONE = r#"<path d="M4.8 1.8H11.2V14.2H4.8ZM7.4 12.1H8.6" stroke="currentColor" stroke-width="1.3" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#;
    THEME = r#"<circle cx="8" cy="8" r="5.5" stroke="currentColor" stroke-width="1.3" fill="none"/><path d="M8 2.5A5.5 5.5 0 0 1 8 13.5Z" fill="currentColor"/>"#;
}
