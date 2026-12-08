//! Read-only model choices from the compiled catalog. No discovery or auth lookup.
use nib::config::catalog::{DEFINITIONS, Definition, Model};

#[derive(Clone, Copy)]
pub(super) struct Choice {
    provider: &'static Definition,
    model: &'static Model,
}

impl Choice {
    pub fn qualified(self) -> String {
        format!("{}/{}", self.provider.id, self.model.id)
    }

    pub fn details(self) -> Vec<String> {
        vec![
            "Local catalog · active model unchanged".into(),
            self.qualified(),
            format!(
                "Context: {} tokens · Max output: {} tokens",
                self.model.context_window, self.model.max_output
            ),
            format!(
                "Reasoning can{} be disabled",
                if self.model.can_disable_reasoning {
                    ""
                } else {
                    "not"
                }
            ),
        ]
    }
}

/// Qualified and bare model prefixes both match, in catalog order. Duplicate
/// model IDs remain distinct choices, and no arbitrary endpoint is inferred.
pub(super) fn choices(query: &str) -> Vec<Choice> {
    let query = query.trim().to_ascii_lowercase();
    DEFINITIONS
        .iter()
        .flat_map(|provider| {
            provider
                .models
                .iter()
                .map(move |model| Choice { provider, model })
        })
        .filter(|c| c.qualified().starts_with(&query) || c.model.id.starts_with(&query))
        .collect()
}

/// Recognize only this command, not ordinary prompts beginning with /modelX.
pub(super) fn argument(text: &str) -> Option<&str> {
    let rest = text.strip_prefix("/model")?;
    (rest.is_empty() || rest.starts_with(char::is_whitespace)).then(|| rest.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefixes_preserve_qualified_identity_and_catalog_metadata() {
        let ids: Vec<_> = choices("GPT-6.1-T").iter().map(|c| c.qualified()).collect();
        assert_eq!(ids, ["codex/gpt-6.1-terra", "openai/gpt-6.1-terra"]);
        let hits = choices("openai/gpt-6.1-t");
        assert_eq!(hits.len(), 1);
        assert!(hits[0].details()[2].contains("1050000 tokens"));
        assert!(choices("unknown").is_empty());
        assert_eq!(argument("/model "), Some(""));
        assert_eq!(argument("/model\topenai/"), Some("openai/"));
        assert_eq!(argument("/modeling"), None);
    }
}
