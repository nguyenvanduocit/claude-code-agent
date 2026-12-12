use super::*;
use std::collections::{BTreeMap, HashMap};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinSet,
};

/// Typed message with an optional processing acknowledgement.
pub struct Letter<T> {
    /// Sender supplied by the host.
    pub from: String,
    /// Typed application data.
    pub body: T,
    ack: oneshot::Sender<()>,
}
impl<T> Letter<T> {
    /// Confirm processing to the sender.
    pub fn acknowledge(self) {
        let _ = self.ack.send(());
    }
}
/// Named, bounded in-memory channels for agent workers.
pub struct Mailbox<T> {
    senders: HashMap<String, mpsc::Sender<Letter<T>>>,
}
impl<T> Default for Mailbox<T> {
    fn default() -> Self {
        Self { senders: HashMap::new() }
    }
}
impl<T> Mailbox<T> {
    /// Register one consumer for a unique name.
    pub fn register(&mut self, name: &str, capacity: usize) -> Result<mpsc::Receiver<Letter<T>>> {
        if capacity == 0 || capacity > tokio::sync::Semaphore::MAX_PERMITS || name.is_empty() {
            return Err(Error::Invalid);
        }
        if self.senders.get(name).is_some_and(|s| !s.is_closed()) {
            return Err(Error::Conflict);
        }
        let (tx, rx) = mpsc::channel(capacity);
        // Names whose consumer is gone are dropped, not kept forever.
        self.senders.retain(|_, sender| !sender.is_closed());
        self.senders.insert(name.into(), tx);
        Ok(rx)
    }
    /// Enqueue with backpressure. The returned receiver resolves after acknowledgement.
    pub async fn send(&self, from: &str, to: &str, body: T) -> Result<oneshot::Receiver<()>> {
        let tx = self.senders.get(to).ok_or(Error::Missing)?;
        let (ack, rx) = oneshot::channel();
        tx.send(Letter { from: from.into(), body, ack }).await.map_err(|_| Error::Closed)?;
        Ok(rx)
    }
}
/// Team execution strategy.
#[derive(Clone, Copy, Debug)]
pub enum Strategy {
    /// Feed each member's output into the next.
    Sequential,
    /// Gather independent answers in registration order.
    Parallel,
    /// Return the first successful answer and cancel the rest.
    Race,
    /// Independent draft round followed by a critique round.
    Debate,
    /// Return the most frequent trimmed answer, ties favor earlier members.
    Consensus,
    /// Last member synthesizes the preceding independent results.
    Supervisor,
    /// Author, reviewer and revision. Requires exactly two roles.
    Critic,
    /// Last member judges pairs of drafts until one remains. Requires at least three roles.
    Tournament,
    /// Distribute input lines among workers. The last member reduces their answers.
    MapReduce,
}
#[derive(Clone)]
struct Member {
    name: String,
    instructions: String,
    model: Option<String>,
}
/// Named team using the same runtime budgets, priority queue and cancellation.
#[derive(Default, Clone)]
pub struct Team {
    members: Vec<Member>,
}
impl Team {
    /// Add a unique role. Instructions are appended to the system prompt.
    pub fn add(&mut self, name: &str, instructions: &str, model: Option<String>) -> Result<()> {
        if name.is_empty() || self.members.iter().any(|m| m.name == name) {
            return Err(Error::Invalid);
        }
        self.members.push(Member { name: name.into(), instructions: instructions.into(), model });
        Ok(())
    }
    /// The same team with one role run by another model: the candidate
    /// side of an [`Experiment`] that tries a model in one position.
    pub fn with_model(&self, role: &str, model: &str) -> Result<Self> {
        let mut team = self.clone();
        let member = team.members.iter_mut().find(|m| m.name == role).ok_or(Error::Missing)?;
        member.model = Some(model.into());
        Ok(team)
    }
    /// Execute the team. Every participant and round is a separate billed job.
    /// Returns selected answers in registration order.
    pub async fn run(&self, runtime: &Runtime, job: Job, strategy: Strategy) -> Result<Vec<(String, Output)>> {
        if self.members.is_empty() {
            return Err(Error::Invalid);
        }
        let role = |member: &Member| {
            let mut task = job.clone();
            if let Some(model) = &member.model {
                task.model = Some(model.clone());
            }
            let system = task.append_system_prompt.get_or_insert_with(String::new);
            if !system.is_empty() {
                system.push('\n');
            }
            system.push_str("Role: ");
            system.push_str(&member.name);
            system.push('\n');
            system.push_str(&member.instructions);
            task
        };
        let build = |member: &Member, context: &str| {
            let mut task = role(member);
            if !context.is_empty() {
                task.prompt.push('\n');
                task.prompt.push_str(context);
            }
            task
        };
        let mut answers = Vec::new();
        if matches!(strategy, Strategy::Sequential) {
            let mut previous = String::new();
            for member in &self.members {
                let out = runtime.run(build(member, &previous)).await?;
                previous = format!("Previous output:\n{}", out.text);
                answers.push((member.name.clone(), out));
            }
            return Ok(answers);
        }
        if matches!(strategy, Strategy::Critic) {
            let [author, critic] = self.members.as_slice() else {
                return Err(Error::Invalid);
            };
            let draft = runtime.run(build(author, "Prepare a draft.")).await?;
            let review = runtime.run(build(critic, &format!("Review this draft:\n{}", draft.text))).await?;
            let revised = runtime
                .run(build(author, &format!("Revise this draft:\n{}\nReview:\n{}", draft.text, review.text)))
                .await?;
            return Ok(vec![(author.name.clone(), revised), (critic.name.clone(), review)]);
        }
        let count = self.members.len()
            - usize::from(matches!(strategy, Strategy::Supervisor | Strategy::Tournament | Strategy::MapReduce));
        if matches!(strategy, Strategy::Tournament) && count < 2 {
            return Err(Error::Invalid);
        }
        if count == 0 {
            return Err(Error::Invalid);
        }
        let mut context = String::new();
        for _ in 0..=usize::from(matches!(strategy, Strategy::Debate)) {
            let jobs = if matches!(strategy, Strategy::MapReduce) {
                let mut partitions = vec![Vec::new(); count];
                for (i, line) in job.prompt.lines().enumerate() {
                    partitions[i % count].push(line);
                }
                self.members[..count]
                    .iter()
                    .zip(partitions)
                    .filter(|(_, part)| !part.is_empty())
                    .map(|(m, part)| {
                        let mut task = role(m);
                        task.prompt = format!("Input partition:\n{}", part.join("\n"));
                        task
                    })
                    .collect()
            } else {
                self.members[..count].iter().map(|m| build(m, &context)).collect()
            };
            let results = runtime.batch(jobs, matches!(strategy, Strategy::Race)).await?;
            answers = results
                .into_iter()
                .map(|(index, result)| result.map(|r| (self.members[index].name.clone(), r)))
                .collect::<Result<_>>()?;
            context = answers
                .iter()
                .map(|(name, out)| format!("Draft from {name}:\n{}", out.text))
                .collect::<Vec<_>>()
                .join("\n");
            if matches!(strategy, Strategy::Debate) {
                context.insert_str(0, "Critique the drafts and revise your answer.\n");
            }
        }
        match strategy {
            Strategy::Tournament => {
                let judge = &self.members[count];
                while answers.len() > 1 {
                    let mut candidates = answers.into_iter();
                    let mut winners = Vec::new();
                    while let Some(left) = candidates.next() {
                        let Some(right) = candidates.next() else {
                            winners.push(left);
                            break;
                        };
                        let question = format!(
                            "Choose the stronger draft. Reply only 1 or 2.\n1: {}\n2: {}",
                            left.1.text, right.1.text
                        );
                        let decision = runtime.run(build(judge, &question)).await?;
                        winners.push(match decision.text.trim() {
                            "1" => left,
                            "2" => right,
                            _ => return Err(Error::Validation),
                        });
                    }
                    answers = winners;
                }
            }
            Strategy::Supervisor | Strategy::MapReduce => {
                let supervisor = &self.members[count];
                let out =
                    runtime.run(build(supervisor, &format!("Synthesize the following drafts:\n{context}"))).await?;
                answers.push((supervisor.name.clone(), out));
            }
            Strategy::Consensus => {
                let mut votes = HashMap::new();
                for (_, o) in &answers {
                    *votes.entry(o.text.trim()).or_insert(0usize) += 1;
                }
                let index = answers
                    .iter()
                    .enumerate()
                    .rev()
                    .max_by_key(|(_, (_, o))| votes[o.text.trim()])
                    .map(|(i, _)| i)
                    .ok_or(Error::Missing)?;
                answers = vec![answers.remove(index)];
            }
            _ => {}
        }
        Ok(answers)
    }
}

/// Evaluation data. A case may specify a branch, budget and owner.
#[derive(Clone)]
pub struct Case {
    /// Candidate input.
    pub job: Job,
    /// Reference answer supplied to the scorer.
    pub expected: String,
}
/// Aggregate per-model evaluation metrics. Failed tasks score zero.
#[derive(Default, Clone, Debug, PartialEq, Serialize, serde::Deserialize)]
pub struct Evaluation {
    /// Total runs, including failures.
    pub runs: usize,
    /// Completed runs.
    pub completed: usize,
    /// Mean host score.
    pub mean_score: f64,
    /// Cost reported by successful runs, in micro-USD.
    pub cost: u64,
    /// Sum of successful execution times in milliseconds.
    pub elapsed_ms: u64,
    /// Tokens reported by successful runs.
    pub tokens: u64,
}
/// How much worse than its baseline a model may get before
/// [`regressions`] reports it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tolerance {
    /// Largest accepted drop of the mean score. Default 0.02.
    pub score: f64,
    /// Largest accepted drop of the share of completed runs. Default 0.
    pub completion: f64,
    /// Largest accepted growth of the cost per completed run, as a share
    /// of the baseline (0.2 is 20 %). Default `None`: cost is not compared.
    pub cost: Option<f64>,
}

impl Default for Tolerance {
    fn default() -> Self {
        Self { score: 0.02, completion: 0.0, cost: None }
    }
}

/// One measure of a model that got worse than its baseline allows.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Regression {
    /// The model.
    pub model: String,
    /// `score`, `completion`, `cost`, or `missing` for a baseline model
    /// the current report does not hold.
    pub metric: &'static str,
    /// The baseline's value.
    pub baseline: f64,
    /// The current value.
    pub current: f64,
}

/// Compare an [`evaluate`](Runtime::evaluate) report with a saved one, as
/// a gate in CI: run the same cases, load the baseline (an [`Evaluation`]
/// map serializes to JSON) and fail the build unless the result is empty.
/// Models only in `current` are not compared. This is a threshold on
/// means, not a significance test: use enough runs for the means to hold
/// still, and a tolerance wider than their run-to-run spread.
#[must_use]
pub fn regressions(
    baseline: &BTreeMap<String, Evaluation>,
    current: &BTreeMap<String, Evaluation>,
    tolerance: Tolerance,
) -> Vec<Regression> {
    let share = |row: &Evaluation| if row.runs == 0 { 0.0 } else { row.completed as f64 / row.runs as f64 };
    let unit_cost = |row: &Evaluation| if row.completed == 0 { 0.0 } else { row.cost as f64 / row.completed as f64 };
    let mut found = vec![];
    for (model, before) in baseline {
        let mut report = |metric, baseline, current| found.push(Regression { model: model.clone(), metric, baseline, current });
        let Some(now) = current.get(model) else {
            report("missing", before.mean_score, 0.0);
            continue;
        };
        if now.mean_score < before.mean_score - tolerance.score {
            report("score", before.mean_score, now.mean_score);
        }
        if share(now) < share(before) - tolerance.completion {
            report("completion", share(before), share(now));
        }
        if let Some(growth) = tolerance.cost
            && unit_cost(now) > unit_cost(before) * (1.0 + growth)
        {
            report("cost", unit_cost(before), unit_cost(now));
        }
    }
    found
}

impl Runtime {
    async fn batch(&self, jobs: Vec<Job>, race: bool) -> Result<Vec<(usize, Result<Output>)>> {
        let mut workers = JoinSet::new();
        for (i, job) in jobs.into_iter().enumerate() {
            let rt = self.clone();
            workers.spawn(async move { (i, rt.run(job).await) });
        }
        let mut results = Vec::new();
        while let Some(join) = workers.join_next().await {
            let pair = join.map_err(|_| Error::Execution)?;
            if race && pair.1.is_ok() {
                workers.shutdown().await;
                return Ok(vec![pair]);
            }
            results.push(pair);
        }
        results.sort_by_key(|(i, _)| *i);
        Ok(results)
    }
    /// Run N independent attempts and return the highest finite score. Failed
    /// candidates are ignored. Equal scores prefer the earlier candidate.
    pub async fn best_of(&self, job: Job, n: usize, score: impl Fn(&Output) -> f64) -> Result<Output> {
        if n == 0 {
            return Err(Error::Invalid);
        }
        // At most `concurrency` candidates exist at a time, each scored as it
        // finishes: `n` copies of the job and `n` outputs are never held.
        let mut best: Option<(f64, usize, Output)> = None;
        let mut last: Option<(usize, Error)> = None;
        let mut pending = 0..n;
        let mut workers = JoinSet::new();
        loop {
            while workers.len() < self.window.max(1) {
                let Some(i) = pending.next() else { break };
                let (rt, job) = (self.clone(), job.clone());
                workers.spawn(async move { (i, rt.run(job).await) });
            }
            let Some(join) = workers.join_next().await else { break };
            match join.map_err(|_| Error::Execution)? {
                (i, Ok(out)) => {
                    let value = score(&out);
                    let better = |(top, at, _): &(f64, usize, Output)| value > *top || (value == *top && i < *at);
                    if value.is_finite() && best.as_ref().is_none_or(better) {
                        best = Some((value, i, out));
                    }
                }
                (i, Err(e)) => {
                    if last.as_ref().is_none_or(|(at, _)| i > *at) {
                        last = Some((i, e));
                    }
                }
            }
        }
        best.map(|(_, _, out)| out).ok_or(last.map_or(Error::Execution, |(_, e)| e))
    }
    /// Compare models on the same cases. Runs sequentially to avoid resource
    /// contention. The scorer should be deterministic and return a finite value.
    pub async fn evaluate(
        &self,
        cases: &[Case],
        models: &[&str],
        runs: usize,
        score: impl Fn(&Output, &str) -> f64,
    ) -> Result<BTreeMap<String, Evaluation>> {
        if cases.is_empty() || models.is_empty() || runs == 0 {
            return Err(Error::Invalid);
        }
        let mut report = BTreeMap::new();
        for &model in models {
            if model.is_empty() || report.contains_key(model) {
                return Err(Error::Invalid);
            }
            let mut row = Evaluation::default();
            for case in cases {
                for _ in 0..runs {
                    let mut job = case.job.clone();
                    job.model = Some(model.into());
                    row.runs += 1;
                    if let Ok(out) = self.run(job).await {
                        let value = score(&out, &case.expected);
                        if !value.is_finite() {
                            return Err(Error::Invalid);
                        }
                        row.mean_score += value;
                        row.completed += 1;
                        row.cost = row.cost.saturating_add(out.cost);
                        row.elapsed_ms = row.elapsed_ms.saturating_add(out.elapsed_ms);
                        row.tokens = row.tokens.saturating_add(out.tokens);
                    }
                }
            }
            row.mean_score /= row.runs as f64;
            report.insert(model.into(), row);
        }
        Ok(report)
    }
}

#[cfg(test)]
mod gate_tests {
    use super::{regressions, Evaluation, Tolerance};
    use std::collections::BTreeMap;

    #[test]
    fn only_drops_past_the_tolerance_are_reported() {
        let row = |mean_score, completed, cost| Evaluation { runs: 10, completed, mean_score, cost, ..Default::default() };
        let baseline = BTreeMap::from([
            ("a".to_string(), row(0.9, 10, 1000)),
            ("b".to_string(), row(0.8, 10, 1000)),
            ("gone".to_string(), row(0.5, 10, 0)),
        ]);
        let current = BTreeMap::from([
            // Within the tolerance on every measure.
            ("a".to_string(), row(0.89, 10, 1100)),
            // Worse on all three.
            ("b".to_string(), row(0.7, 8, 1200)),
            ("new".to_string(), row(0.1, 1, 0)),
        ]);
        let tolerance = Tolerance { cost: Some(0.2), ..Default::default() };
        let found: Vec<_> = regressions(&baseline, &current, tolerance).into_iter().map(|r| (r.model, r.metric)).collect();
        let expected = [("b", "score"), ("b", "completion"), ("b", "cost"), ("gone", "missing")];
        assert_eq!(found, expected.map(|(model, metric)| (model.to_string(), metric)));
        assert!(regressions(&baseline, &baseline, Tolerance::default()).is_empty());
    }
}
