// No console window behind the GUI on Windows.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
#![recursion_limit = "256"]

mod allowed;
mod app;
mod cache;
mod cast;
mod catalog;
mod channels;
mod clock;
mod collections;
mod controls;
#[cfg(target_os = "linux")]
mod desktop;
mod dialog;
mod dlna;
mod extension;
mod fetch;
mod filter;
mod flipflop;
mod format;
mod history;
mod instance;
mod jellyfin;
mod library;
mod log;
mod media;
mod muted;
mod nav;
mod paths;
mod player;
mod preferences;
mod profile;
mod remote;
mod remote_app;
mod settings;
mod shortcuts;
mod social;
mod state;
mod subscriptions;
mod suggestions;
mod tools;
mod ui;
mod video;
mod view;
mod widget;

use std::process::ExitCode;

use rune::{App as Rune, AppSpec};

const APP_ID: &str = "io.github.andunieee.Cathode";

/// Starts everything once the window is up.
fn start(primary: instance::Primary, targets: &[String]) {
    let requests = fetch::spawn(|response| app::invoke(move || nav::handle(response)));
    nav::init(requests);
    remote::init();
    media::init();
    jellyfin::init();
    flipflop::init();
    preferences::apply_style();
    open_targets(targets);
    primary.listen(|targets| {
        app::invoke(move || {
            open_targets(&targets);
            app::later(|_, tx| tx.focus_window(""));
        })
    });
}

/// What the command line asks for.
struct Arguments {
    profile: Option<String>,
    /// Links and absolute file paths to open.
    targets: Vec<String>,
}

fn is_link(target: &str) -> bool {
    target.starts_with("cathode:") || target.contains("://")
}

fn parse_arguments(args: &[String]) -> Result<Arguments, String> {
    let mut parsed = Arguments {
        profile: None,
        targets: Vec::new(),
    };
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--profile" => {
                parsed.profile = Some(args.next().cloned().ok_or("--profile needs a name")?)
            }
            _ if arg.starts_with("--profile=") => {
                parsed.profile = Some(arg["--profile=".len()..].to_string())
            }
            _ if arg.starts_with("--") => return Err(format!("unknown option {arg}")),
            // Paths are made absolute here, the running instance has another working directory.
            _ if is_link(arg) => parsed.targets.push(arg.clone()),
            _ => parsed.targets.push(
                std::fs::canonicalize(arg)
                    .map(|path| path.to_string_lossy().into_owned())
                    .unwrap_or_else(|_| arg.clone()),
            ),
        }
    }
    Ok(parsed)
}

/// Opens links from the browser, `cathode://` or plain YouTube ones, and files to play.
fn open_targets(targets: &[String]) {
    for target in targets {
        log::info!("asked to open {target}");
        if is_link(target) {
            nav::open_link(target);
        } else {
            nav::open_file(target.into());
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--install-desktop-entry") {
        #[cfg(target_os = "linux")]
        return match desktop::install() {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("Could not install the desktop entry: {error}");
                ExitCode::FAILURE
            }
        };
        #[cfg(not(target_os = "linux"))]
        {
            eprintln!("--install-desktop-entry only works on Linux");
            return ExitCode::FAILURE;
        }
    }
    let arguments = match parse_arguments(rune::extra_args()) {
        Ok(arguments) => arguments,
        Err(error) => {
            eprintln!("{error}");
            return ExitCode::FAILURE;
        }
    };
    if let Err(error) = paths::set_profile(arguments.profile.clone()) {
        eprintln!("{error}");
        return ExitCode::FAILURE;
    }

    // If one is running already, it is told what to open and this one is done.
    if instance::send(&arguments.targets) {
        return ExitCode::SUCCESS;
    }
    log::init();
    log::info!("arguments: {:?}", &args[1..]);

    // Only one Cathode per profile. This also catches two launching at the same moment.
    let primary = match instance::acquire() {
        Ok(instance::Role::Primary(primary)) => primary,
        Ok(instance::Role::Secondary) => {
            return if instance::send_waiting(&arguments.targets) {
                ExitCode::SUCCESS
            } else {
                eprintln!("Cathode is already running but does not answer");
                ExitCode::FAILURE
            };
        }
        Err(error) => {
            eprintln!("Could not check for a running Cathode: {error}");
            return ExitCode::FAILURE;
        }
    };

    rune::set_app_id(APP_ID);
    clock::use_system_names();
    let targets = arguments.targets;
    let spec = AppSpec {
        min_size: Some((420.0, 360.0)),
        setup: Some(app::setup),
        poll: Some(app::poll),
        ..AppSpec::new(
            "Cathode",
            (1100.0, 720.0),
            || unreachable!("the state is given to the app"),
            view::main,
        )
    };
    Rune::new_with(spec, move || {
        ui::build();
        app::App::new(move || start(primary, &targets))
    })
    .on_key_capture(view::key)
    .on_window_event(view::window_event)
    .on_close_request(view::closing)
    .run();
    ExitCode::SUCCESS
}
