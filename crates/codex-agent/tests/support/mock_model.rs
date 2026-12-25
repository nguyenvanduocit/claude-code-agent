//! A model provider on loopback that speaks just enough of the Responses API.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

pub struct MockModel {
    pub url: String,
    /// The path of every request received.
    pub paths: Arc<Mutex<Vec<String>>>,
}

/// `command` makes the first reply a call to `exec_command`.
pub fn start(command: bool) -> std::io::Result<MockModel> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let url = format!("http://{}/v1", listener.local_addr()?);
    let paths = Arc::new(Mutex::new(Vec::new()));
    let seen = paths.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().map_while(Result::ok) {
            let seen = seen.clone();
            std::thread::spawn(move || {
                if let Err(error) = serve(stream, command, &seen) {
                    eprintln!("mock model: {error}");
                }
            });
        }
    });
    Ok(MockModel { url, paths })
}

fn serve(mut stream: TcpStream, command: bool, seen: &Mutex<Vec<String>>) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut head = String::new();
    reader.read_line(&mut head)?;
    let mut words = head.split(' ');
    let (method, path) = (words.next().unwrap_or_default().to_owned(), words.next().unwrap_or_default().to_owned());
    let mut length = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 || line.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    seen.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(format!("{method} {path}"));
    if method != "POST" || !path.ends_with("/responses") {
        return stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    }
    let call = command && !String::from_utf8_lossy(&body).contains("function_call_output");
    let mut reply = String::from("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n");
    for event in events(call) {
        let kind = event["type"].as_str().unwrap_or_default();
        reply.push_str(&format!("event: {kind}\ndata: {event}\n\n"));
    }
    stream.write_all(reply.as_bytes())
}

fn events(call: bool) -> Vec<Value> {
    let created = json!({ "type": "response.created", "response": { "id": "resp-1" } });
    let usage = json!({
        "input_tokens": 0, "input_tokens_details": null,
        "output_tokens": 0, "output_tokens_details": null, "total_tokens": 0,
    });
    let completed = json!({ "type": "response.completed", "response": { "id": "resp-1", "usage": usage } });
    if call {
        let arguments = json!({ "cmd": "printf %s \"$CODEX_AGENT_SCOPE\" > probe.txt" }).to_string();
        let item = json!({ "type": "function_call", "call_id": "call-1", "name": "exec_command", "arguments": arguments });
        return vec![created, json!({ "type": "response.output_item.done", "item": item }), completed];
    }
    let message = |text: &str| {
        json!({ "type": "message", "role": "assistant", "id": "msg-1", "content": [{ "type": "output_text", "text": text }] })
    };
    vec![
        created,
        json!({ "type": "response.output_item.added", "item": message("") }),
        json!({ "type": "response.output_text.delta", "delta": "done" }),
        json!({ "type": "response.output_item.done", "item": message("done") }),
        completed,
    ]
}
