//! Bounded JSON requests to the loopback Responses endpoint.
use serde_json::Value;
use tokio::{io::AsyncReadExt, net::TcpStream};

pub(super) async fn read_json_request(socket: &mut TcpStream) -> Value {
    const LIMIT: usize = 1_000_000;
    const END: &[u8] = b"\r\n\r\n";
    let mut bytes = Vec::new();
    let header_end = loop {
        let mut chunk = [0; 4096];
        let read = socket.read(&mut chunk).await.expect("request bytes");
        assert!(read > 0, "request ended before headers");
        // Keep just enough overlap to detect a delimiter split across reads.
        let start = bytes.len().saturating_sub(END.len() - 1);
        bytes.extend_from_slice(&chunk[..read]);
        assert!(bytes.len() < LIMIT, "unbounded request headers");
        if let Some(offset) = bytes[start..]
            .windows(END.len())
            .position(|window| window == END)
        {
            break start + offset + END.len();
        }
    };
    let headers = std::str::from_utf8(&bytes[..header_end]).expect("UTF-8 HTTP headers");
    assert!(
        headers.starts_with("POST /responses HTTP/1.1"),
        "expected Responses POST"
    );
    let length = headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().expect("content length"))
        })
        .expect("content length header");
    assert!(length < LIMIT, "unbounded request body");
    while bytes.len() < header_end + length {
        let mut chunk = [0; 4096];
        let read = socket.read(&mut chunk).await.expect("request body");
        assert!(read > 0, "truncated request body");
        bytes.extend_from_slice(&chunk[..read]);
    }
    serde_json::from_slice(&bytes[header_end..header_end + length]).expect("Responses JSON")
}
