//! Load one credential at a time. The host can replace the environment lookup
//! with an async call to its own secret store.
use claude_code_agent::{
    SessionOptions,
    multi_account::{AccountConfig, AccountManager, AccountReason, Error},
};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let manager = AccountManager::new(SessionOptions { tools: Some(vec![]), ..Default::default() });
    manager.set_account_provider(|request| async move {
        let id = match request.reason {
            AccountReason::Unavailable if request.previous.is_none() => "A",
            _ => "B",
        };
        if request.tried.iter().any(|previous| previous == id) {
            return Ok(None);
        }
        let token = std::env::var(format!("CLAUDE_ACCOUNT_{id}")).map_err(|_| Error::Provider)?;
        Ok(Some(AccountConfig::new(id, format!("Account {id}"), token)))
    })?;
    let result = manager.prompt("What is 2 + 2? Reply with one digit.").await;
    manager.shutdown().await;
    println!("{}", result?.result.unwrap_or_default());
    Ok(())
}
