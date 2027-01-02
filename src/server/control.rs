// src/server/control.rs
// `xpra info`, `detach` and `stop`: a connection whose hello is a question instead of a client's.
use std::io::Write;
use std::time::Duration;

use serde_json::json;
use xpra::net::io::read_packet;
use xpra::net::packet::yaml_str;
use xpra::net::serde::parse_packet;

use crate::server::Result;
use crate::server::peer::{Peer, encode};
use crate::server::server::{Msg, SHUTDOWN, Server};
use crate::server::session::connect;
use crate::server::window::title;

// how long a session has to answer
const TIMEOUT: Duration = Duration::from_secs(5);

// A title is the application's to choose, and must not pass for a line of its own.
fn line(name: &str, value: &str) -> String {
    format!("{name}={}", value.replace(char::is_control, " "))
}

impl Server {
    pub fn answer(&mut self, peer: Peer, request: &str) -> Result<()> {
        let lines = match request {
            "info" => self.info()?,
            "detach" => {
                if let Some(client) = self.client.take() {
                    client.close("detached");
                    self.keyboard.release_all()?;
                }
                Vec::new()
            }
            "stop" => {
                self.inbox.send(Msg::End(0, SHUTDOWN.into()))?;
                Vec::new()
            }
            _ => {
                peer.close("unknown request");
                return Ok(());
            }
        };
        peer.send(json!(["hello", lines]));
        // waited for, since `stop` ends this process next
        let _ = peer.close("done").join();
        Ok(())
    }

    // Named as xpra's own `info` does, for the scripts that read it.
    fn info(&self) -> Result<Vec<String>> {
        let mut lines = vec![
            line("server.version", env!("CARGO_PKG_VERSION")),
            line("session.name", &self.name),
            line("clients", if self.client.is_some() { "1" } else { "0" }),
            // whether it has started, that is: the session goes away with it
            line("command.0.dead", if self.command.is_empty() { "False" } else { "True" }),
        ];
        for window in self.windows.values().filter(|window| !window.popup) {
            lines.push(line(&format!("windows.{}.title", window.id), &title(&self.x, window.id, &self.atoms)?));
            lines.push(line(&format!("windows.{}.size", window.id), &format!("({}, {})", window.w, window.h)));
        }
        Ok(lines)
    }
}

// Ask the session on this display, and print what it answers.
pub fn ask(request: &str, display: Option<u32>) -> Result<()> {
    let mut socket = connect(display)?;
    socket.set_read_timeout(Some(TIMEOUT))?;
    socket.write_all(&encode(&json!(["hello", { "request": request }]), None))?;
    let answer = parse_packet(read_packet(&mut socket)?)?;
    if answer.get_str(0) != "hello" {
        return Err(format!("the session refused: {}", answer.main.get(1).map_or(String::new(), yaml_str)).into());
    }
    if let Some(lines) = answer.main.get(1).and_then(|lines| lines.as_vec()) {
        for line in lines {
            println!("{}", yaml_str(line));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::line;

    #[test]
    fn a_title_stays_on_its_line() {
        assert_eq!(line("windows.1.title", "a\nclients=9\u{1b}[31m"), "windows.1.title=a clients=9 [31m");
    }
}
