//! Dictation against a local server that answers with frames recorded from the real service.
use claude_code_agent::dictation::{self, AccessToken, DictationError, DictationOptions, Transcript};
use futures_util::SinkExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_stream::StreamExt;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

/// Serve one connection: check the request, collect audio until `CloseStream`, then send `frames`.
async fn server(frames: &'static [&'static str]) -> (DictationOptions, tokio::task::JoinHandle<Vec<u8>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut options = DictationOptions::new("vi");
    options.base_url = format!("ws://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        #[allow(clippy::result_large_err)] // the callback's type is tungstenite's
        let check = |request: &Request, response: Response| {
            assert_eq!(
                request.uri().to_string(),
                "/api/ws/speech_to_text/voice_stream?encoding=linear16&sample_rate=16000&channels=1&language=vi&forward_interims=typed"
            );
            assert_eq!(request.headers()["authorization"], "Bearer secret");
            assert!(request.headers()["user-agent"].to_str().unwrap().starts_with("claude-code-agent/"));
            Ok(response)
        };
        let mut socket = tokio_tungstenite::accept_hdr_async(stream, check).await.unwrap();
        let mut audio = vec![];
        while let Some(Ok(message)) = socket.next().await {
            match message {
                Message::Binary(pcm) => audio.extend_from_slice(&pcm),
                Message::Text(text) if text.contains("CloseStream") => break,
                other => panic!("unexpected {other:?}"),
            }
        }
        for frame in frames {
            socket.send(Message::text(*frame)).await.unwrap();
        }
        let _ = socket.close(None).await;
        audio
    });
    (options, task)
}

async fn dictate(options: DictationOptions) -> Vec<Result<Transcript, DictationError>> {
    let (audio, mut transcripts) = dictation::connect(&AccessToken::new("secret"), options).await.unwrap();
    audio.send([1, 2]).unwrap();
    audio.send([3, 4]).unwrap();
    audio.finish();
    let mut all = vec![];
    while let Some(transcript) = transcripts.next().await {
        all.push(transcript);
    }
    all
}

#[tokio::test]
async fn interim_text_becomes_final_once() {
    let (options, server) = server(&[
        r#"{"type": "TranscriptInterim", "data": "H\u00e3y"}"#,
        r#"{"type": "SomethingNew"}"#,
        r#"{"type": "TranscriptInterim", "data": "H\u00e3y ch\u1ea1y"}"#,
        r#"{"type": "TranscriptText", "data": "H\u00e3y ch\u1ea1y."}"#,
        r#"{"type": "TranscriptEndpoint"}"#,
        r#"{"type": "TranscriptStreamEnd", "outcome": "ok", "complete": true}"#,
    ])
    .await;
    let got: Vec<_> = dictate(options).await.into_iter().map(Result::unwrap).collect();
    assert_eq!(
        got,
        [
            Transcript::Interim("Hãy".into()),
            Transcript::Interim("Hãy chạy".into()),
            Transcript::Interim("Hãy chạy.".into()),
            Transcript::Final("Hãy chạy.".into()),
        ]
    );
    assert_eq!(server.await.unwrap(), [1, 2, 3, 4]);
}

#[tokio::test]
async fn an_unfinished_stream_is_an_error() {
    let (options, _server) = server(&[r#"{"type": "TranscriptInterim", "data": "H\u00e3y"}"#]).await;
    let got = dictate(options).await;
    assert!(matches!(&got[..], [Ok(Transcript::Interim(_)), Err(DictationError::Incomplete(_))]), "{got:?}");
}

#[tokio::test]
async fn a_service_error_is_reported() {
    let (options, _server) = server(&[r#"{"type": "TranscriptError", "error_code": 7, "description": "busy"}"#]).await;
    let got = dictate(options).await;
    assert!(matches!(&got[..], [Err(DictationError::Service { message, .. })] if message == "busy"), "{got:?}");
}

#[tokio::test]
async fn the_token_is_not_sent_unencrypted() {
    for url in ["ws://example.com", "ws://127.0.0.1.example.com", "http://localhost", "example.com", ""] {
        let mut options = DictationOptions::new("en");
        options.base_url = url.into();
        let error = dictation::connect(&AccessToken::new("secret"), options).await.unwrap_err();
        assert!(matches!(error, DictationError::InvalidUrl), "{url}: {error:?}");
    }
}

#[tokio::test]
async fn a_refused_login_reports_the_reason() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut options = DictationOptions::new("en");
    options.base_url = format!("ws://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = stream.read(&mut [0; 4096]).await.unwrap();
        let body = r#"{"type":"error","error":{"type":"authentication_error","message":"Invalid bearer token"}}"#;
        let head = format!("HTTP/1.1 401 Unauthorized\r\ncontent-length: {}\r\n\r\n", body.len());
        stream.write_all((head + body).as_bytes()).await.unwrap();
    });
    let error = dictation::connect(&AccessToken::new("secret"), options).await.unwrap_err();
    assert!(
        matches!(&error, DictationError::Refused { status: 401, message } if message == "Invalid bearer token"),
        "{error:?}"
    );
}
