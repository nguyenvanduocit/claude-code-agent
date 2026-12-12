//! Test host code against a scripted CLI: no `claude`, no API cost.
//!
//! ```sh
//! cargo run --features simulator --example simulator
//! ```
use claude_code_agent::protocol::ToolDecision;
use claude_code_agent::simulator::{Script, Simulator};
use claude_code_agent::{Agent, AgentEvent, CanUseTool, Initialize, SessionOptions};
use tokio_stream::StreamExt;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // The same file drives the `claude-sim` binary for a harness in any language.
    let simulator = Simulator::new(Script::parse(include_str!("sim_script.json"))?);
    let options = SessionOptions {
        can_use_tool: Some(CanUseTool::new(|request| async move {
            println!("  permission asked for {}", request.tool_name);
            ToolDecision::deny("not in this demo")
        })),
        ..Default::default()
    };
    let session = simulator.connect(options, Initialize::default()).await?;
    let agent = Agent::new(session.clone());

    for prompt in ["hi", "repeat this", "now crash"] {
        println!("> {prompt}");
        let mut stream = agent.prompt(prompt).await?;
        while let Some(event) = stream.next().await {
            match event {
                AgentEvent::Text(text) => println!("  {text}"),
                AgentEvent::Done(result) => {
                    println!("  done, cost ${:.2}", result.total_cost_usd.unwrap_or(0.0));
                    break;
                }
                AgentEvent::Error(error) => {
                    println!("  failed: {error}");
                    break;
                }
                _ => {}
            }
        }
    }
    println!("exit code: {:?}", session.close().await);

    let report = simulator.report();
    println!("host answers: {}", serde_json::to_string(&report.responses)?);
    println!("protocol violations: {}", report.violations.len());
    Ok(())
}
