//! Slash command metadata from Claude Code's initialize response and commands_changed frames.
use serde_json::Value;

/// A command or skill advertised by the CLI. Names omit the leading slash.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlashCommand {
    pub name: String,
    pub aliases: Vec<String>,
    pub argument_hint: String,
    /// The human description without the CLI's source annotation.
    pub description: String,
}

impl SlashCommand {
    /// Missing lists leave previous offers intact. An explicit empty list removes them.
    #[must_use]
    pub fn listed(data: &Value) -> Option<Vec<Self>> {
        let commands = data.get("commands")?.as_array()?;
        Some(commands.iter().filter_map(Self::parse).collect())
    }

    fn parse(entry: &Value) -> Option<Self> {
        let text = |key: &str| entry.get(key).and_then(Value::as_str).unwrap_or_default();
        let name = text("name").trim().trim_start_matches('/');
        if name.is_empty() {
            return None;
        }
        let description = text("description");
        let aliases = entry
            .get("aliases")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(|alias| alias.trim().trim_start_matches('/'))
            .filter(|alias| !alias.is_empty())
            .map(str::to_owned)
            .collect();
        Some(Self {
            name: name.to_owned(),
            aliases,
            argument_hint: text("argumentHint").to_owned(),
            description: description
                .strip_suffix(text("descriptionEnding"))
                .unwrap_or(description)
                .to_owned(),
        })
    }

    /// Match a complete command word, including an optional slash.
    #[must_use]
    pub fn matches(&self, word: &str) -> bool {
        let word = word.strip_prefix('/').unwrap_or(word);
        self.name == word || self.aliases.iter().any(|alias| alias == word)
    }
}
