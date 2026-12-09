use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

fn handle(
    mut connection: TcpStream,
    alias: &str,
    credential: &str,
    hold: &AtomicBool,
) -> std::io::Result<()> {
    let mut read = BufReader::new(&connection);
    let mut lines = (&mut read).lines();
    let request = lines.next().transpose()?.unwrap_or_default();
    let mut authenticated = false;
    let mut content_length = 0;
    for line in lines.take(64) {
        let line = line?;
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("authorization") {
                authenticated = value.trim().strip_prefix("Bearer ") == Some(credential);
            } else if name.eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap_or(0);
            }
        }
    }
    if content_length > 65_536 {
        return write!(
            connection,
            "HTTP/1.1 413 Content Too Large\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
    }
    read.read_exact(&mut vec![0; content_length])?;
    if !authenticated {
        return write!(
            connection,
            "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
    }
    if request.starts_with("POST /v1/chat/completions ") {
        let event = |content| {
            format!(
                "data: {{\"id\":\"fixture\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"{alias}\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"{content}\"}}}}]}}\n\n"
            )
        };
        let first = event("before-restart");
        let last = event("after-restart")
            + &format!(
                "data: {{\"id\":\"fixture\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"{alias}\",\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}],\"usage\":{{\"prompt_tokens\":12,\"completion_tokens\":7,\"total_tokens\":19}}}}\n\ndata: [DONE]\n\n"
            );
        write!(
            connection,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{first}",
            first.len() + last.len()
        )?;
        let deadline = Instant::now() + Duration::from_secs(75);
        while hold.load(Ordering::Acquire) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        if !hold.load(Ordering::Acquire) {
            connection.write_all(last.as_bytes())?;
        }
        return Ok(());
    }
    let (status, content_type, body) = if request.starts_with("GET /health ") {
        ("200 OK", "application/json", "{\"status\":\"ok\"}".into())
    } else if request.starts_with("GET /v1/models ") {
        (
            "200 OK",
            "application/json",
            format!("{{\"data\":[{{\"id\":\"{alias}\"}}]}}"),
        )
    } else if request.starts_with("GET /metrics ") {
        (
            "200 OK",
            "text/plain",
            "llamacpp:requests_processing 0\nllamacpp:requests_deferred 0\n".into(),
        )
    } else if request.starts_with("POST /fixture/hold ")
        || request.starts_with("POST /fixture/release ")
    {
        hold.store(
            request.starts_with("POST /fixture/hold "),
            Ordering::Release,
        );
        ("204 No Content", "text/plain", String::new())
    } else {
        ("404 Not Found", "text/plain", String::new())
    };
    write!(
        connection,
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn main() -> std::io::Result<()> {
    assert!(!fs::read("/models/model.gguf")?.is_empty());
    let credential = Arc::new(fs::read_to_string("/run/secrets/ai-box-api-key")?);
    let args: Vec<_> = std::env::args().skip(1).collect();
    let alias = Arc::new(
        args.windows(2)
            .find(|pair| pair[0] == "--alias")
            .expect("fixture alias")[1]
            .clone(),
    );
    assert!(
        alias
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
    );
    let hold = Arc::new(AtomicBool::new(false));
    let listener = TcpListener::bind("0.0.0.0:8080")?;
    for connection in listener.incoming() {
        let (credential, alias, hold) = (credential.clone(), alias.clone(), hold.clone());
        let connection = connection?;
        connection.set_read_timeout(Some(Duration::from_secs(4)))?;
        connection.set_write_timeout(Some(Duration::from_secs(8)))?;
        thread::spawn(move || {
            let _ = handle(connection, &alias, credential.trim(), &hold);
        });
    }
    Ok(())
}
