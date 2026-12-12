//! Supply two authorized setup tokens through CLAUDE_ACCOUNT_A and CLAUDE_ACCOUNT_B.
//! Run with cargo run --features multi-account --example multi_account.
use claude_code_agent::{
    SessionOptions,
    multi_account::{AccountConfig, AccountManager, Event, Limits},
};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let accounts = AccountManager::new(SessionOptions { tools: Some(vec![]), ..Default::default() });
    let mut events = accounts.subscribe();
    for id in ["A", "B"] {
        let token = std::env::var(format!("CLAUDE_ACCOUNT_{id}"))?;
        accounts.add(AccountConfig::new(id, format!("Account {id}"), token))?;
    }
    accounts.set_limits("A", Limits { concurrency: 1, queue: 4 })?;
    let mut chat = accounts.conversation(Some("A"));
    let result = async {
        chat.prompt("Remember the number 42. Reply only OK.").await?;
        let reply = chat.prompt("What number did I ask you to remember?").await?;
        println!("{}", reply.result.unwrap_or_default());
        Ok::<_, anyhow::Error>(())
    }
    .await;
    accounts.shutdown().await;
    while let Ok(event) = events.try_recv() {
        if let Event::Switched { from, to, .. } = event {
            eprintln!("Switched from {from} to {to}");
        }
    }
    for s in accounts.list() {
        eprintln!("{} completed {} and failed {} attempts", s.name, s.succeeded, s.failed);
    }
    result
}
