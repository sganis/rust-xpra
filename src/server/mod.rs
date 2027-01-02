// src/server/mod.rs
// A minimal xpra server: it shows the windows of one application, over ssh, and nothing else.
mod client;
mod clipboard;
mod control;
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
  xpra start [:DISPLAY] [--xvfb=PATH] [--session-name=NAME] [--displayfd=FD] [--timeout=SECONDS]
             [--] COMMAND [ARGUMENT...]
  xpra info|detach|stop [DISPLAY]
  xpra list
  xpra _proxy [DISPLAY]

`start` runs COMMAND when the first client connects, to draw for the resolution of its screen,
until it exits and its windows are gone, and exits with its status.
Without a DISPLAY it takes a free one, which it writes to --displayfd once it takes connections.
Without --xvfb it uses the Xvfb beside xpra, or else the one on $PATH.
A COMMAND that goes to the background has 60 seconds to open a window, or those of --timeout.
`detach` disconnects the client and leaves the application running; `stop` ends both.
Connect to it with: xpra --remote-xpra=PATH/TO/xpra ssh://HOST/DISPLAY
Set XPRA_DEBUG=1 for a detailed log, and XPRA_EXACT_TEXT=1 to keep text exact while it scrolls too,
which is slower.";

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

#[derive(Debug, Default, PartialEq)]
pub struct Start {
    display: Option<u32>,
    xvfb: Option<String>,
    // what the client shows the session as
    name: String,
    displayfd: Option<i32>,
    // for the first window, in seconds
    timeout: Option<u64>,
    command: Vec<String>,
}

#[derive(Debug, PartialEq)]
enum Action {
    Start(Start),
    Ask { request: String, display: Option<u32> },
    List,
    Proxy { display: Option<u32> },
}

fn parse_display(arg: &str) -> Option<u32> {
    arg.strip_prefix(':').unwrap_or(arg).parse().ok()
}

fn parse(args: &[String]) -> Option<Action> {
    let (action, mut rest) = args.split_first()?;
    match action.as_str() {
        "_proxy" | "info" | "detach" | "stop" => {
            let display = match rest {
                [] => None,
                [display] => Some(parse_display(display)?),
                _ => return None,
            };
            Some(match action.as_str() {
                "_proxy" => Action::Proxy { display },
                request => Action::Ask { request: request.to_string(), display },
            })
        }
        "list" => rest.is_empty().then_some(Action::List),
        "start" => {
            let mut start = Start { display: rest.first().and_then(|arg| parse_display(arg)), ..Default::default() };
            if start.display.is_some() {
                rest = &rest[1..];
            }
            while let Some(option) = rest.first().filter(|arg| arg.starts_with("--")) {
                rest = &rest[1..];
                if option == "--" {
                    break;
                }
                match option.split_once('=')? {
                    ("--xvfb", path) => start.xvfb = Some(path.to_string()),
                    ("--session-name", name) => start.name = name.to_string(),
                    ("--timeout", seconds) => start.timeout = Some(seconds.parse().ok()?),
                    ("--displayfd", fd) => start.displayfd = Some(fd.parse().ok().filter(|fd| *fd > 2)?),
                    _ => return None,
                }
            }
            start.command = rest.to_vec();
            (!rest.is_empty() && !rest[0].starts_with(':')).then_some(Action::Start(start))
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
    if !matches!(args.first()?.as_str(), "start" | "info" | "detach" | "stop" | "list" | "_proxy") {
        return None;
    }
    let debug = std::env::var_os("XPRA_DEBUG").is_some();
    log::set_max_level(if debug { LevelFilter::Debug } else { LevelFilter::Info });
    let _ = log::set_logger(&Logger);
    let result = match parse(args) {
        Some(Action::Start(start)) => {
            let xvfb = start.xvfb.clone().unwrap_or_else(|| find_xvfb(&std::env::current_exe().unwrap_or_default()));
            server::run(start, &xvfb)
        }
        Some(Action::Proxy { display }) => session::proxy(display).map(|()| 0),
        Some(Action::Ask { request, display }) => control::ask(&request, display).map(|()| 0),
        Some(Action::List) => {
            for (display, _) in session::live() {
                println!(":{display}");
            }
            Ok(0)
        }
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
    use super::{Action, Start, find_xvfb, main, parse};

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
        assert_eq!(args("start :7 xterm -e vim"), Some(Action::Start(Start {
            display: Some(7), command: command(&["xterm", "-e", "vim"]), ..Default::default()
        })));
        assert_eq!(args("start --xvfb=/opt/Xvfb --session-name=x=y --displayfd=5 -- xterm"), Some(Action::Start(Start {
            xvfb: Some("/opt/Xvfb".into()), name: "x=y".into(), displayfd: Some(5), command: command(&["xterm"]),
            ..Default::default()
        })));
        assert_eq!(args("start --timeout=20 xterm"), Some(Action::Start(Start {
            timeout: Some(20), command: command(&["xterm"]), ..Default::default()
        })));
        assert_eq!(args("start :7"), None);
        assert_eq!(args("start"), None);
        assert_eq!(args("start :x xterm"), None);
        assert_eq!(args("start :7 --displayfd=1 xterm"), None);
        assert_eq!(args("start :7 --timeout=long xterm"), None);
        assert_eq!(args("start :7 --unknown xterm"), None);
        assert_eq!(args("start :7 --unknown=1 xterm"), None);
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

    #[test]
    fn a_question_is_for_one_session_and_the_list_for_all() {
        assert_eq!(args("stop :7"), Some(Action::Ask { request: "stop".into(), display: Some(7) }));
        assert_eq!(args("info"), Some(Action::Ask { request: "info".into(), display: None }));
        assert_eq!(args("info :7 :8"), None);
        assert_eq!(args("list"), Some(Action::List));
        assert_eq!(args("list :7"), None);
    }
}
