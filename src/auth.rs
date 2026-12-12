//! Interactive authentication through the selected Claude Code installation.
//! The CLI owns browser interaction and credential storage.
use std::io;
use std::process::Stdio;

use tokio::process::Command;

use crate::SessionOptions;

/// Which sign-in flow to start with `claude auth login`.
#[derive(Clone, Copy, Debug, Default)]
pub enum LoginMethod {
    /// Use the CLI's default flow.
    #[default]
    Default,
    /// Sign in with a Claude subscription.
    ClaudeAi,
    /// Sign in through Anthropic Console.
    Console,
    /// Sign in with single sign-on.
    Sso,
}

/// Authentication commands for the binary, environment and cwd of a session.
/// Construct with [`SessionOptions::auth`]. No session or model turn is needed.
pub struct ClaudeAuth<'a>(&'a SessionOptions);

impl SessionOptions {
    /// Manage the CLI login used when launching new sessions with these options.
    pub fn auth(&self) -> ClaudeAuth<'_> {
        ClaudeAuth(self)
    }
}

impl ClaudeAuth<'_> {
    fn command(&self, action: &str) -> Command {
        let opts = self.0;
        let mut cmd = Command::new(&opts.binary);
        if opts.clear_env {
            cmd.env_clear();
        }
        if let Some(cwd) = &opts.cwd {
            cmd.current_dir(cwd);
        }
        cmd.envs(opts.env.iter().map(|(k, v)| (k, v)));
        cmd.args(["auth", action]).kill_on_drop(true);
        cmd
    }

    /// Check `claude auth status --json`. Discard account details and diagnostics.
    pub async fn logged_in(&self) -> io::Result<bool> {
        #[derive(serde::Deserialize)]
        struct Status {
            #[serde(rename = "loggedIn")]
            logged_in: bool,
        }
        let output = self
            .command("status")
            .arg("--json")
            .stdin(Stdio::null())
            .output()
            .await?;
        // A signed-out CLI returns valid JSON and exits with status 1.
        match serde_json::from_slice::<Status>(&output.stdout) {
            Ok(s)
                if output.status.success() || (!s.logged_in && output.status.code() == Some(1)) =>
            {
                Ok(s.logged_in)
            }
            _ => Err(io::Error::other(
                "could not determine Claude Code login status",
            )),
        }
    }

    /// Run interactive login in the caller's terminal. The CLI may open a browser.
    pub async fn login(&self, method: LoginMethod) -> io::Result<()> {
        let mut cmd = self.command("login");
        match method {
            LoginMethod::Default => {}
            LoginMethod::ClaudeAi => {
                cmd.arg("--claudeai");
            }
            LoginMethod::Console => {
                cmd.arg("--console");
            }
            LoginMethod::Sso => {
                cmd.arg("--sso");
            }
        }
        if !cmd.status().await?.success() {
            return Err(io::Error::other("Claude Code login failed"));
        }
        Ok(())
    }

    /// Explicitly log out of the selected CLI profile. Affects other users of this profile.
    pub async fn logout(&self) -> io::Result<()> {
        let output = self.command("logout").stdin(Stdio::null()).output().await?;
        if !output.status.success() {
            return Err(io::Error::other("Claude Code logout failed"));
        }
        Ok(())
    }
}
