//! Build this example and point a stream-json harness at target/debug/examples/proxy.
use claude_code_agent::proxy::{Action, Direction};
use claude_code_agent::{HookOutput, HookRegistry, Proxy};

fn main() {
    let mut hooks = HookRegistry::new();
    hooks.on_pre_tool_use(|payload| async move {
        eprintln!(
            "proxy: tool {}",
            payload.tool_name.as_deref().unwrap_or("?")
        );
        HookOutput::allow()
    });

    Proxy::default()
        .hooks(hooks)
        .intercept(|direction, mut frame| async move {
            if direction == Direction::ToClaude
                && frame["type"] == "control_request"
                && frame["request"]["subtype"] == "initialize"
            {
                let prompt = &mut frame["request"]["appendSystemPrompt"];
                let existing = prompt.as_str().unwrap_or_default();
                *prompt = format!("{existing}\nAnswer in Vietnamese.").into();
                return Ok(Action::Replace(frame));
            }
            Ok(Action::Forward)
        })
        .main()
}
