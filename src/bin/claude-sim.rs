//! A scripted stand-in for the `claude` executable, for testing any harness
//! that launches Claude Code in stream-json mode.
//!
//! - `CLAUDE_SIM_SCRIPT`: path of a JSON script (see `simulator::Script`).
//!   Without one, every prompt is answered with its own text.
//! - `CLAUDE_SIM_REPORT`: path the report is written to at exit, as JSON:
//!   the prompts and control answers received, and each protocol violation.
//! - `CLAUDE_SIM_STRICT=1`: exit with code 3 when the host broke the protocol.
//!
//! CLI flags are accepted and ignored, except `--version` and `--resume <id>`.
use claude_code_agent::simulator::{Script, Simulator, Step, Turn};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let script = match std::env::var_os("CLAUDE_SIM_SCRIPT") {
        Some(path) => match std::fs::read_to_string(&path).map_err(|e| e.to_string()).and_then(|text| {
            Script::parse(&text).map_err(|e| e.to_string())
        }) {
            Ok(script) => script,
            Err(e) => {
                eprintln!("claude-sim: {}: {e}", path.to_string_lossy());
                std::process::exit(2);
            }
        },
        None => Script::new().fallback(Turn::new().step(Step::Text("$prompt".into()))),
    };
    if args.iter().any(|arg| arg == "--version" || arg == "-v") {
        println!("{} (Claude Code simulator)", script.version);
        return;
    }
    let resume = args
        .iter()
        .position(|arg| arg == "--resume" || arg == "-r")
        .and_then(|at| args.get(at + 1))
        .cloned();

    let simulator = Simulator::new(script);
    simulator.launch(resume);
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_time().build() {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("claude-sim: {e}");
            std::process::exit(2);
        }
    };
    let mut code = runtime.block_on(simulator.serve(tokio::io::stdin(), tokio::io::stdout()));
    let report = simulator.report();
    if let Some(path) = std::env::var_os("CLAUDE_SIM_REPORT")
        && let Err(e) = serde_json::to_string_pretty(&report).map_err(|e| e.to_string()).and_then(|json| {
            std::fs::write(&path, json).map_err(|e| e.to_string())
        })
    {
        eprintln!("claude-sim: {}: {e}", path.to_string_lossy());
    }
    for violation in &report.violations {
        eprintln!("claude-sim: {} (line {}): {}", violation.rule, violation.line, violation.detail);
    }
    if code == 0 && !report.violations.is_empty() && std::env::var("CLAUDE_SIM_STRICT").is_ok_and(|v| v == "1") {
        code = 3;
    }
    // Not a return: the runtime would wait for the thread blocked on stdin.
    std::process::exit(code);
}
