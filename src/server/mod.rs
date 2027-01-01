// src/server/mod.rs
// A minimal xpra server: it shows the windows of one application, over ssh, and nothing else.
mod client;
mod clipboard;
mod cursor;
mod encode;
mod icon;
mod key;
mod peer;
mod screen;
mod server;
mod session;
mod shape;
mod video;
mod window;
mod wm;

use std::path::Path;

use log::{LevelFilter, Log, Metadata, Record, error};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const USAGE: &str = "usage:
  xpra start :DISPLAY [--xvfb=PATH] [--] COMMAND [ARGUMENT...]
  xpra _proxy [DISPLAY]

`start` runs COMMAND when the first client connects, to draw for the resolution of its screen,
until it exits, and exits with its status.
Without --xvfb it uses the Xvfb beside xpra, or else the one on $PATH.
Connect to it with: xpra --remote-xpra=PATH/TO/xpra ssh://HOST/DISPLAY
Set XPRA_DEBUG=1 for a detailed log.";

struct Logger;

impl Log for Logger {
    fn enabled(&self, _: &Metadata) -> bool {
        true
    }
    fn log(&self, record: &Record) {
        // x11rb logs every request it sends at the levels below info
        if record.level() <= LevelFilter::Info || record.target().starts_with("xpra") {
            eprintln!("{} {}", record.level(), record.args());
        }
    }
    fn flush(&self) {}
}

#[derive(Debug, PartialEq)]
enum Action {
    Start { display: u32, xvfb: Option<String>, command: Vec<String> },
    Proxy { display: Option<u32> },
}

fn parse_display(arg: &str) -> Option<u32> {
    arg.strip_prefix(':').unwrap_or(arg).parse().ok()
}

fn parse(args: &[String]) -> Option<Action> {
    let (action, mut rest) = args.split_first()?;
    match action.as_str() {
        "_proxy" => match rest {
            [] => Some(Action::Proxy { display: None }),
            [display] => Some(Action::Proxy { display: Some(parse_display(display)?) }),
            _ => None,
        },
        "start" => {
            let display = parse_display(rest.first()?)?;
            rest = &rest[1..];
            let mut xvfb = None;
            while let Some(option) = rest.first().filter(|arg| arg.starts_with("--")) {
                rest = &rest[1..];
                if option == "--" {
                    break;
                }
                xvfb = Some(option.strip_prefix("--xvfb=")?.to_string());
            }
            let command = rest.to_vec();
            (!command.is_empty()).then_some(Action::Start { display, xvfb, command })
        }
        _ => None,
    }
}

// The one shipped in the same directory, or else whichever is on the PATH.
fn find_xvfb(program: &Path) -> String {
    let beside = program.with_file_name("Xvfb");
    if beside.is_file() { beside.display().to_string() } else { "Xvfb".into() }
}

/// Runs the server, which has its own options and its own log: standard output carries the protocol.
/// Returns its exit status, or nothing if this command line is for the client.
pub fn main(args: &[String]) -> Option<i32> {
    if !matches!(args.first()?.as_str(), "start" | "_proxy") {
        return None;
    }
    let debug = std::env::var_os("XPRA_DEBUG").is_some();
    log::set_max_level(if debug { LevelFilter::Debug } else { LevelFilter::Info });
    let _ = log::set_logger(&Logger);
    let result = match parse(args) {
        Some(Action::Start { display, xvfb, command }) => {
            let xvfb = xvfb.unwrap_or_else(|| find_xvfb(&std::env::current_exe().unwrap_or_default()));
            server::run(display, &xvfb, &command)
        }
        Some(Action::Proxy { display }) => session::proxy(display).map(|()| 0),
        None => {
            eprintln!("{USAGE}");
            Ok(2)
        }
    };
    Some(result.unwrap_or_else(|e| {
        error!("{e}");
        1
    }))
}

#[cfg(test)]
mod tests {
    use super::{Action, find_xvfb, main, parse};

    fn args(line: &str) -> Option<Action> {
        parse(&line.split_whitespace().map(String::from).collect::<Vec<_>>())
    }

    #[test]
    fn any_other_command_line_is_for_the_client() {
        for line in ["", "ssh://host/7", "--help", "host:10000", "--ssh=ssh ssh://host/start"] {
            assert_eq!(main(&line.split_whitespace().map(String::from).collect::<Vec<_>>()), None, "{line}");
        }
    }

    #[test]
    fn start_takes_a_display_and_a_command() {
        let command = |words: &[&str]| words.iter().map(|w| w.to_string()).collect::<Vec<_>>();
        assert_eq!(args("start :7 xterm -e vim"), Some(Action::Start {
            display: 7, xvfb: None, command: command(&["xterm", "-e", "vim"]),
        }));
        assert_eq!(args("start :7 --xvfb=/opt/Xvfb -- xterm"), Some(Action::Start {
            display: 7, xvfb: Some("/opt/Xvfb".into()), command: command(&["xterm"]),
        }));
        assert_eq!(args("start :7"), None);
        assert_eq!(args("start xterm"), None);
        assert_eq!(args("start :7 --unknown xterm"), None);
    }

    #[test]
    fn the_xvfb_beside_the_program_comes_first() {
        let dir = std::env::temp_dir().join(format!("xpra-server-test-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let program = dir.join("xpra");
        assert_eq!(find_xvfb(&program), "Xvfb");
        std::fs::write(dir.join("Xvfb"), "").unwrap();
        let found = find_xvfb(&program);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(found, dir.join("Xvfb").display().to_string());
    }

    #[test]
    fn the_proxy_takes_the_display_with_or_without_the_colon() {
        assert_eq!(args("_proxy"), Some(Action::Proxy { display: None }));
        assert_eq!(args("_proxy 7"), Some(Action::Proxy { display: Some(7) }));
        assert_eq!(args("_proxy :7"), Some(Action::Proxy { display: Some(7) }));
        assert_eq!(args("_proxy x"), None);
    }
}
