//! This machine's microphone and speaker, through the voice helper that ships with
//! Codex: the WebRTC peer, echo cancelling and devices that `codex`'s own `/voice` uses.
//!
//! The helper takes one request at a time on stdin and answers it on stdout: a
//! big-endian `u32` length, then that much JSON. No sound crosses the pipe.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

const PROTOCOL: u32 = 1;
const MAX_FRAME: usize = 128 * 1024;
const REPLY_WAIT: Duration = Duration::from_secs(5);
/// Loading the native libraries, the first time after an install.
const LOAD_WAIT: Duration = Duration::from_secs(30);
/// Gathering an offer, or connecting to the answer.
const CONNECT_WAIT: Duration = Duration::from_secs(25);

/// Keeps the audio library to the plugins in the package.
const RUNTIME_ENV: [(&str, &str); 7] = [
    ("GST_PLUGIN_PATH", ""),
    ("GST_PLUGIN_PATH_1_0", ""),
    ("GST_PLUGIN_SYSTEM_PATH", ""),
    ("GST_PLUGIN_SYSTEM_PATH_1_0", ""),
    ("GST_REGISTRY", if cfg!(windows) { "NUL" } else { "/dev/null" }),
    ("GST_REGISTRY_UPDATE", "no"),
    ("GST_REGISTRY_FORK", "no"),
];

/// Why the microphone and speaker could not be used.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum VoiceError {
    /// This Codex came without the helper.
    #[error("no voice helper beside {0}")]
    NotInstalled(PathBuf),
    /// The directory of the lock that Codex's own calls take is not known.
    #[error("no local data directory for the voice lock")]
    NoDataDirectory,
    /// The helper could not be started or talked to.
    #[error("the voice helper: {0}")]
    Io(#[from] std::io::Error),
    /// Another call on this machine has the microphone.
    #[error("another voice call is running on this machine")]
    InUse,
    /// The connection for the sound did not come up.
    #[error("the voice connection could not be made")]
    NotConnected,
    /// The helper ended, or did not answer, while doing this.
    #[error("the voice helper failed to {0}")]
    Failed(&'static str),
}

/// Loudest sample since the last look, for a level meter.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceLevels {
    /// What the microphone heard.
    pub microphone_peak: u16,
    /// What the speaker played.
    pub speaker_peak: u16,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Controls {
    microphone_muted: bool,
    speaker_suppressed: bool,
}

#[derive(Serialize, Deserialize, Default)]
struct Selection {
    microphone: Option<String>,
    speaker: Option<String>,
    channel: Option<Vec<u16>>,
}

// Not `Debug`: a session description holds the call's credentials.
#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
enum Message {
    Hello { protocol: u32, build_commit: String },
    Ready {},
    InitializeRuntime {},
    RuntimeReady {},
    ClaimVoice { lock_path: OsString },
    VoiceClaimed {},
    StartTransport {},
    Offer { sdp: String },
    ApplyAnswer { sdp: String },
    TransportReady {},
    TransportTimedOut {},
    OpenDevices { selection: Selection },
    DevicesOpened {},
    SetAudioControls { controls: Controls },
    AudioControlsApplied {},
    InspectAudio {},
    AudioState { state: VoiceLevels },
    Close {},
    Closed {},
}

/// The microphone and speaker of this machine in one conversation. Dropping it ends
/// the helper, and with it the sound.
///
/// On macOS the program that started this process is the one asked for the microphone.
pub struct LocalVoice {
    child: Child,
    stdin: ChildStdin,
    stdout: ChildStdout,
}

impl LocalVoice {
    /// Whether this `codex` program came with the voice helper.
    pub fn is_installed(program: &Path) -> bool {
        helper(program).is_some()
    }

    /// Start the helper of this `codex` program and make an offer for
    /// [`Thread::start_live`](crate::Thread::start_live). The microphone stays closed.
    pub async fn start(program: &Path) -> Result<(LocalVoice, String), VoiceError> {
        let helper = helper(program).ok_or_else(|| VoiceError::NotInstalled(program.to_owned()))?;
        let lock_path = lock_path().ok_or(VoiceError::NoDataDirectory)?.into_os_string();
        // The two ends of the pipe are to be of one build; the helper names its own.
        let version = Command::new(&helper).arg("--build-commit").kill_on_drop(true).output();
        let version = tokio::time::timeout(LOAD_WAIT, version).await.map_err(|_| VoiceError::Failed("start"))??;
        let build_commit = String::from_utf8_lossy(&version.stdout).trim().to_owned();

        let mut child = Command::new(&helper)
            .envs(RUNTIME_ENV)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(VoiceError::Failed("start"));
        };
        let mut voice = LocalVoice { child, stdin, stdout };
        let hello = Message::Hello { protocol: PROTOCOL, build_commit };
        let Message::Ready {} = voice.ask("start", hello, LOAD_WAIT).await? else {
            return Err(VoiceError::Failed("start"));
        };
        let Message::RuntimeReady {} = voice.ask("load", Message::InitializeRuntime {}, LOAD_WAIT).await? else {
            return Err(VoiceError::Failed("load"));
        };
        // The helper waits for the lock without a word for as long as another call has it.
        match tokio::time::timeout(REPLY_WAIT, voice.exchange(&Message::ClaimVoice { lock_path })).await {
            Ok(Ok(Message::VoiceClaimed {})) => {}
            Ok(_) => return Err(VoiceError::Failed("claim the microphone")),
            Err(_) => return Err(VoiceError::InUse),
        }
        match voice.ask("make an offer", Message::StartTransport {}, CONNECT_WAIT).await? {
            Message::Offer { sdp } => Ok((voice, sdp)),
            _ => Err(VoiceError::Failed("make an offer")),
        }
    }

    /// Connect to the answer, then open the default microphone and speaker.
    pub async fn connect(&mut self, answer_sdp: &str) -> Result<(), VoiceError> {
        let answer = Message::ApplyAnswer { sdp: answer_sdp.to_owned() };
        match self.ask("connect", answer, CONNECT_WAIT).await? {
            Message::TransportReady {} => {}
            Message::TransportTimedOut {} => return Err(VoiceError::NotConnected),
            _ => return Err(VoiceError::Failed("connect")),
        }
        let open = Message::OpenDevices { selection: Selection::default() };
        let Message::DevicesOpened {} = self.ask("open the microphone and speaker", open, REPLY_WAIT).await? else {
            return Err(VoiceError::Failed("open the microphone and speaker"));
        };
        // They open muted.
        self.set_muted(false).await
    }

    /// Mute the microphone, or let it be heard again.
    pub async fn set_muted(&mut self, microphone_muted: bool) -> Result<(), VoiceError> {
        let controls = Controls { microphone_muted, speaker_suppressed: false };
        match self.ask("mute", Message::SetAudioControls { controls }, REPLY_WAIT).await? {
            Message::AudioControlsApplied {} => Ok(()),
            _ => Err(VoiceError::Failed("mute")),
        }
    }

    /// The levels since the last look. Fails once the connection or a device is gone,
    /// which nothing else reports: look a few times a second during a conversation.
    pub async fn levels(&mut self) -> Result<VoiceLevels, VoiceError> {
        match self.ask("carry the sound", Message::InspectAudio {}, REPLY_WAIT).await? {
            Message::AudioState { state } => Ok(state),
            _ => Err(VoiceError::Failed("carry the sound")),
        }
    }

    /// Close the devices and the connection.
    pub async fn close(mut self) -> Result<(), VoiceError> {
        let Message::Closed {} = self.ask("close", Message::Close {}, REPLY_WAIT).await? else {
            return Err(VoiceError::Failed("close"));
        };
        let ended = tokio::time::timeout(REPLY_WAIT, self.child.wait()).await;
        let status = ended.map_err(|_| VoiceError::Failed("close"))??;
        if status.success() { Ok(()) } else { Err(VoiceError::Failed("close")) }
    }

    /// Ask, and end the helper when that failed or was given up: its next answer
    /// would be taken for that of another request.
    async fn ask(&mut self, what: &'static str, message: Message, wait: Duration) -> Result<Message, VoiceError> {
        match tokio::time::timeout(wait, self.exchange(&message)).await {
            Ok(Ok(answer)) => Ok(answer),
            failed => {
                if let Ok(Err(error)) = failed {
                    tracing::warn!(%error, what, "the voice helper did not answer");
                }
                // It may have ended by itself already.
                let _ = self.child.start_kill();
                Err(VoiceError::Failed(what))
            }
        }
    }

    async fn exchange(&mut self, message: &Message) -> std::io::Result<Message> {
        let payload = serde_json::to_vec(message)?;
        let length = u32::try_from(payload.len()).map_err(std::io::Error::other)?;
        self.stdin.write_all(&length.to_be_bytes()).await?;
        self.stdin.write_all(&payload).await?;
        self.stdin.flush().await?;
        let length = usize::try_from(self.stdout.read_u32().await?).map_err(std::io::Error::other)?;
        if length > MAX_FRAME {
            return Err(std::io::Error::other("an answer over the limit"));
        }
        let mut answer = vec![0; length];
        self.stdout.read_exact(&mut answer).await?;
        Ok(serde_json::from_slice(&answer)?)
    }
}

/// The helper beside a `codex` program: the native one, or npm's launcher script.
fn helper(program: &Path) -> Option<PathBuf> {
    let program = on_path(program)?.canonicalize().ok()?;
    let package = program.parent()?.parent()?;
    let name = if cfg!(windows) { "codex-voice-host.exe" } else { "codex-voice-host" };
    let helper = Path::new("codex-resources/voice/bin").join(name);

    let (platform, target) = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => ("codex-darwin-arm64", "aarch64-apple-darwin"),
        ("macos", "x86_64") => ("codex-darwin-x64", "x86_64-apple-darwin"),
        ("linux", "aarch64") => ("codex-linux-arm64", "aarch64-unknown-linux-musl"),
        ("linux", "x86_64") => ("codex-linux-x64", "x86_64-unknown-linux-musl"),
        ("windows", "aarch64") => ("codex-win32-arm64", "aarch64-pc-windows-msvc"),
        ("windows", "x86_64") => ("codex-win32-x64", "x86_64-pc-windows-msvc"),
        _ => return None,
    };
    let vendored = Path::new("vendor").join(target);
    [
        package.join(&helper),
        package.join(&vendored).join(&helper),
        package.join("node_modules/@openai").join(platform).join(&vendored).join(&helper),
        package.parent()?.join(platform).join(&vendored).join(&helper),
    ]
    .into_iter()
    .find(|path| path.is_file())
}

fn on_path(program: &Path) -> Option<PathBuf> {
    if program.components().count() > 1 {
        return Some(program.to_owned());
    }
    std::env::split_paths(&std::env::var_os("PATH")?).map(|dir| dir.join(program)).find(|path| path.is_file())
}

/// The lock Codex's own voice calls take, so that two calls never share the microphone.
fn lock_path() -> Option<PathBuf> {
    let var = |name| std::env::var_os(name).filter(|value| !value.is_empty()).map(PathBuf::from);
    let data = if cfg!(target_os = "macos") {
        var("HOME")?.join("Library/Application Support")
    } else if cfg!(windows) {
        var("LOCALAPPDATA")?
    } else {
        var("XDG_RUNTIME_DIR").or_else(|| var("XDG_DATA_HOME")).or_else(|| Some(var("HOME")?.join(".local/share")))?
    };
    Some(data.join("com.openai.codex").join("voice.lock"))
}
