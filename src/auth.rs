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

    /// The access token of the claude.ai login the CLI stored, for
    /// [`dictation`](crate::dictation).
    ///
    /// Reads the CLI's own store and never changes it: the login keychain on
    /// macOS, else `.credentials.json` in the CLI's configuration folder. An
    /// expired token is an error, as only the CLI may renew it: run any prompt
    /// with the CLI, then call this again. macOS may ask the user to allow
    /// access to the keychain. A `CLAUDE_CONFIG_DIR` profile on macOS keeps its
    /// login under another keychain name and is not supported; pass its token
    /// to [`AccessToken::new`](crate::dictation::AccessToken::new).
    #[cfg(feature = "dictation")]
    pub async fn access_token(&self) -> io::Result<crate::dictation::AccessToken> {
        #[derive(serde::Deserialize)]
        struct Store {
            #[serde(rename = "claudeAiOauth")]
            login: Option<Login>,
        }
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Login {
            access_token: String,
            /// Milliseconds since the Unix epoch.
            expires_at: u64,
        }
        let store = self.credential_store().await?;
        // The parse error could quote the store's content.
        let store: Store = serde_json::from_slice(&store)
            .map_err(|_| io::Error::other("could not read the stored claude.ai login"))?;
        let login = store.login.ok_or_else(no_login)?;
        let now = std::time::UNIX_EPOCH.elapsed().map_err(io::Error::other)?;
        if u128::from(login.expires_at) <= now.as_millis() {
            return Err(io::Error::other(
                "the stored claude.ai login has expired; use the CLI once to renew it",
            ));
        }
        Ok(crate::dictation::AccessToken::new(login.access_token))
    }

    /// A variable as the CLI would see it.
    #[cfg(feature = "dictation")]
    fn var(&self, name: &str) -> Option<std::ffi::OsString> {
        let set = self.0.env.iter().rev().find(|(key, _)| key == name);
        match set {
            Some((_, value)) => Some(value.into()),
            None if self.0.clear_env => None,
            None => std::env::var_os(name),
        }
        .filter(|value| !value.is_empty())
    }

    #[cfg(feature = "dictation")]
    async fn credential_store(&self) -> io::Result<Vec<u8>> {
        let missing = |name: &str| io::Error::other(format!("{name} is not set"));
        let profile = self.var("CLAUDE_CONFIG_DIR").map(std::path::PathBuf::from);
        if cfg!(target_os = "macos") {
            if profile.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "reading the login of a CLAUDE_CONFIG_DIR profile is not supported on macOS",
                ));
            }
            // Other entries of this service can belong to older logins.
            let user = self.var("USER").ok_or_else(|| missing("USER"))?;
            let output = Command::new("/usr/bin/security")
                .args(["find-generic-password", "-s", "Claude Code-credentials", "-w", "-a"])
                .arg(user)
                .stdin(Stdio::null())
                .kill_on_drop(true)
                .output()
                .await?;
            if output.status.success() {
                return Ok(output.stdout);
            }
        }
        let folder = match profile {
            Some(folder) => folder,
            None => {
                let name = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
                std::path::PathBuf::from(self.var(name).ok_or_else(|| missing(name))?).join(".claude")
            }
        };
        match tokio::fs::read(folder.join(".credentials.json")).await {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Err(no_login()),
            store => store,
        }
    }
}

#[cfg(feature = "dictation")]
fn no_login() -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, "no stored claude.ai login")
}
