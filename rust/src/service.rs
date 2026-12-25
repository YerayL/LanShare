//! One listener per share. Dropping the owner stops accepting requests and
//! disconnects existing clients, including keep-alive and in-flight transfers.

use super::{handle_conn, Config, STACK_SIZE};
use std::io::{self, ErrorKind};
use std::net::{IpAddr, Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const MAX_CLIENTS: usize = 32;

pub(crate) struct Server {
    port: u16,
    stopping: Arc<AtomicBool>,
    acceptor: Option<JoinHandle<()>>,
}

impl Server {
    pub fn start(cfg: Arc<Config>, bind_addr: &str, port: u16, lan_only: bool) -> io::Result<Self> {
        // A Windows exclusion can cover an entire block of ports. On failure,
        // bind port zero on the same interface and keep this exact listener.
        let listener = TcpListener::bind((bind_addr, port)).or_else(|first| {
            if port == 0 {
                return Err(first);
            }
            TcpListener::bind((bind_addr, 0)).map_err(|fallback| {
                io::Error::new(
                    fallback.kind(),
                    format!(
                        "首选端口 {port} 绑定失败（{first}），自动分配端口也失败（{fallback}）"
                    ),
                )
            })
        })?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let stopping = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stopping);
        let acceptor = thread::Builder::new()
            .name("LanShare-listener".into())
            .spawn(move || listen(listener, cfg, lan_only, flag))?;
        Ok(Self {
            port,
            stopping,
            acceptor: Some(acceptor),
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Keep the command-line service alive until it is terminated.
    pub fn wait(mut self) {
        if let Some(acceptor) = self.acceptor.take() {
            let _ = acceptor.join();
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(acceptor) = self.acceptor.take() {
            self.stopping.store(true, Ordering::Release);
            acceptor.thread().unpark();
            // Join only the nonblocking accept loop so the port can be reused
            // immediately. Workers doing slow disk I/O never block the GUI.
            let _ = acceptor.join();
        }
    }
}

fn lan_peer(ip: IpAddr) -> bool {
    ip.is_loopback() || matches!(ip, IpAddr::V4(v4) if v4.is_private() || v4.is_link_local())
}

fn listen(listener: TcpListener, cfg: Arc<Config>, lan_only: bool, stopping: Arc<AtomicBool>) {
    // The worker owns the shutdown handle. Weak references let finished
    // connections close immediately, even if no new clients arrive.
    let mut clients: Vec<Weak<TcpStream>> = Vec::new();
    while !stopping.load(Ordering::Acquire) {
        let (stream, addr) = match listener.accept() {
            Ok(pair) => pair,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => {
                let ms = if e.kind() == ErrorKind::WouldBlock {
                    15
                } else {
                    100
                };
                thread::park_timeout(Duration::from_millis(ms));
                continue;
            }
        };
        if lan_only && !lan_peer(addr.ip()) {
            continue;
        }
        clients.retain(|client| client.strong_count() != 0);
        // Windows inherits the listener's nonblocking mode on accept.
        if clients.len() >= MAX_CLIENTS || stream.set_nonblocking(false).is_err() {
            continue;
        }
        let Ok(control) = stream.try_clone() else {
            continue;
        };
        let control = Arc::new(control);
        clients.push(Arc::downgrade(&control));
        let cfg = Arc::clone(&cfg);
        let _ = thread::Builder::new()
            .stack_size(STACK_SIZE)
            .spawn(move || {
                let _control = control;
                handle_conn(stream, cfg, addr.ip().to_string());
            });
    }
    for client in clients.into_iter().filter_map(|c| c.upgrade()) {
        let _ = client.shutdown(Shutdown::Both);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};

    const HOST: &str = "127.0.0.1";

    fn start(port: u16) -> Server {
        let cfg = Config {
            root: std::env::current_dir().unwrap(),
            single: None,
            direct_file: false,
            key: None,
            quiet: true,
            writable: false,
        };
        Server::start(Arc::new(cfg), HOST, port, true).unwrap()
    }

    #[test]
    fn busy_port_falls_back_and_restarts() {
        let first = start(0);
        let port = first.port();
        let second = start(port);
        assert_ne!(second.port(), 0);
        assert_ne!(second.port(), port);
        TcpStream::connect((HOST, second.port())).unwrap();
        drop(second);
        drop(first);
        assert_eq!(start(port).port(), port);
    }

    #[test]
    fn stop_disconnects_keep_alive_and_releases_listener() {
        let server = start(0);
        let port = server.port();
        let mut socket = TcpStream::connect((HOST, port)).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        write!(socket, "HEAD / HTTP/1.1\r\nHost: {HOST}:{port}\r\n\r\n").unwrap();
        let mut reader = BufReader::new(socket);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert!(line.starts_with("HTTP/1.1 200"), "{line}");
        loop {
            line.clear();
            assert_ne!(reader.read_line(&mut line).unwrap(), 0);
            if line == "\r\n" {
                break;
            }
        }
        drop(server);
        match reader.read(&mut [0u8]) {
            Ok(0) => {}
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted
                ) => {}
            other => panic!("client was not disconnected: {other:?}"),
        }
        drop(reader);
        assert_eq!(start(port).port(), port);
    }

    #[test]
    fn gui_is_limited_to_lan_and_loopback() {
        for ip in [
            "192.168.1.1",
            "10.0.0.5",
            "172.16.1.1",
            "169.254.1.2",
            HOST,
            "::1",
        ] {
            assert!(lan_peer(ip.parse().unwrap()));
        }
        for ip in ["172.32.1.1", "203.0.113.5", "2001:db8::1"] {
            assert!(!lan_peer(ip.parse().unwrap()));
        }
    }
}
