//! A separate process for exercising kernel-authenticated socket ancestry.
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args().collect();
    let mut socket = UnixStream::connect(&args[1])?;
    let mut reader = BufReader::new(socket.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?; // Hello
    for request in std::fs::read_to_string(&args[2])?.lines() {
        writeln!(socket, "{request}")?;
        loop {
            line.clear();
            if reader.read_line(&mut line)? == 0 {
                return Err("engine disconnected without a response".into());
            }
            let value: serde_json::Value = serde_json::from_str(&line)?;
            if value.get("request_id").is_some_and(|id| !id.is_null()) {
                print!("{line}");
                break;
            }
        }
    }
    Ok(())
}
