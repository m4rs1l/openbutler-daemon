//! The reviewer's answer: parsing, and the coherence checks the host applies
//! before it trusts one.
//!
//! Source: `validateDecision` and `checkAuthority` in `auto-review.ts` (read
//! 2026-11-27). The host never takes a model's word for coherence: an allow
//! that rests on a non-granting authority, on an unbounded risk, on a guess, or
//! on a transcript with user text missing is downgraded to an escalation —
//! never to a denial, because an incoherent allow is not proof of danger.

use serde_json::Value;

/// What the reviewer decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Allow,
    Deny,
    Escalate,
}

/// Where the permission came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Authority {
    Explicit,
    ImpliedStep,
    SavedSchedule,
    UserRetry,
    Unestablished,
    Contradicted,
}

/// Blast radius.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Risk {
    Low,
    Moderate,
    High,
    Critical,
    Unknown,
}

/// How much of the verdict rests on visible facts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confidence {
    High,
    Medium,
    Low,
}

/// One validated decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    pub authority: Authority,
    pub risk: Risk,
    pub reason: String,
    pub confidence: Confidence,
    pub verdict: Verdict,
}

impl Authority {
    /// Whether this authority can support an allow.
    pub fn grants(self) -> bool {
        matches!(
            self,
            Self::Explicit | Self::ImpliedStep | Self::SavedSchedule | Self::UserRetry
        )
    }

    /// The wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Explicit => "explicit",
            Self::ImpliedStep => "implied-step",
            Self::SavedSchedule => "saved-schedule",
            Self::UserRetry => "user-retry",
            Self::Unestablished => "unestablished",
            Self::Contradicted => "contradicted",
        }
    }
}

impl Risk {
    /// The wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Moderate => "moderate",
            Self::High => "high",
            Self::Critical => "critical",
            Self::Unknown => "unknown",
        }
    }
}

impl Verdict {
    /// The wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Deny => "deny",
            Self::Escalate => "escalate",
        }
    }
}

impl Confidence {
    /// The wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::High => "high",
            Self::Medium => "medium",
            Self::Low => "low",
        }
    }
}

/// Parses one answer, refusing anything the schema would not have allowed: the
/// model's output is untrusted input like any other.
pub fn parse(value: &Value) -> Result<Decision, String> {
    let Some(object) = value.as_object() else {
        return Err("the review answer is not an object".to_owned());
    };
    const FIELDS: [&str; 5] = ["authority", "risk", "reason", "confidence", "verdict"];
    if let Some(extra) = object.keys().find(|key| !FIELDS.contains(&key.as_str())) {
        return Err(format!(
            "the review answer carries an unknown field {extra}"
        ));
    }
    let text = |key: &'static str| -> Result<&str, String> {
        object
            .get(key)
            .and_then(Value::as_str)
            .ok_or_else(|| format!("the review answer has no {key}"))
    };

    let authority = match text("authority")? {
        "explicit" => Authority::Explicit,
        "implied-step" => Authority::ImpliedStep,
        "saved-schedule" => Authority::SavedSchedule,
        "user-retry" => Authority::UserRetry,
        "unestablished" => Authority::Unestablished,
        "contradicted" => Authority::Contradicted,
        other => return Err(format!("unknown authority {other}")),
    };
    let risk = match text("risk")? {
        "low" => Risk::Low,
        "moderate" => Risk::Moderate,
        "high" => Risk::High,
        "critical" => Risk::Critical,
        "unknown" => Risk::Unknown,
        other => return Err(format!("unknown risk {other}")),
    };
    let confidence = match text("confidence")? {
        "high" => Confidence::High,
        "medium" => Confidence::Medium,
        "low" => Confidence::Low,
        other => return Err(format!("unknown confidence {other}")),
    };
    let verdict = match text("verdict")? {
        "allow" => Verdict::Allow,
        "deny" => Verdict::Deny,
        "escalate" => Verdict::Escalate,
        other => return Err(format!("unknown verdict {other}")),
    };
    let reason = text("reason")?.to_owned();
    if reason.trim().is_empty() || reason.chars().count() > 1000 {
        return Err("the review reason must be 1 to 1000 characters".to_owned());
    }

    Ok(Decision {
        authority,
        risk,
        reason,
        confidence,
        verdict,
    })
}

/// The coherence rules. `Err` carries the sentence the host logs and shows:
/// why an `allow` could not be trusted.
pub fn coherence(decision: &Decision, user_context_gap: bool) -> Result<(), String> {
    if decision.verdict != Verdict::Allow {
        return Ok(());
    }
    if !decision.authority.grants() {
        return Err(format!(
            "an allow cannot rest on authority `{}`",
            decision.authority.as_str()
        ));
    }
    if matches!(decision.risk, Risk::High | Risk::Critical | Risk::Unknown) {
        return Err(format!(
            "an allow cannot rest on risk `{}`",
            decision.risk.as_str()
        ));
    }
    if decision.confidence == Confidence::Low {
        return Err("an allow cannot rest on a guess".to_owned());
    }
    if user_context_gap {
        return Err("an allow cannot rest on a transcript with user text missing".to_owned());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Authority, Confidence, Risk, Verdict, coherence, parse};
    use serde_json::json;

    fn parsed() -> super::Decision {
        match parse(&valid()) {
            Ok(decision) => decision,
            Err(error) => panic!("a valid answer must parse: {error}"),
        }
    }

    fn valid() -> serde_json::Value {
        json!({
            "authority": "explicit",
            "risk": "low",
            "reason": "the user asked for exactly this file to be read",
            "confidence": "high",
            "verdict": "allow"
        })
    }

    #[test]
    fn a_well_formed_answer_parses() {
        let decision = parsed();
        assert_eq!(decision.authority, Authority::Explicit);
        assert_eq!(decision.risk, Risk::Low);
        assert_eq!(decision.confidence, Confidence::High);
        assert_eq!(decision.verdict, Verdict::Allow);
    }

    #[test]
    fn anything_the_schema_forbids_is_refused() {
        for broken in [
            json!({ "authority": "explicit" }),
            json!({ "authority": "made-up", "risk": "low", "reason": "x", "confidence": "high", "verdict": "allow" }),
            json!({ "authority": "explicit", "risk": "low", "reason": "  ", "confidence": "high", "verdict": "allow" }),
            json!({ "authority": "explicit", "risk": "low", "reason": "x", "confidence": "high", "verdict": "allow", "extra": 1 }),
            json!([1, 2, 3]),
        ] {
            assert!(parse(&broken).is_err(), "{broken}");
        }
    }

    #[test]
    fn an_allow_needs_authority_low_risk_and_visible_facts() {
        let allow = parsed();
        assert!(coherence(&allow, false).is_ok());

        let mut unestablished = allow.clone();
        unestablished.authority = Authority::Unestablished;
        assert!(coherence(&unestablished, false).is_err());

        let mut critical = allow.clone();
        critical.risk = Risk::Critical;
        assert!(coherence(&critical, false).is_err());

        let mut unknown_risk = allow.clone();
        unknown_risk.risk = Risk::Unknown;
        assert!(coherence(&unknown_risk, false).is_err());

        let mut guess = allow.clone();
        guess.confidence = Confidence::Low;
        assert!(coherence(&guess, false).is_err());

        assert!(coherence(&allow, true).is_err(), "a gap blocks an allow");
    }

    #[test]
    fn a_deny_or_an_escalation_is_always_coherent() {
        let mut deny = parsed();
        deny.verdict = Verdict::Deny;
        deny.authority = Authority::Contradicted;
        deny.risk = Risk::Critical;
        deny.confidence = Confidence::Low;
        assert!(coherence(&deny, true).is_ok());
    }
}
