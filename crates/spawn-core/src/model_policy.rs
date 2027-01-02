//! Fail-closed engine/model deny policy (`SPAWN_DENIED_ENGINES`, `SPAWN_DENIED_MODEL_PATTERNS`).

use crate::grading::GradedPreset;

/// Comma-separated denied engine names (case-insensitive, e.g. `codex`).
pub const DENIED_ENGINES_ENV: &str = "SPAWN_DENIED_ENGINES";
/// Comma-separated denied model substrings (case-insensitive, e.g. `codex-gpt-,seed-serving`).
pub const DENIED_MODEL_PATTERNS_ENV: &str = "SPAWN_DENIED_MODEL_PATTERNS";

/// Closed verdict for evaluating an `(engine, model)` pair against [`ModelPolicy`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyVerdict {
    /// Engine and model are permitted.
    Allowed {},
    /// Engine matched a denied engine rule `(engine, rule)`.
    DeniedEngine(String, String),
    /// Model matched a denied substring pattern `(model, pattern)`.
    DeniedModel(String, String),
}

impl PolicyVerdict {
    /// Returns `true` when permitted.
    #[must_use]
    pub const fn is_allowed(&self) -> bool {
        matches!(self, Self::Allowed {})
    }

    /// Returns `Ok(())` when permitted or a structured denial error.
    pub fn into_result(self) -> Result<(), String> {
        match self {
            Self::Allowed {} => Ok(()),
            Self::DeniedEngine(e, r) => Err(format!(
                "model policy denied engine '{e}' ({DENIED_ENGINES_ENV}='{r}')"
            )),
            Self::DeniedModel(m, p) => Err(format!(
                "model policy denied model '{m}' ({DENIED_MODEL_PATTERNS_ENV}='{p}')"
            )),
        }
    }
}

/// Pure, fail-closed deny policy over engines and model labels.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelPolicy {
    engines: Vec<String>,
    models: Vec<String>,
}

fn parse_csv(raw: Option<&str>) -> Vec<String> {
    raw.unwrap_or_default()
        .split(',')
        .map(|p| p.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

impl ModelPolicy {
    /// Parses comma-separated deny lists; unset inputs yield an allow-all policy.
    #[must_use]
    pub fn from_raw(engines: Option<&str>, models: Option<&str>) -> Self {
        Self {
            engines: parse_csv(engines),
            models: parse_csv(models),
        }
    }

    /// Builds a policy from an environment-variable lookup function.
    #[must_use]
    pub fn from_lookup<F: Fn(&str) -> Option<String> + ?Sized>(lookup: &F) -> Self {
        Self::from_raw(
            lookup(DENIED_ENGINES_ENV).as_deref(),
            lookup(DENIED_MODEL_PATTERNS_ENV).as_deref(),
        )
    }

    /// Evaluates `(engine, model)` fail-closed against configured deny rules.
    #[must_use]
    pub fn check(&self, engine: &str, model: Option<&str>) -> PolicyVerdict {
        let eng = engine.trim();
        let eng_lo = eng.to_ascii_lowercase();
        if let Some(r) = self
            .engines
            .iter()
            .find(|r| !eng_lo.is_empty() && **r == eng_lo)
        {
            return PolicyVerdict::DeniedEngine(eng.into(), r.clone());
        }
        if let Some(m) = model.map(str::trim).filter(|m| !m.is_empty()) {
            let lo = m.to_ascii_lowercase();
            let bare = lo.strip_prefix("passthrough/").unwrap_or(&lo);
            if let Some(p) = self
                .models
                .iter()
                .find(|p| lo.contains(&**p) || bare.contains(&**p))
            {
                return PolicyVerdict::DeniedModel(m.into(), p.clone());
            }
        }
        PolicyVerdict::Allowed {}
    }

    /// Evaluates a graded catalog preset against this policy.
    #[must_use]
    pub fn check_preset(&self, p: &GradedPreset) -> PolicyVerdict {
        self.check(
            &p.engine_label,
            (!p.model_label.is_empty()).then_some(&p.model_label),
        )
    }

    /// Filters out any preset denied by this policy.
    #[must_use]
    pub fn filter_presets(&self, presets: Vec<GradedPreset>) -> Vec<GradedPreset> {
        presets
            .into_iter()
            .filter(|p| self.check_preset(p).is_allowed())
            .collect()
    }
}

#[cfg(test)]
#[path = "model_policy_tests.rs"]
mod tests;
