// src/server/peer.rs
// One client connection. Both directions have a thread of their own, so that a client that stops
// reading never holds up the session.
use std::io::BufReader;
use std::io::Write;
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{Sender, channel};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use log::debug;
use serde_json::{Value, json};
use xpra::net::io::{frame_packet, read_packet};
use xpra::net::serde::parse_packet;

use crate::server::server::Msg;

// how long a client that is being disconnected has to take what was already on its way
const GOODBYE: Duration = Duration::from_secs(1);

pub fn encode(packet: &Value, chunk: Option<(u8, &[u8])>) -> Vec<u8> {
    frame_packet(packet.to_string().as_bytes(), chunk)
}

pub struct Peer {
    pub id: u64,
    pub out: Sender<Vec<u8>>,
    stream: UnixStream,
    writer: JoinHandle<()>,
}

impl Peer {
    pub fn new(id: u64, stream: UnixStream, inbox: Sender<Msg>) -> std::io::Result<Peer> {
        let (out, queue) = channel::<Vec<u8>>();
        let mut writing = stream.try_clone()?;
        let writer = thread::spawn(move || {
            for data in queue {
                if let Err(e) = writing.write_all(&data) {
                    debug!("client {id}: {e}");
                    break;
                }
            }
            let _ = writing.shutdown(Shutdown::Both);
        });
        let mut reading = BufReader::new(stream.try_clone()?);
        thread::spawn(move || {
            loop {
                match read_packet(&mut reading).and_then(parse_packet) {
                    Ok(packet) if packet.len() > 0 => {
                        if inbox.send(Msg::Packet(id, packet)).is_err() {
                            return;
                        }
                    }
                    Ok(_) => {}
                    Err(e) => {
                        debug!("client {id}: {e}");
                        break;
                    }
                }
            }
            let _ = inbox.send(Msg::Gone(id));
        });
        Ok(Peer { id, out, stream, writer })
    }

    pub fn send(&self, packet: Value) {
        // fails only when the writer is gone, and then the reader reports it
        let _ = self.out.send(encode(&packet, None));
    }

    // Tell the client why, then hang up. The thread it returns ends when that is done.
    pub fn close(self, reason: &str) -> JoinHandle<()> {
        self.send(json!(["connection-close", reason]));
        let Peer { out, stream, writer, .. } = self;
        drop(out);
        thread::spawn(move || {
            thread::sleep(GOODBYE);
            let _ = stream.shutdown(Shutdown::Both);
        });
        writer
    }
}
