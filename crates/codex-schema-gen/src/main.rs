//! `table <common.rs>` writes `responses.json`; `generate` writes `src/protocol/`.
//! Run by hand through `scripts/codex-agent/refresh-schema.sh`.

mod emit;
mod schema;
mod table;

use std::path::{Path, PathBuf};

fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("codex-schema-gen: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let agent = Path::new(env!("CARGO_MANIFEST_DIR")).join("../codex-agent");
    let schema = read_json(&agent.join("schema/app-server.schema.json"))?;
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["table", common] => {
            let table = table::build(&read(&PathBuf::from(common))?, &schema)?;
            let text = serde_json::to_string_pretty(&table).map_err(|e| e.to_string())?;
            write(&agent.join("schema/responses.json"), &(text + "\n"))
        }
        ["generate"] => {
            let responses = read_json(&agent.join("schema/responses.json"))?;
            let out = agent.join("src/protocol");
            let mut paths = Vec::new();
            for (name, text) in emit::files(&schema, &responses)? {
                let path = out.join(name);
                write(&path, &text)?;
                paths.push(path);
            }
            let status = std::process::Command::new("rustfmt")
                .args(["--edition", "2024"])
                .args(&paths)
                .status()
                .map_err(|e| format!("rustfmt: {e}"))?;
            status.success().then_some(()).ok_or_else(|| "rustfmt failed".into())
        }
        _ => Err("usage: codex-schema-gen table <common.rs> | generate".into()),
    }
}

fn read(path: &Path) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))
}

fn read_json(path: &Path) -> Result<serde_json::Value, String> {
    serde_json::from_str(&read(path)?).map_err(|e| format!("{}: {e}", path.display()))
}

fn write(path: &Path, text: &str) -> Result<(), String> {
    std::fs::write(path, text).map_err(|e| format!("{}: {e}", path.display()))
}
