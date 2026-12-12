//! One real, tool-free task followed by two branches in the same project.
//! Requires an authenticated Claude Code CLI with session persistence.
use claude_code_agent::{
    SessionOptions,
    runtime::{Budget, Config, Job, Runtime, Strategy, Team},
};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let config = Config { budget: Budget { total: Some(3_000_000), ..Default::default() }, ..Default::default() };
    let rt = Runtime::start(config, SessionOptions { tools: Some(vec![]), ..Default::default() }).await?;
    let result = async {
        let seed = rt.run(Job::new("Suggest a small coding exercise. One sentence.")).await?;
        let mut team = Team::default();
        team.add("teacher", "Write a single hint.", None)?;
        team.add("tester", "Give one edge case.", None)?;
        let job = Job::new("Use the previous exercise.").branch(seed.checkpoint()?);
        for (role, out) in team.run(&rt, job, Strategy::Parallel).await? {
            println!("{role} — {}", out.text);
        }
        Ok::<_, anyhow::Error>(())
    }
    .await;
    rt.shutdown().await?;
    result
}
