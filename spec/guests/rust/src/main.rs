// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Connects to its first argument, an IP address, on the port in its second,
// with `TcpStream::connect_timeout`, and prints "connected", or "not
// connected: " and the kind of the error (and exits 1). Through wasi-libc a
// connect with a timeout starts the connect, polls it once, and takes a
// "not yet" as a connection in progress.
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let at: SocketAddr = match format!("{}:{}", args.get(1).map_or("", |a| a), args.get(2).map_or("", |a| a)).parse() {
        Ok(at) => at,
        Err(error) => {
            println!("not an address: {error}");
            std::process::exit(2);
        }
    };
    match TcpStream::connect_timeout(&at, Duration::from_secs(5)) {
        Ok(_) => println!("connected"),
        Err(error) => {
            println!("not connected: {}", error.kind());
            std::process::exit(1);
        }
    }
}
