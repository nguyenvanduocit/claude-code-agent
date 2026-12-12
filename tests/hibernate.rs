//! A conversation closes its idle CLI process and resumes it on demand.
//! Runs against the scripted CLI.
use std::time::Duration;

use claude_code_agent::simulator::{Fault, Script, Simulator, Turn};
use claude_code_agent::{AgentEvent, DurableSession, Initialize, SessionError, SessionOptions};
use tokio_stream::StreamExt;

const LIMIT: Duration = Duration::from_secs(20);

fn durable(sim: &Simulator, options: SessionOptions, idle: Option<Duration>) -> DurableSession {
    let sim = sim.clone();
    DurableSession::with_launcher(options, Initialize::default(), idle, move |options, init| {
        let sim = sim.clone();
        async move { sim.connect(options, init).await }
    })
}

/// The turn's text; `None` when it ended in an error.
async fn turn(chat: &DurableSession, prompt: &str) -> Option<String> {
    let mut stream = chat.prompt(prompt).await.expect("send");
    let mut text = String::new();
    tokio::time::timeout(LIMIT, async {
        while let Some(event) = stream.next().await {
            match event {
                AgentEvent::Text(t) => text.push_str(&t),
                AgentEvent::Done(_) => return Some(text),
                AgentEvent::Error(_) => return None,
                _ => {}
            }
        }
        None
    })
    .await
    .expect("the turn ends")
}

async fn wait_until_asleep(chat: &DurableSession) {
    tokio::time::timeout(LIMIT, async {
        while !chat.is_hibernating().await {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the idle process is closed");
}

#[tokio::test]
async fn idle_process_is_closed_and_resumed() {
    let sim = Simulator::new(Script::new().turn(Turn::reply("one")).turn(Turn::reply("two")).turn(Turn::reply("three")));
    let recording = std::env::temp_dir().join(format!("claude-durable-{}.jsonl", std::process::id()));
    let options = SessionOptions { record: Some(recording.clone()), fork_session: true, ..Default::default() };
    let chat = durable(&sim, options, Some(Duration::from_millis(60)));

    // Nothing starts before the first use.
    assert!(chat.is_hibernating().await);
    assert_eq!((chat.launches(), chat.session_id().await), (0, None));

    assert_eq!(turn(&chat, "a").await.as_deref(), Some("one"));
    assert!(!chat.is_hibernating().await);
    wait_until_asleep(&chat).await;
    assert_eq!(chat.session_id().await.as_deref(), Some("sim-session"));

    // The next prompt resumes the conversation in a new process.
    assert_eq!(turn(&chat, "b").await.as_deref(), Some("two"));
    assert_eq!(chat.launches(), 2);

    // Explicitly, and then nothing is left to close.
    assert!(chat.hibernate().await.expect("hibernate"));
    assert!(!chat.hibernate().await.expect("hibernate"));
    assert_eq!(turn(&chat, "c").await.as_deref(), Some("three"));

    chat.close().await;
    assert!(matches!(chat.session().await, Err(SessionError::Closed)));

    let launches = sim.report().launches;
    let resumed: Vec<_> = launches.iter().map(|launch| launch.resume.as_deref()).collect();
    assert_eq!(resumed, [None, Some("sim-session"), Some("sim-session")]);
    // Each process recorded to a file of its own.
    for name in ["claude-durable-{}.jsonl", "claude-durable-{}.2.jsonl", "claude-durable-{}.3.jsonl"] {
        let path = std::env::temp_dir().join(name.replace("{}", &std::process::id().to_string()));
        assert!(std::fs::metadata(&path).is_ok_and(|file| file.len() > 0), "{name}");
        let _ = std::fs::remove_file(path);
    }
}

#[tokio::test]
async fn a_running_turn_keeps_the_process() {
    let sim = Simulator::new(
        Script::new().turn(Turn::new().delay(Duration::from_millis(250)).text("slow")).turn(Turn::reply("after")),
    );
    let chat = durable(&sim, SessionOptions::default(), Some(Duration::from_millis(40)));
    let mut stream = chat.prompt("a").await.expect("send");
    // Several idle periods pass inside the turn.
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(!chat.is_hibernating().await);
    assert!(matches!(chat.hibernate().await, Err(SessionError::Busy)));
    let mut text = String::new();
    while let Some(event) = stream.next().await {
        match event {
            AgentEvent::Text(t) => text.push_str(&t),
            AgentEvent::Done(_) | AgentEvent::Error(_) => break,
            _ => {}
        }
    }
    assert_eq!((text.as_str(), chat.launches()), ("slow", 1));
    wait_until_asleep(&chat).await;
    assert_eq!(turn(&chat, "b").await.as_deref(), Some("after"));
    chat.close().await;
}

#[tokio::test]
async fn a_dead_cli_is_replaced_by_a_resumed_one() {
    let sim = Simulator::new(
        Script::new().turn(Turn::reply("one")).turn(Turn::new().fault(Fault::Exit(9))).turn(Turn::reply("back")),
    );
    let chat = durable(&sim, SessionOptions::default(), None);
    assert_eq!(turn(&chat, "a").await.as_deref(), Some("one"));
    assert_eq!(turn(&chat, "crash").await, None);
    assert_eq!(turn(&chat, "b").await.as_deref(), Some("back"));
    assert_eq!(sim.report().launches.last().and_then(|launch| launch.resume.clone()).as_deref(), Some("sim-session"));
    chat.close().await;
}

#[tokio::test]
async fn an_unsaved_or_customised_session_is_not_put_to_sleep() {
    // No transcript: nothing to resume from.
    let sim = Simulator::new(Script::new().turn(Turn::reply("one")));
    let chat = durable(&sim, SessionOptions { persist_session: false, ..Default::default() }, Some(Duration::from_millis(20)));
    assert_eq!(turn(&chat, "a").await.as_deref(), Some("one"));
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(!chat.is_hibernating().await);
    assert!(matches!(chat.hibernate().await, Err(SessionError::NotResumable)));
    chat.close().await;

    // A prompt set on the live process would be lost: the timer leaves it,
    // an explicit call does not.
    let sim = Simulator::new(Script::new().turn(Turn::reply("one")));
    let chat = durable(&sim, SessionOptions::default(), Some(Duration::from_millis(20)));
    assert_eq!(turn(&chat, "a").await.as_deref(), Some("one"));
    chat.session().await.expect("live").set_system_prompt("Be brief").await.expect("set prompt");
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(!chat.is_hibernating().await);
    assert!(chat.hibernate().await.expect("hibernate"));
    chat.close().await;
}
