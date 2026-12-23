//! A small HTTP/1.1 server for the unit tests of the client crates.
//!
//! The crates include this file under `cfg(test)`. The shared test-support
//! crate cannot hold it, because that crate depends on them.

use std::io::{BufReader, Write as _};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use jj_tandem_protocol::hex::to_hex;
use jj_tandem_protocol::wire;

pub struct Request {
    pub method: String,
    pub path: String,
    pub body: Vec<u8>,
}

pub struct Reply {
    pub status: u16,
    pub headers: Vec<(&'static str, String)>,
    pub body: Vec<u8>,
}

impl Reply {
    pub fn new(status: u16, body: Vec<u8>) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body,
        }
    }

    pub fn json(body: &impl serde::Serialize) -> Self {
        Self {
            headers: vec![("Content-Type", "application/json".to_string())],
            ..Self::new(200, serde_json::to_vec(body).unwrap())
        }
    }
}

type Handler = dyn Fn(Request) -> Reply + Send + Sync;

/// Answers each request with what the handler returns, until it is dropped.
pub struct MockServer {
    pub addr: String,
    stop: Arc<AtomicBool>,
    acceptor: Option<std::thread::JoinHandle<()>>,
    connections: Arc<Mutex<Vec<TcpStream>>>,
}

impl MockServer {
    pub fn start(handler: impl Fn(Request) -> Reply + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let stop = Arc::new(AtomicBool::new(false));
        let connections = Arc::new(Mutex::new(Vec::new()));
        let handler: Arc<Handler> = Arc::new(handler);
        let acceptor = std::thread::spawn({
            let (stop, connections) = (stop.clone(), connections.clone());
            move || {
                for stream in listener.incoming() {
                    if stop.load(Ordering::SeqCst) {
                        return;
                    }
                    let Ok(stream) = stream else { return };
                    connections
                        .lock()
                        .unwrap()
                        .push(stream.try_clone().unwrap());
                    let handler = handler.clone();
                    std::thread::spawn(move || serve(stream, &*handler));
                }
            }
        });
        Self {
            addr,
            stop,
            acceptor: Some(acceptor),
            connections,
        }
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Wakes the acceptor out of `accept`.
        if TcpStream::connect(&self.addr).is_ok() {
            if let Some(acceptor) = self.acceptor.take() {
                let _ = acceptor.join();
            }
        }
        for connection in self.connections.lock().unwrap().drain(..) {
            let _ = connection.shutdown(Shutdown::Both);
        }
    }
}

fn serve(mut stream: TcpStream, handler: &Handler) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    while let Some(request) = read_request(&mut reader) {
        let reply = handler(request);
        let mut head = format!(
            "HTTP/1.1 {} Status\r\nContent-Length: {}\r\n",
            reply.status,
            reply.body.len()
        );
        for (name, value) in &reply.headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str("\r\n");
        // One write: a second small one would wait for a delayed ACK.
        let response = [head.as_bytes(), &reply.body].concat();
        if stream.write_all(&response).is_err() {
            return;
        }
    }
}

fn read_request(reader: &mut impl std::io::BufRead) -> Option<Request> {
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let mut parts = line.split_whitespace();
    let (method, path) = (parts.next()?.to_string(), parts.next()?.to_string());
    let mut len = 0;
    loop {
        let mut header = String::new();
        reader.read_line(&mut header).ok()?;
        let Some((name, value)) = header.trim_end().split_once(':') else {
            break;
        };
        if name.eq_ignore_ascii_case("content-length") {
            len = value.trim().parse().ok()?;
        }
    }
    let mut body = vec![0; len];
    reader.read_exact(&mut body).ok()?;
    Some(Request { method, path, body })
}

/// What `/api/info` says about an empty repository.
pub fn repo_info(capabilities: &[&str]) -> wire::RepoInfoBody {
    wire::RepoInfoBody {
        protocol_major: wire::PROTOCOL_MAJOR,
        protocol_minor: wire::PROTOCOL_MINOR,
        tandem_version: "test".to_string(),
        backend_name: wire::BACKEND_NAME.to_string(),
        op_store_name: wire::OP_STORE_NAME.to_string(),
        commit_id_length: 20,
        change_id_length: 16,
        root_commit_id: to_hex(&[0; 20]),
        root_change_id: to_hex(&[0; 16]),
        empty_tree_id: to_hex(&[1; 20]),
        root_operation_id: to_hex(&[0; 64]),
        capabilities: capabilities.iter().map(|name| name.to_string()).collect(),
    }
}
