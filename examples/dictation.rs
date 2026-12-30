//! Transcribe a recording with the service behind Claude Code's dictation.
//!
//!     say -o hello.wav --data-format=LEI16@16000 "Run the tests again."
//!     cargo run --features dictation --example dictation -- hello.wav en
//!
//! The service is private and unsupported; see the `dictation` module. The file
//! must be 16 kHz mono 16-bit WAV. It stands in for a microphone, so it is sent
//! at the speed it was spoken.
use std::time::Duration;

use anyhow::{Context, ensure};
use claude_code_agent::SessionOptions;
use claude_code_agent::dictation::{self, DictationOptions, SAMPLE_RATE, Transcript};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let path = args.next().context("usage: dictation <file.wav> [language]")?;
    let language = args.next().unwrap_or_else(|| "en".into());
    let wav = std::fs::read(&path).with_context(|| format!("reading {path}"))?;
    let pcm = pcm(&wav)?.to_vec();

    let token = SessionOptions::default().auth().access_token().await?;
    let (audio, mut transcripts) = dictation::connect(&token, DictationOptions::new(language)).await?;
    tokio::spawn(async move {
        for chunk in pcm.chunks(3200) {
            if audio.send(chunk).is_err() {
                return; // `transcripts` reports why
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        audio.finish();
    });
    while let Some(transcript) = transcripts.next().await {
        match transcript? {
            Transcript::Interim(text) => eprintln!("... {text}"),
            Transcript::Final(text) => println!("{text}"), // ready for `agent.prompt(&text)`
        }
    }
    Ok(())
}

/// The samples of a WAV file in the format the service expects.
fn pcm(wav: &[u8]) -> anyhow::Result<&[u8]> {
    ensure!(wav.get(..4) == Some(b"RIFF") && wav.get(8..12) == Some(b"WAVE"), "not a WAV file");
    let mut rest = wav.get(12..).context("empty WAV file")?;
    while let Some((head, body)) = rest.split_at_checked(8) {
        let (name, size) = head.split_at(4);
        let size = usize::try_from(u32::from_le_bytes(size.try_into()?))?;
        if name == b"fmt " {
            let mut expected = vec![1, 0, 1, 0]; // PCM, one channel
            expected.extend(SAMPLE_RATE.to_le_bytes());
            ensure!(
                body.get(..8) == Some(&expected) && body.get(14..16) == Some(&[16, 0]),
                "the file must be 16 kHz mono 16-bit PCM"
            );
        }
        if name == b"data" {
            return Ok(body.get(..size).unwrap_or(body));
        }
        // Chunks are padded to an even length.
        rest = body.get(size.saturating_add(size % 2)..).context("no audio in the file")?;
    }
    anyhow::bail!("no audio in the file")
}
