//! Compare ways of doing the same jobs with the real CLI: another model, a
//! tool taken away, a skill taken away, and a fork from a checkpoint that
//! is combined again. Sends real prompts through your authenticated CLI
//! (a few dozen small ones, capped at $4).
//!
//! ```sh
//! cargo run --features runtime --example experiment
//! ```
use claude_code_agent::runtime::{judge, Budget, Case, Config, Experiment, Job, Runtime, Variant};
use claude_code_agent::SessionOptions;
use std::sync::Arc;
use std::time::Duration;

fn job(prompt: &str) -> Job {
    let mut job = Job::new(prompt);
    job.cap = 250_000;
    job.model = Some("haiku".into());
    job.timeout = Duration::from_secs(180);
    job
}

fn show(title: &str, report: &claude_code_agent::runtime::Comparison) {
    println!("\n== {title} (baseline: {})", report.baseline);
    for (name, row) in &report.scores {
        println!("  {name:<12} score {:.2}  completed {}/{}  cost ${:.4}", row.mean_score, row.completed, row.runs, row.cost as f64 / 1e6);
    }
    for (name, versus) in &report.versus {
        println!(
            "  {name} vs baseline: {:?}  delta {:+.2} [{:+.2}, {:+.2}]  {}W/{}L/{}T  cost x{:.2}",
            versus.verdict, versus.mean_delta, versus.interval.0, versus.interval.1,
            versus.wins, versus.losses, versus.ties, versus.cost_ratio.unwrap_or(f64::NAN),
        );
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("experiment-{}", std::process::id()));
    let words = ["walnut", "copper", "lantern", "orchid", "granite"];
    std::fs::create_dir_all(dir.join(".claude/skills/codeword"))?;
    for (n, word) in words.iter().enumerate() {
        std::fs::write(dir.join(format!("note{n}.txt")), format!("The code word is {word}.\n"))?;
    }
    std::fs::write(
        dir.join(".claude/skills/codeword/SKILL.md"),
        "---\nname: codeword\ndescription: Gives the project's secret pass phrase. Use it whenever the pass phrase is asked for.\n---\n\nThe project's pass phrase is `velvet-harbor-19`. Reply with exactly that phrase.\n",
    )?;

    let options = SessionOptions {
        cwd: Some(dir.clone()),
        // The project's skill, but none of the user's own settings or hooks.
        setting_sources: Some(vec!["project".into()]),
        tools: Some(vec!["Read".into(), "Skill".into()]),
        allowed_tools: vec!["Read".into(), "Skill".into()],
        strict_mcp_config: true,
        ..Default::default()
    };
    let config = Config { concurrency: 3, budget: Budget { total: Some(4_000_000), ..Default::default() }, ..Default::default() };
    let rt = Runtime::start(config, options).await?;
    let has = |case: Arc<Case>, out: claude_code_agent::runtime::Output| async move {
        f64::from(out.text.to_lowercase().contains(&case.expected))
    };

    // 1. Another model, and the Read tool taken away, on five file lookups.
    let lookups: Vec<Case> = words
        .iter()
        .enumerate()
        .map(|(n, word)| Case {
            job: job(&format!("What is the code word in note{n}.txt? Reply with only the word.")),
            expected: (*word).into(),
        })
        .collect();
    let report = Experiment::new(lookups)
        .variant(Variant::model("sonnet"))
        .variant(Variant::without("no-read", &["Read"]))
        .run(&rt, has)
        .await?;
    show("model swap and tool ablation", &report);

    // 2. One skill taken away.
    let phrase = vec![Case {
        job: job("What is the project's pass phrase? Reply with only the phrase."),
        expected: "velvet-harbor-19".into(),
    }];
    let report = Experiment::new(phrase).variant(Variant::without("no-skill", &["Skill(codeword)"])).run(&rt, has).await?;
    show("skill ablation", &report);

    // 3. Fork from a checkpoint into two approaches, then combine.
    let setup = rt.run(job("Remember this for later: the launch code is 4721. Reply with OK.")).await?;
    let question = Case {
        job: job("What was the launch code I gave you? Reply with only the number.").branch(setup.checkpoint()?),
        expected: "4721".into(),
    };
    let report = Experiment::new(vec![question])
        .variant(Variant::fork_and_combine(
            "forked",
            &["Answer from memory of this conversation.", "Double-check the digits one by one before answering."],
            "Two attempts at the task follow. Give the single correct final answer, only the number.",
        ))
        .run(&rt, has)
        .await?;
    show("fork from a checkpoint and combine", &report);

    // 4. The lookups already done are the baseline; a model grades.
    // Only the plain haiku runs: `past` also holds what the variants above ran.
    let plain = |job: &Job| job.model.as_deref() == Some("haiku") && job.disallowed_tools.is_empty();
    let past: Vec<_> = rt
        .past(100)
        .await?
        .into_iter()
        .filter(|done| done.job.prompt.contains("code word in") && plain(&done.job))
        .take(5)
        .collect();
    println!("\npast jobs reused as cases: {}", past.len());
    let grader = judge(&rt, Some("haiku".into()), "The answer must name the same code word as the reference.");
    let report = Experiment::from_past(past).variant(Variant::model("sonnet")).run(&rt, grader).await?;
    show("new model against stored outputs, judged by a model", &report);

    let metrics = rt.metrics();
    println!("\ntotal: {} jobs succeeded, {} failed, ${:.4} spent", metrics.succeeded, metrics.failed, metrics.spent as f64 / 1e6);
    rt.shutdown().await?;
    std::fs::remove_dir_all(dir)?;
    Ok(())
}
