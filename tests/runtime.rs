#![cfg(feature = "runtime")]
use claude_code_agent::{replay::Recording, runtime::*};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::Notify;

fn echo(job: Job) -> impl Future<Output = Result<Output>> {
    std::future::ready(Ok(Output { text: job.prompt, cost: 25, tokens: 7, ..Default::default() }))
}
#[tokio::test]
async fn queue_priority_deadline_and_cancel() {
    let runtime =
        Runtime::with_executor(Config { concurrency: 1, capacity: 3, ..Default::default() }, echo).await.unwrap();
    runtime.pause(true).await.unwrap();
    let mut events = runtime.subscribe();
    let first = runtime.submit(Job::new("initial")).await.unwrap();
    let mut hi = Job::new("urgent");
    hi.priority = 10;
    let second = runtime.submit(hi).await.unwrap();
    let third = runtime.submit(Job::new("cancel")).await.unwrap();
    assert!(matches!(runtime.submit(Job::new("overflow")).await, Err(Error::Full)));
    third.cancel();
    assert_eq!(third.join().await, Err(Error::Cancelled));
    let mut expired = Job::new("deadline");
    expired.timeout = Duration::from_millis(20);
    assert_eq!(runtime.run(expired).await, Err(Error::Timeout));
    runtime.pause(false).await.unwrap();
    assert_eq!(first.join().await.unwrap().text, "initial");
    assert_eq!(second.join().await.unwrap().model, "haiku");
    while let Ok(event) = events.try_recv() {
        if event.phase == Phase::Running {
            assert_eq!(event.id, second.id());
            break;
        }
    }
    assert_eq!(runtime.metrics().spent, 50);
    runtime.shutdown().await.unwrap();
}
#[tokio::test]
async fn reservations_charge_once_and_recheck_on_settlement() {
    let release = Arc::new(Notify::new());
    let gate = release.clone();
    let budget = Budget { total: Some(100), ..Default::default() };
    let rt = Runtime::with_executor(Config { budget, ..Default::default() }, move |j| {
        let gate = gate.clone();
        async move {
            if j.prompt == "first" {
                gate.notified().await;
            }
            echo(j).await
        }
    })
    .await
    .unwrap();
    let mut first = Job::new("first");
    first.cap = 100;
    let mut next = Job::new("next");
    next.cap = 75;
    let one = rt.submit(first).await.unwrap();
    let two = rt.submit(next.clone()).await.unwrap();
    assert_eq!((rt.metrics().reserved, rt.metrics().queued), (100, 1));
    release.notify_one();
    one.join().await.unwrap();
    two.join().await.unwrap();
    assert_eq!(rt.run(next.clone()).await, Err(Error::Budget));
    assert_eq!(rt.metrics().spent, 50);
    rt.set_budget(Budget::default()).await.unwrap();
    next.complexity = Complexity::Complex;
    assert_eq!(rt.run(next).await.unwrap().model, "opus");
    rt.shutdown().await.unwrap();
}
#[tokio::test]
async fn scoped_cancellation_drains_running_task() {
    let rt = Runtime::with_executor(Config::default(), |_| std::future::pending()).await.unwrap();
    let mut events = rt.subscribe();
    let worker = rt.clone();
    let task = tokio::spawn(async move { worker.run(Job::new("wait")).await });
    while events.recv().await.unwrap().phase != Phase::Running {}
    task.abort();
    let _ = task.await;
    tokio::time::timeout(Duration::from_secs(2), rt.shutdown()).await.unwrap().unwrap();
    assert_eq!(rt.metrics().cancelled, 1);
    assert_eq!(rt.metrics().reserved, 0);
    assert_eq!(rt.metrics().spent, 1_000_000);
}
#[tokio::test]
async fn recovery_does_not_repeat_uncertain_work() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.json");
    let config = Config { storage: Some(path.clone()), ..Default::default() };
    let rt = Runtime::with_executor(config.clone(), echo).await.unwrap();
    assert!(matches!(Runtime::with_executor(config.clone(), echo).await, Err(Error::Conflict)));
    rt.remember("project", "style", "rust").await.unwrap();
    let mut jobs = vec![];
    for msg in ["done", "interrupted", "queued"] {
        let t = rt.submit(Job::new(msg)).await.unwrap();
        t.join().await.unwrap();
        jobs.push(t.id().to_string());
    }
    rt.shutdown().await.unwrap();
    // Emulate the last persisted state at a crash boundary.
    let mut file: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    for (i, phase) in [(1, "Running"), (2, "Queued")] {
        let j = &mut file["jobs"][i];
        j["phase"] = phase.into();
        j["outcome"] = serde_json::Value::Null;
    }
    std::fs::write(&path, serde_json::to_vec(&file).unwrap()).unwrap();
    let resumed = Runtime::with_executor(config, |job| {
        assert_eq!(job.prompt, "queued");
        echo(job)
    })
    .await
    .unwrap();
    assert_eq!(resumed.task(&jobs[0]).await.unwrap().join().await.unwrap().text, "done");
    assert_eq!(resumed.task(&jobs[1]).await.unwrap().join().await, Err(Error::Interrupted));
    assert_eq!(resumed.task(&jobs[2]).await.unwrap().join().await.unwrap().text, "queued");
    assert_eq!(resumed.recall("project").await.unwrap()["style"], "rust");
    resumed.shutdown().await.unwrap();
}
#[tokio::test]
async fn branch_replay_and_handoff() {
    let log=Recording::parse(r#"{"type":"control_response","response":{"response":{}}}
{"type":"result","session_id":"sid","subtype":"success"}
{"type":"assistant","uuid":"m2","session_id":"sid","message":{"role":"assistant","content":[{"type":"text","text":"two"}]}}
{"type":"result","session_id":"sid","subtype":"success","result":"two"}"#).unwrap();
    let point = log.checkpoint(1).unwrap();
    assert_eq!(point.message.as_deref(), Some("m2"));
    assert_eq!(log.checkpoint(0), Err(Error::Missing));
    let agent = log.replay_from(1, false).await.unwrap();
    use tokio_stream::StreamExt;
    let mut events = agent.prompt("any").await.unwrap();
    let mut done = false;
    while let Some(event) = events.next().await {
        if let claude_code_agent::AgentEvent::Done(r) = event {
            assert_eq!(r.result.as_deref(), Some("two"));
            done = true;
        }
    }
    assert!(done);
    agent.session().close().await;
    let original = Job::new("goal").branch(point);
    let h = Handoff::from_output(
        &original,
        &Output { text: "summary".into(), session: Some("session".into()), ..Default::default() },
        vec!["next".into()],
    );
    assert!(h.resume(false).unwrap().prompt.contains("summary"));
    assert_eq!(h.resume(true).unwrap().branch.unwrap().session, "session");
    assert_eq!(ContextPolicy::utilization(&serde_json::json!({"totalTokens":50,"maxTokens":100})).unwrap(), 0.5);
}
#[tokio::test]
async fn teams_best_of_mail_and_eval() {
    let count = Arc::new(AtomicUsize::new(0));
    let rt = Runtime::with_executor(Default::default(), move |job| {
        let n = count.fetch_add(1, Ordering::SeqCst);
        async move {
            Ok(Output {
                text: if job.prompt == "score" { n.to_string() } else { job.prompt },
                cost: 1,
                ..Default::default()
            })
        }
    })
    .await
    .unwrap();
    let best = rt.best_of(Job::new("score"), 4, |out| out.text.parse().unwrap()).await.unwrap();
    assert_eq!(best.text, "3");
    let mut team = Team::default();
    team.add("writer", "draft", None).unwrap();
    team.add("editor", "critique", None).unwrap();
    for strategy in [
        Strategy::Sequential,
        Strategy::Parallel,
        Strategy::Debate,
        Strategy::Supervisor,
        Strategy::Consensus,
        Strategy::Race,
    ] {
        let answers = team.run(&rt, Job::new("test"), strategy).await.unwrap();
        assert!(!answers.is_empty());
        if matches!(strategy, Strategy::Sequential | Strategy::Supervisor | Strategy::Debate) {
            assert!(answers[1].1.text.contains("test\n"));
        }
    }
    let cases = [Case { job: Job::new("42"), expected: "42".into() }];
    let result = rt.evaluate(&cases, &["alpha", "beta"], 2, |o, expected| f64::from(o.text == expected)).await.unwrap();
    assert_eq!(result["alpha"].mean_score, 1.);
    assert_eq!(result["beta"].cost, 2);
    let mut mailbox = Mailbox::default();
    let mut receiver = mailbox.register("editor", 1).unwrap();
    let ack = mailbox.send("writer", "editor", 42_u64).await.unwrap();
    let msg = receiver.recv().await.unwrap();
    assert_eq!(msg.body, 42);
    msg.acknowledge();
    ack.await.unwrap();
    rt.shutdown().await.unwrap();
}
#[tokio::test]
async fn approval_is_fail_closed() {
    let (queue, mut rx) = ApprovalQueue::new(1, Duration::from_millis(30)).unwrap();
    let ask = || queue.ask("commit", serde_json::Value::Null);
    let (result, approved) = tokio::join!(ask(), async { rx.recv().await.unwrap().decide(true) });
    assert!(approved);
    result.unwrap();
    assert_eq!(ask().await, Err(Error::Timeout));
    assert!(rx.recv().await.unwrap().expired());
    drop(rx);
    assert_eq!(ask().await, Err(Error::Denied));
}
#[tokio::test]
async fn validate_isolated_edits_and_detect_conflicts() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("a");
    std::fs::write(&file, "baseline").unwrap();
    let rt = Runtime::with_executor(Config::default(), |j| async move {
        tokio::fs::write(j.cwd.unwrap().join("a"), j.prompt.as_bytes()).await?;
        Ok(Output::default())
    })
    .await
    .unwrap();
    let proposal = rt.propose(root.path(), Job::new("candidate"), &[]).await.unwrap();
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "baseline");
    let other = rt.propose(root.path(), Job::new("other"), &[]).await.unwrap();
    assert!(matches!(proposal.patch.merge(&other.patch), Err(Error::Conflict)));
    let done = proposal.commit().await.unwrap();
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "candidate");
    assert!(matches!(other.commit().await, Err(Error::Conflict)));
    done.patch.inverse().apply(root.path()).await.unwrap();
    let bad =
        Validation { program: "rustc".into(), args: vec!["--invalid-flag".into()], timeout: Duration::from_secs(10) };
    assert!(matches!(rt.transaction(root.path(), Job::new("reject"), &[bad]).await, Err(Error::Validation)));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "baseline");
    rt.transaction(root.path(), Job::new("accepted"), &[]).await.unwrap();
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "accepted");
    rt.shutdown().await.unwrap();
}
#[cfg(feature = "dashboard")]
#[tokio::test]
async fn dashboard_only_exposes_metadata_on_loopback() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let rt = Runtime::with_executor(Config::default(), echo).await.unwrap();
    rt.run(Job::new("private prompt")).await.unwrap();
    assert!(matches!(rt.dashboard("0.0.0.0:0".parse().unwrap()).await, Err(Error::Invalid)));
    let ui = rt.dashboard("127.0.0.1:0".parse().unwrap()).await.unwrap();
    for (path, expected) in [("/", "Runtime overview"), ("/metrics", "Succeeded")] {
        let mut socket = tokio::net::TcpStream::connect(ui.address).await.unwrap();
        socket
            .write_all(format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut response = String::new();
        socket.read_to_string(&mut response).await.unwrap();
        assert!(response.contains(expected) && !response.contains("private prompt"));
    }
    ui.shutdown().await.unwrap();
    rt.shutdown().await.unwrap();
}

#[tokio::test]
async fn rejection_escalates_and_review_precedes_admission() {
    let rt = Runtime::with_executor(Default::default(), echo).await.unwrap();
    let result = rt.run_checked(Job::new("brief"), |o| o.model == "sonnet").await.unwrap();
    assert_eq!(result.model, "sonnet");
    assert_eq!(rt.metrics().succeeded, 2);
    let (client, mut operator) = ApprovalQueue::new(1, Duration::from_secs(1)).unwrap();
    let (result, _) = tokio::join!(rt.run_approved(Job::new("sensitive"), &client), async {
        operator.recv().await.unwrap().decide(false);
    });
    assert_eq!(result, Err(Error::Denied));
    assert_eq!(rt.metrics().spent, 50);
    rt.shutdown().await.unwrap();
}
#[tokio::test]
async fn staged_selection_and_disjoint_merge() {
    let root = tempfile::tempdir().unwrap();
    let next = Arc::new(AtomicUsize::new(0));
    let rt = Runtime::with_executor(Default::default(), move |job| {
        let index = next.fetch_add(1, Ordering::SeqCst);
        async move {
            tokio::fs::write(job.cwd.unwrap().join(job.prompt), index.to_string()).await?;
            Ok(Output { tokens: index as u64, ..Default::default() })
        }
    })
    .await
    .unwrap();
    let first = rt.best_proposal(root.path(), Job::new("one"), &[], 3, |p| p.output.tokens as f64).await.unwrap();
    let second = rt.propose(root.path(), Job::new("two"), &[]).await.unwrap();
    assert!(!root.path().join("one").exists());
    let patch = first.patch.merge(&second.patch).unwrap();
    patch.apply(root.path()).await.unwrap();
    assert_eq!(std::fs::read_to_string(root.path().join("one")).unwrap(), "2");
    assert_eq!(std::fs::read_to_string(root.path().join("two")).unwrap(), "3");
    patch.inverse().apply(root.path()).await.unwrap();
    assert!(!root.path().join("two").exists());
    rt.shutdown().await.unwrap();
}

#[tokio::test]
async fn team_review_map_reduce_and_pairwise_selection() {
    let rt = Runtime::with_executor(Config::default(), |mut j| {
        let system = j.append_system_prompt.as_deref().unwrap();
        assert!(system.starts_with("Role: "));
        assert!(!system.contains("example") && !system.contains("Draft from"));
        assert!(!j.prompt.contains("Role: ") && !j.prompt.contains("reviewer"));
        if j.prompt.contains("Reply only 1 or 2") {
            j.prompt = "2".into();
        }
        echo(j)
    })
    .await
    .unwrap();
    let mut team = Team::default();
    team.add("a", "author", None).unwrap();
    team.add("b", "reviewer", None).unwrap();
    let review = team.run(&rt, Job::new("example"), Strategy::Critic).await.unwrap();
    assert!(review[0].1.text.contains("Review this draft"));
    team.add("judge", "decide", None).unwrap();
    let winners = team.run(&rt, Job::new("example"), Strategy::Tournament).await.unwrap();
    assert_eq!(winners[0].0, "b");
    let outputs = team.run(&rt, Job::new("red\nblue\ngreen"), Strategy::MapReduce).await.unwrap();
    assert_eq!(outputs.len(), 3);
    assert!(!outputs[0].1.text.contains("blue"));
    assert!(outputs[2].1.text.contains("Draft from b"));
    rt.shutdown().await.unwrap();
}

#[tokio::test]
async fn journal_recovers_unsnapshotted_changes_and_ignores_incomplete_tail() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.json");
    let recovered = dir.path().join("recovered.json");
    let rt = Runtime::with_executor(Config { storage: Some(path.clone()), ..Default::default() }, echo).await.unwrap();
    let base = std::fs::read(&path).unwrap();
    let done = rt.submit(Job::new("completed")).await.unwrap();
    done.join().await.unwrap();
    rt.remember("project", "lang", "rust").await.unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), base);
    let mut changes = std::fs::read(dir.path().join("state.json.journal")).unwrap();
    assert!(!changes.is_empty());
    rt.shutdown().await.unwrap();

    std::fs::write(&recovered, base).unwrap();
    let journal = dir.path().join("recovered.json.journal");
    changes.extend_from_slice(b"[5,{\"Task\"");
    std::fs::write(&journal, &changes).unwrap();
    let config = Config { storage: Some(recovered), ..Default::default() };
    for _ in 0..2 {
        let rt = Runtime::with_executor(config.clone(), |_| std::future::pending()).await.unwrap();
        assert_eq!(rt.task(done.id()).await.unwrap().join().await.unwrap().text, "completed");
        assert_eq!(rt.recall("project").await.unwrap()["lang"], "rust");
        assert_eq!(rt.metrics().spent, 25);
        rt.shutdown().await.unwrap();
        assert_eq!(std::fs::metadata(&journal).unwrap().len(), 0);
        // A crash after checkpoint replacement could leave the old journal intact.
        std::fs::write(&journal, &changes).unwrap();
    }
}

#[tokio::test]
async fn pruning_preserves_active_tasks_handles_and_accounting_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { storage: Some(dir.path().join("state")), concurrency: 1, ..Default::default() };
    let gate = Arc::new(Notify::new());
    let release = gate.clone();
    let rt = Runtime::with_executor(config.clone(), move |j| {
        let gate = gate.clone();
        async move {
            if j.prompt == "active" {
                gate.notified().await;
            }
            echo(j).await
        }
    })
    .await
    .unwrap();
    let old = rt.submit(Job::new("old")).await.unwrap();
    old.join().await.unwrap();
    let active = rt.submit(Job::new("active")).await.unwrap();
    let pending = rt.submit(Job::new("queued")).await.unwrap();
    assert_eq!(rt.prune_completed(0).await.unwrap(), 1);
    assert_eq!(old.join().await.unwrap().text, "old");
    assert!(matches!(rt.task(old.id()).await, Err(Error::Missing)));
    release.notify_one();
    assert_eq!(active.join().await.unwrap().text, "active");
    assert_eq!(pending.join().await.unwrap().text, "queued");
    assert_eq!(rt.prune_completed(1).await.unwrap(), 1);
    rt.shutdown().await.unwrap();
    let rt = Runtime::with_executor(config, echo).await.unwrap();
    assert_eq!(rt.history().await.unwrap().len(), 1);
    assert_eq!((rt.metrics().succeeded, rt.metrics().spent, rt.metrics().tokens), (3, 75, 21));
    for budget in [
        Budget { total: Some(90), ..Default::default() },
        Budget { daily: Some(90), ..Default::default() },
        Budget { owners: [("default".into(), 90)].into(), ..Default::default() },
    ] {
        rt.set_budget(budget).await.unwrap();
        let mut job = Job::new("too much");
        job.cap = 25;
        assert_eq!(rt.run(job).await, Err(Error::Budget));
    }
    rt.shutdown().await.unwrap();
}

#[tokio::test]
async fn history_is_bounded_and_transitions_journal_the_job_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state");
    let config = Config { storage: Some(path.clone()), retain: Some(2), ..Default::default() };
    let rt = Runtime::with_executor(config, echo).await.unwrap();
    // Queued, running and succeeded are three commits; the prompt is in one.
    let big = rt.submit(Job::new("x".repeat(100_000))).await.unwrap();
    big.join().await.unwrap();
    let journal = std::fs::metadata(dir.path().join("state.journal")).unwrap().len();
    assert!((100_000..250_000).contains(&journal), "journal holds {journal} bytes");
    for i in 0..40 {
        rt.run(Job::new(format!("job {i}"))).await.unwrap();
    }
    let kept = rt.history().await.unwrap().len();
    assert!(kept <= 2 + 16 + 1, "{kept} records kept");
    assert_eq!(rt.recent(1).await.unwrap().len(), 1);
    assert_eq!(rt.metrics().succeeded, 41);
    // A handle outlives its pruned record.
    assert_eq!(big.join().await.unwrap().text.len(), 100_000);
    assert!(matches!(rt.task(big.id()).await, Err(Error::Missing)));
    rt.shutdown().await.unwrap();
}

/// A stand-in model: `strong` solves every sum, any other model only those
/// under ten; without the `Calc` tool nobody solves anything. A combining
/// job answers with the best of the results it was given.
fn solver(job: Job) -> impl Future<Output = Result<Output>> {
    let answer = |text: &str| {
        let sum: u32 = text.split('+').filter_map(|n| n.trim().parse::<u32>().ok()).sum();
        let able = job.model.as_deref() == Some("strong") || sum < 10;
        if able && !job.disallowed_tools.iter().any(|tool| tool == "Calc") { sum.to_string() } else { "?".into() }
    };
    let text = match job.prompt.split_once("\nTask:\n") {
        // Combining: keep a branch result that is a number.
        Some((_, rest)) => rest.lines().find(|line| line.parse::<u32>().is_ok() && !line.contains('+')).unwrap_or("?").into(),
        None if job.prompt.contains("carefully") => answer(job.prompt.lines().next().unwrap()).replace('?', "12"),
        None => answer(job.prompt.lines().next().unwrap()),
    };
    std::future::ready(Ok(Output { text, cost: 10, tokens: 1, model: job.model.unwrap_or_default(), ..Default::default() }))
}

#[tokio::test]
async fn experiments_compare_variants_case_by_case() {
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = calls.clone();
    let rt = Runtime::with_executor(Config { concurrency: 4, ..Default::default() }, move |job| {
        counted.fetch_add(1, Ordering::Relaxed);
        solver(job)
    })
    .await
    .unwrap();
    let exact = |case: Arc<Case>, out: Output| async move { f64::from(out.text == case.expected) };
    let sums = [("1+2", "3"), ("6+6", "12"), ("2+2", "4"), ("9+9", "18"), ("7+8", "15"), ("3+4", "7"), ("8+8", "16")];
    let cases = || sums.iter().map(|(sum, total)| Case { job: Job::new(*sum), expected: (*total).into() }).collect();

    // A new model, and a tool taken away, against the jobs as they are.
    let report = Experiment::new(cases())
        .variant(Variant::model("strong"))
        .variant(Variant::without("no-calc", &["Calc"]))
        .runs(2)
        .run(&rt, exact)
        .await
        .unwrap();
    assert_eq!(report.baseline, "baseline");
    let strong = &report.versus["strong"];
    assert_eq!((strong.verdict, strong.wins, strong.losses, strong.ties), (Verdict::Better, 4, 0, 3));
    assert_eq!(strong.cost_ratio, Some(1.));
    assert!(strong.interval.0 > 0.);
    let ablated = &report.versus["no-calc"];
    assert_eq!((ablated.verdict, ablated.wins, ablated.losses), (Verdict::Worse, 0, 3));
    assert_eq!(ablated.deltas, [-1., 0., -1., 0., 0., -1., 0.]);
    assert_eq!((report.scores["strong"].mean_score, report.scores["strong"].runs), (1., 14));

    // Fork into two approaches and combine: better answers, three jobs each.
    let report = Experiment::new(cases())
        .variant(Variant::fork_and_combine("forked", &["Answer directly.", "Work carefully."], "Pick the right result."))
        .run(&rt, exact)
        .await
        .unwrap();
    let forked = &report.versus["forked"];
    assert_eq!((forked.wins, forked.losses), (1, 0));
    assert_eq!(forked.verdict, Verdict::Inconclusive);
    assert_eq!(forked.cost_ratio, Some(3.));

    // One role of a team on another model.
    let mut team = Team::default();
    team.add("solver", "solve", None).unwrap();
    assert_eq!(team.with_model("nobody", "strong").err(), Some(Error::Missing));
    let report = Experiment::new(cases())
        .baseline(Variant::team("team", team.clone(), Strategy::Parallel))
        .variant(Variant::team("team-strong", team.with_model("solver", "strong").unwrap(), Strategy::Parallel))
        .run(&rt, exact)
        .await
        .unwrap();
    assert_eq!((report.baseline.as_str(), report.versus["team-strong"].verdict), ("team", Verdict::Better));

    // Against work already done: the stored outputs are the baseline, and
    // only the variant runs.
    let past = rt.past(1000).await.unwrap();
    let plain: Vec<Past> = past.into_iter().filter(|done| done.job.prompt.len() == 3 && done.job.model.is_none()).take(20).collect();
    assert!(plain.len() >= 7);
    let before = calls.load(Ordering::Relaxed);
    let same = |case: Arc<Case>, out: Output| async move {
        let sum: u32 = case.job.prompt.split('+').map(|n| n.parse::<u32>().unwrap()).sum();
        f64::from(out.text == sum.to_string())
    };
    let replayed = Experiment::from_past(plain.clone()).variant(Variant::model("strong")).run(&rt, same).await.unwrap();
    assert_eq!(calls.load(Ordering::Relaxed) - before, plain.len());
    assert_eq!((replayed.baseline.as_str(), replayed.scores["recorded"].runs), ("recorded", plain.len()));
    assert_eq!(replayed.versus["strong"].losses, 0);
    assert!(replayed.versus["strong"].wins > 0);

    // A model as the scorer.
    let judged = Runtime::with_executor(Config::default(), |job| {
        let grade = if job.prompt.contains("<answer>\ngood\n</answer>") { "9" } else { "no idea" };
        assert_eq!(job.tools, Some(vec![]));
        std::future::ready(Ok(Output { text: grade.into(), ..Default::default() }))
    })
    .await
    .unwrap();
    let grader = judge(&judged, Some("strong".into()), "Prefer short answers.");
    let case = Arc::new(Case { job: Job::new("task"), expected: "reference".into() });
    assert_eq!(grader(case.clone(), Output { text: "good".into(), ..Default::default() }).await, 0.9);
    assert!(grader(case, Output { text: "bad".into(), ..Default::default() }).await.is_nan());

    // Nothing to compare, or two variants with one name.
    assert_eq!(Experiment::new(cases()).run(&rt, exact).await.err(), Some(Error::Invalid));
    let twice = Experiment::new(cases()).variant(Variant::unchanged("baseline"));
    assert_eq!(twice.run(&rt, exact).await.err(), Some(Error::Invalid));
    rt.shutdown().await.unwrap();
    judged.shutdown().await.unwrap();
}
