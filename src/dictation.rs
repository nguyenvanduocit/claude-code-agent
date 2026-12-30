//! Speech to text through the service behind Claude Code's voice dictation.
//!
//! **Private and unsupported.** Anthropic does not document this service for
//! other programs. It can change or refuse this SDK in any release, and whether
//! an account may use it this way is Anthropic's decision. The CLI offers a
//! host no dictation of its own, so this module talks to the service directly.
//!
//! The host records the sound; this module never opens a microphone. The
//! result is plain text: show it, let the user correct it, then send it as an
//! ordinary prompt.
//!
//! ```rust,no_run
//! use claude_code_agent::SessionOptions;
//! use claude_code_agent::dictation::{self, DictationOptions, Transcript};
//!
//! # async fn run(chunks: Vec<Vec<u8>>) -> anyhow::Result<()> {
//! let token = SessionOptions::default().auth().access_token().await?;
//! let (audio, mut transcripts) = dictation::connect(&token, DictationOptions::new("vi")).await?;
//! for chunk in chunks {
//!     audio.send(chunk)?; // 16 kHz mono, signed 16-bit little-endian
//! }
//! audio.finish();
//! while let Some(transcript) = transcripts.next().await {
//!     match transcript? {
//!         Transcript::Interim(text) => eprint!("\r{text}"),
//!         Transcript::Final(text) => println!("\r{text}"),
//!     }
//! }
//! # Ok(())
//! # }
//! ```
use std::fmt;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use futures_util::SinkExt;
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep_until, timeout};
use tokio_stream::StreamExt;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{HeaderValue, Uri, header};
use tokio_tungstenite::tungstenite::{self, Message};
use tokio_tungstenite::{Connector, MaybeTlsStream, WebSocketStream, connect_async_tls_with_config};

/// Samples per second of the audio the service is told to expect.
pub const SAMPLE_RATE: u32 = 16_000;

const BASE_URL: &str = "wss://api.anthropic.com";
const PATH: &str = "/api/ws/speech_to_text/voice_stream";
/// Names this SDK, not the CLI.
const USER_AGENT: &str = concat!("claude-code-agent/", env!("CARGO_PKG_VERSION"));
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a pause in the audio lasts before the connection is kept alive.
const KEEP_ALIVE: Duration = Duration::from_secs(5);
/// How long the service has to return the last words after the audio ended.
const FINISH_TIMEOUT: Duration = Duration::from_secs(10);

/// A claude.ai OAuth access token. `Debug` does not show it.
#[derive(Clone)]
pub struct AccessToken(String);

impl AccessToken {
    /// Wrap a token the host already has.
    pub fn new(token: impl Into<String>) -> Self {
        Self(token.into())
    }
}

impl fmt::Debug for AccessToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AccessToken(..)")
    }
}

/// What to transcribe and where.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct DictationOptions {
    /// Language code such as `en` or `vi`. The service treats it as a hint:
    /// it recognised Vietnamese sent as `en`, and does not reject a code it
    /// does not know.
    pub language: String,
    /// Origin of the service, `wss://api.anthropic.com` by default. The access
    /// token is sent to it, so an unencrypted `ws://` origin is accepted only
    /// on this machine (`localhost` or a loopback address).
    pub base_url: String,
}

impl DictationOptions {
    /// Transcribe `language` with the default service.
    pub fn new(language: impl Into<String>) -> Self {
        Self { language: language.into(), base_url: BASE_URL.into() }
    }

    fn url(&self) -> Result<String, DictationError> {
        let valid = |c: char| c.is_ascii_alphanumeric() || c == '-';
        if self.language.is_empty() || !self.language.chars().all(valid) {
            return Err(DictationError::InvalidLanguage(self.language.clone()));
        }
        // `forward_interims=typed`: interim text arrives as `TranscriptInterim`.
        // Without it only the final text arrives.
        Ok(format!(
            "{}{PATH}?encoding=linear16&sample_rate={SAMPLE_RATE}&channels=1&language={}&forward_interims=typed",
            self.base_url.trim_end_matches('/'),
            self.language,
        ))
    }
}

/// Text the service recognised.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Transcript {
    /// Everything recognised so far since the last [`Final`](Self::Final).
    /// Replaces the previous `Interim`.
    Interim(String),
    /// Finished text. Replaces the previous `Interim` and is not revised.
    Final(String),
}

/// Errors never include the access token, audio or recognised text.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum DictationError {
    /// Not a language code.
    #[error("invalid language code {0:?}")]
    InvalidLanguage(String),
    /// `base_url` is not a WebSocket URL, or would send the access token unencrypted.
    #[error("the dictation URL must start with wss://")]
    InvalidUrl,
    /// The access token holds characters a header cannot carry.
    #[error("invalid access token")]
    InvalidToken,
    /// The service refused the connection, e.g. 401 for a token it does not accept.
    #[error("dictation refused with HTTP {status}: {message}")]
    Refused {
        /// HTTP status.
        status: u16,
        /// The service's explanation. May be empty.
        message: String,
    },
    /// The network connection failed.
    #[error("dictation connection failed: {0}")]
    Connection(#[source] Box<dyn std::error::Error + Send + Sync>),
    /// The service did not answer in time.
    #[error("dictation service did not answer in time")]
    Timeout,
    /// The service reported an error while transcribing.
    #[error("dictation service error {code:?}: {message}")]
    Service {
        /// The service's own code.
        code: Option<String>,
        /// The service's explanation. May be empty.
        message: String,
    },
    /// The service ended before it transcribed all of the audio. The last
    /// [`Transcript::Interim`] is the best text there is.
    #[error("dictation ended early: {0}")]
    Incomplete(String),
    /// The connection is over, so the audio was not sent. The reason is in [`Transcripts`].
    #[error("dictation has ended")]
    Ended,
}

impl From<tungstenite::Error> for DictationError {
    fn from(error: tungstenite::Error) -> Self {
        Self::Connection(error.into())
    }
}

/// Takes the audio. Dropping it ends the dictation like [`finish`](Self::finish).
#[derive(Debug)]
pub struct AudioInput(mpsc::UnboundedSender<Vec<u8>>);

impl AudioInput {
    /// Queue the next piece of 16 kHz mono signed 16-bit little-endian PCM,
    /// without a WAV header. Send about 100 ms (3200 bytes) at a time as it is
    /// recorded. Pauses between pieces are fine.
    pub fn send(&self, pcm: impl Into<Vec<u8>>) -> Result<(), DictationError> {
        self.0.send(pcm.into()).map_err(|_| DictationError::Ended)
    }

    /// No more audio. The remaining text still arrives in [`Transcripts`].
    pub fn finish(self) {}
}

/// Yields the recognised text. Dropping it closes the connection.
#[derive(Debug)]
pub struct Transcripts(mpsc::UnboundedReceiver<Result<Transcript, DictationError>>);

impl Transcripts {
    /// The next transcript, or `None` once all of the audio is transcribed.
    /// An error is the last item.
    pub async fn next(&mut self) -> Option<Result<Transcript, DictationError>> {
        self.0.recv().await
    }
}

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Open one dictation. Must run inside a Tokio runtime.
pub async fn connect(
    token: &AccessToken,
    options: DictationOptions,
) -> Result<(AudioInput, Transcripts), DictationError> {
    let mut request = options.url()?.into_client_request().map_err(|_| DictationError::InvalidUrl)?;
    if !keeps_token_private(request.uri()) {
        return Err(DictationError::InvalidUrl);
    }
    let mut bearer = HeaderValue::try_from(format!("Bearer {}", token.0))
        .map_err(|_| DictationError::InvalidToken)?;
    bearer.set_sensitive(true);
    request.headers_mut().insert(header::AUTHORIZATION, bearer);
    request.headers_mut().insert(header::USER_AGENT, HeaderValue::from_static(USER_AGENT));

    let (socket, _) = timeout(CONNECT_TIMEOUT, connect_async_tls_with_config(request, None, false, Some(tls()?)))
        .await
        .map_err(|_| DictationError::Timeout)?
        .map_err(connect_error)?;
    let (audio_tx, audio_rx) = mpsc::unbounded_channel();
    let (text_tx, text_rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        tokio::select! {
            result = run(socket, audio_rx, &text_tx) => if let Err(error) = result {
                // Nobody left to tell once the host dropped `Transcripts`.
                let _ = text_tx.send(Err(error));
            },
            () = text_tx.closed() => {}
        }
    });
    Ok((AudioInput(audio_tx), Transcripts(text_rx)))
}

fn keeps_token_private(uri: &Uri) -> bool {
    match (uri.scheme_str(), uri.host()) {
        (Some("wss"), Some(_)) => true,
        (Some("ws"), Some(host)) => {
            let ip = host.trim_start_matches('[').trim_end_matches(']').parse::<IpAddr>();
            host == "localhost" || ip.is_ok_and(|ip| ip.is_loopback())
        }
        _ => false,
    }
}

/// Names the crypto provider. Left to choose, rustls panics when the host
/// program's features enable several providers or none.
fn tls() -> Result<Connector, DictationError> {
    let mut roots = rustls::RootCertStore::empty();
    // A certificate that cannot be read is skipped; with none left, the
    // connection fails with an unknown issuer.
    roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| DictationError::Connection(error.into()))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Connector::Rustls(Arc::new(config)))
}

async fn run(
    mut socket: Socket,
    mut audio: mpsc::UnboundedReceiver<Vec<u8>>,
    texts: &mpsc::UnboundedSender<Result<Transcript, DictationError>>,
) -> Result<(), DictationError> {
    let mut text = Text::default();
    let mut finishing = false;
    // Next keep-alive while audio is expected, then the limit for the last words.
    let mut deadline = Instant::now() + KEEP_ALIVE;
    loop {
        tokio::select! {
            chunk = audio.recv(), if !finishing => {
                let message = match chunk {
                    Some(pcm) if pcm.is_empty() => continue,
                    Some(pcm) => Message::binary(pcm),
                    None => {
                        finishing = true;
                        Message::text(r#"{"type":"CloseStream"}"#)
                    }
                };
                socket.send(message).await?;
                deadline = Instant::now() + if finishing { FINISH_TIMEOUT } else { KEEP_ALIVE };
            }
            () = sleep_until(deadline) => {
                if finishing {
                    return Err(DictationError::Timeout);
                }
                socket.send(Message::text(r#"{"type":"KeepAlive"}"#)).await?;
                deadline = Instant::now() + KEEP_ALIVE;
            }
            frame = socket.next() => {
                let frame = match frame {
                    Some(Ok(Message::Text(frame))) => Frame::parse(&frame),
                    Some(Ok(Message::Close(close))) => {
                        let reason = close.map(|c| format!("closed with {} {}", c.code, c.reason));
                        return Err(DictationError::Incomplete(reason.unwrap_or_else(|| "closed".into())));
                    }
                    Some(Ok(_)) => continue,
                    Some(Err(error)) => return Err(error.into()),
                    None => return Err(DictationError::Incomplete("connection lost".into())),
                };
                let ended = matches!(frame, Frame::End);
                if let Some(transcript) = text.take_in(frame)? {
                    // A dropped receiver ends this task through `closed()`.
                    let _ = texts.send(Ok(transcript));
                }
                if ended {
                    // The transcript is complete; a failed goodbye changes nothing.
                    let _ = socket.close(None).await;
                    return Ok(());
                }
            }
        }
    }
}

/// What a frame from the service means.
#[derive(Debug, PartialEq, Eq)]
enum Frame {
    Interim(String),
    Text(String),
    Endpoint,
    End,
    Incomplete(String),
    Error { code: Option<String>, message: String },
    Unknown,
}

impl Frame {
    fn parse(json: &str) -> Self {
        let Ok(wire) = serde_json::from_str::<serde_json::Value>(json) else {
            return Self::Unknown;
        };
        let text = |path: &str| wire.pointer(path)?.as_str().map(str::to_owned);
        let data = || text("/data").unwrap_or_default();
        match text("/type").as_deref() {
            Some("TranscriptInterim") => Self::Interim(data()),
            Some("TranscriptText") => Self::Text(data()),
            Some("TranscriptEndpoint") => Self::Endpoint,
            Some("TranscriptStreamEnd") if wire["complete"] == false => {
                Self::Incomplete(text("/outcome").unwrap_or_default())
            }
            Some("TranscriptStreamEnd") => Self::End,
            // Not seen live, so every member is optional.
            Some("TranscriptError" | "error") => Self::Error {
                code: text("/error_code"),
                message: ["/description", "/message", "/error/message"]
                    .into_iter()
                    .find_map(text)
                    .unwrap_or_default(),
            },
            _ => Self::Unknown,
        }
    }
}

/// Text not yet reported as final.
#[derive(Default)]
struct Text(String);

impl Text {
    /// Each text frame repeats the whole text since the last endpoint, so the
    /// text is final only at an endpoint or at the end of the stream.
    fn take_in(&mut self, frame: Frame) -> Result<Option<Transcript>, DictationError> {
        match frame {
            Frame::Interim(text) => {
                self.0.clone_from(&text);
                Ok(Some(Transcript::Interim(text)))
            }
            Frame::Text(text) if text == self.0 => Ok(None),
            // Reported as a draft too, in case the stream breaks off before the endpoint.
            Frame::Text(text) => {
                self.0.clone_from(&text);
                Ok(Some(Transcript::Interim(text)))
            }
            Frame::Endpoint | Frame::End => {
                let text = std::mem::take(&mut self.0);
                Ok((!text.is_empty()).then_some(Transcript::Final(text)))
            }
            Frame::Incomplete(outcome) => Err(DictationError::Incomplete(outcome)),
            Frame::Error { code, message } => Err(DictationError::Service { code, message }),
            Frame::Unknown => Ok(None),
        }
    }
}

fn connect_error(error: tungstenite::Error) -> DictationError {
    match error {
        tungstenite::Error::Http(response) => DictationError::Refused {
            status: response.status().as_u16(),
            message: response
                .body()
                .as_deref()
                .and_then(|body| serde_json::from_slice::<serde_json::Value>(body).ok())
                .and_then(|body| body.pointer("/error/message")?.as_str().map(str::to_owned))
                .unwrap_or_default(),
        },
        error => error.into(),
    }
}
