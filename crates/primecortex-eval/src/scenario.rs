//! One eval scenario: prompt in, expectations out.

use primecortex_types::Message;

/// A deterministic eval scenario driven against a fake provider.
#[derive(Debug, Clone)]
pub struct Scenario {
    /// Stable scenario name.
    pub name: String,
    /// User prompt.
    pub prompt: String,
    /// Substrings the final assistant text must contain (case-insensitive).
    pub must_contain: Vec<String>,
    /// Tool names that must have run at least once.
    pub must_run_tools: Vec<String>,
    /// Expected transcript length lower bound (user + assistant [+ tools]).
    pub min_messages: usize,
}

impl Scenario {
    /// The built-in phase-1 scenario set (fake-provider deterministic).
    #[must_use]
    pub fn builtin() -> Vec<Self> {
        vec![
            Self {
                name: "text-turn".to_owned(),
                prompt: "Say the word ready and nothing else is required.".to_owned(),
                must_contain: vec!["ready".to_owned()],
                must_run_tools: Vec::new(),
                min_messages: 2,
            },
            Self {
                name: "workspace-read".to_owned(),
                prompt: "Read the workspace marker file.".to_owned(),
                must_contain: Vec::new(),
                must_run_tools: vec!["fs.read".to_owned()],
                min_messages: 3,
            },
        ]
    }

    /// Score one finished transcript/turn against this scenario (0.0–1.0).
    #[must_use]
    pub fn score(&self, transcript: &[Message], final_text: &str, tools_run: &[String]) -> f32 {
        let mut hits = 0usize;
        let mut total = 0usize;
        let lower = final_text.to_lowercase();
        for needle in &self.must_contain {
            total += 1;
            if lower.contains(&needle.to_lowercase()) {
                hits += 1;
            }
        }
        for tool in &self.must_run_tools {
            total += 1;
            if tools_run.iter().any(|t| t == tool) {
                hits += 1;
            }
        }
        total += 1;
        if transcript.len() >= self.min_messages {
            hits += 1;
        }
        if total == 0 {
            return 1.0;
        }
        hits as f32 / total as f32
    }
}
