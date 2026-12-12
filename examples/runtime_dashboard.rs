//! Offline dashboard with simulated jobs. Pass a duration in seconds (default 60).
use claude_code_agent::runtime::{Config, Job, Output, Runtime};
use std::time::Duration;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let seconds = std::env::args().nth(1).map(|s| s.parse()).transpose()?.unwrap_or(60);
    let runtime = Runtime::with_executor(Config::default(), |_| async {
        tokio::time::sleep(Duration::from_millis(1200)).await;
        Ok(Output { cost: 12500, tokens: 375, ..Default::default() })
    })
    .await?;
    let dashboard = runtime.dashboard("127.0.0.1:0".parse()?).await?;
    println!("Local dashboard http://{}", dashboard.address);
    for i in 0..16 {
        let mut job = Job::new("Simulated work");
        job.delay = Duration::from_secs(i * seconds / 16);
        runtime.submit(job).await?;
    }
    tokio::time::sleep(Duration::from_secs(seconds)).await;
    dashboard.shutdown().await?;
    runtime.shutdown().await?;
    Ok(())
}
