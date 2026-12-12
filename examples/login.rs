//! Run interactively with `cargo run --example login`.
use claude_code_agent::{LoginMethod, SessionOptions};

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let options = SessionOptions::default();
    let auth = options.auth();
    if !auth.logged_in().await? {
        auth.login(LoginMethod::Default).await?;
    }
    println!("Signed in = {}", auth.logged_in().await?);
    Ok(())
}
