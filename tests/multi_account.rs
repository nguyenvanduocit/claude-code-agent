#![cfg(feature = "multi-account")]

use claude_code_agent::{
    SessionOptions,
    multi_account::{AccountConfig, AccountManager, Error, Limits},
};

#[tokio::test]
async fn registry_is_shared_and_changes_without_restart() {
    let manager = AccountManager::new(SessionOptions::default());
    let other = manager.clone();
    let add = || AccountConfig::new("a", "Alpha", "fixture");
    manager.add(add()).unwrap();
    assert_eq!(other.add(add()), Err(Error::Duplicate));
    other.disable("a").unwrap();
    assert_eq!(manager.prompt("unused").await.unwrap_err(), Error::Unavailable);
    manager.enable("a").unwrap();
    let limits = Limits { concurrency: 3, queue: 1 };
    manager.set_limits("a", limits).unwrap();
    assert!(other.list()[0].enabled);
    assert_eq!(other.list()[0].limits, limits);
    other.remove("a").unwrap();
    assert!(manager.list().is_empty());
    tokio::join!(manager.shutdown(), other.shutdown());
    assert_eq!(other.add(add()), Err(Error::Shutdown));
    assert_eq!(other.prompt("unused").await.unwrap_err(), Error::Shutdown);
}

/// Set ACCOUNT_TEST_A and ACCOUNT_TEST_B to two authorized setup tokens.
/// Sends two short prompts with tools disabled and forces a switch between turns.
#[tokio::test]
#[ignore = "requires two real Claude accounts"]
async fn live_switch() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    std::fs::create_dir(&dir)?;
    let manager = AccountManager::new(SessionOptions {
        cwd: Some(dir.clone()),
        tools: Some(vec![]),
        strict_mcp_config: true,
        persist_session: false,
        model: Some("haiku".into()),
        disable_slash_commands: true,
        env: vec![("CLAUDE_CONFIG_DIR".into(), dir.to_string_lossy().into_owned())],
        ..Default::default()
    });
    for key in ["ACCOUNT_TEST_A", "ACCOUNT_TEST_B"] {
        manager.add(AccountConfig::new(key, key, std::env::var(key)?))?;
    }
    let result = tokio::time::timeout(std::time::Duration::from_secs(90), async {
        for key in ["ACCOUNT_TEST_A", "ACCOUNT_TEST_B"] {
            manager.check(key).await?;
        }
        let mut chat = manager.conversation(Some("ACCOUNT_TEST_A"));
        chat.switch_to("ACCOUNT_TEST_A").await?;
        chat.switch_to("ACCOUNT_TEST_B").await?;
        assert_eq!(chat.account_id(), Some("ACCOUNT_TEST_B"));
        if std::env::var_os("CHECK_ONLY").is_some() {
            return Ok(());
        }
        chat.switch_to("ACCOUNT_TEST_A").await?;
        let a = chat.prompt("Remember the word apricot. Reply only OK.").await?;
        assert_eq!(chat.account_id(), Some("ACCOUNT_TEST_A"));
        manager.disable("ACCOUNT_TEST_A")?;
        let b = chat.prompt("What word did I ask you to remember? One word.").await?;
        assert_eq!(chat.account_id(), Some("ACCOUNT_TEST_B"));
        assert!(a.session_id.is_some() && a.session_id == b.session_id);
        assert!(b.result.is_some_and(|s| s.to_lowercase().contains("apricot")));
        Ok::<_, anyhow::Error>(())
    })
    .await;
    manager.shutdown().await;
    std::fs::remove_dir_all(dir)?;
    result?
}

#[tokio::test]
async fn shutdown_cancels_pending_provider() {
    let manager = AccountManager::new(SessionOptions::default());
    let started = std::sync::Arc::new(tokio::sync::Notify::new());
    let signal = started.clone();
    manager
        .set_account_provider(move |_| {
            signal.notify_one();
            std::future::pending()
        })
        .unwrap();
    let other = manager.clone();
    let task = tokio::spawn(async move { other.prompt("unused").await });
    started.notified().await;
    manager.shutdown().await;
    assert_eq!(task.await.unwrap().unwrap_err(), Error::Shutdown);
}

#[tokio::test]
async fn provider_error_and_exhaustion_are_distinct() {
    let manager = AccountManager::new(SessionOptions::default());
    manager.set_account_provider(|_| async { Err(Error::Provider) }).unwrap();
    assert_eq!(manager.prompt("unused").await.unwrap_err(), Error::Provider);
    manager.set_account_provider(|_| async { Ok(None) }).unwrap();
    assert_eq!(manager.prompt("unused").await.unwrap_err(), Error::Unavailable);
    manager.shutdown().await;
}
