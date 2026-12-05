use std::time::SystemTime;

#[derive(Clone, Debug, Default)]
pub struct UsageSection {
    pub percentage: f64,
    pub resets_at: Option<SystemTime>,
}

#[derive(Clone, Debug, Default)]
pub struct UsageData {
    pub session: UsageSection,
    pub weekly: UsageSection,
    /// Model-scoped weekly limit (e.g. Fable) from the usage API `limits` array.
    /// For Antigravity this holds the Gemini 4 Argon bucket when present.
    pub model_weekly: Option<UsageSection>,
    /// Antigravity Gemini 5h bucket, from retrieveUserQuotaSummary or
    /// fetchAvailableModels. Other providers leave this unset.
    pub gemini_session: Option<UsageSection>,
    /// Antigravity plan from loadCodeAssist (`free` or `Pro`). Other providers leave this unset.
    pub plan_label: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct AppUsageData {
    pub claude_code: Option<UsageData>,
    pub codex: Option<UsageData>,
    pub antigravity: Option<UsageData>,
    pub kimi: Option<UsageData>,
    /// Grok Bot (Cursor plan) included usage; only `weekly` is populated.
    pub grok: Option<UsageData>,
    /// `grok` is the last good value, kept because the latest Grok poll failed.
    pub grok_stale: bool,
    /// The Grok endpoint answered but reports no planUsage for this account.
    pub grok_unavailable: bool,
}