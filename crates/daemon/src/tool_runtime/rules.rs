//! Command-prefix rules: the gate layer that evaluates one `shell`
//! call's command text against the effective account's stored rules
//! (spec: sandbox and approval policy axes, "Gate rework" step 3 and
//! "Rules").
//!
//! Matching semantics, stated once here:
//!
//! - A rule pattern is a prefix: it matches an invocation when every
//!   pattern position equals (exactly, byte for byte) one of its
//!   alternatives at the same position in the invocation's tokens, and
//!   the pattern is no longer than the invocation. `--force` never
//!   matches `-f`, and `-rf` never matches a `-r` alternative — tokens
//!   are whole.
//! - A command line splits into invocations at the compound
//!   boundaries the scope classifier already respects (`&&`, `||`,
//!   `&`, `;`, `|`, newline — [`segment_split`]). Each segment is
//!   tokenized on its own; redirections end a segment's argv.
//! - A compound command that cannot be split into simple invocations
//!   — command substitution (`$(…)`, backticks), subshell grouping,
//!   or a segment whose quote never closes (the split landed inside a
//!   quoted string) — matches as a single invocation: the whole
//!   command's token stream from the existing path tokenizer. Only a
//!   prefix of that stream matches, so a rule aimed at the inner
//!   command of a substitution does not fire on the outer shape.
//! - The most restrictive decision among every matching (rule,
//!   invocation) pair wins: forbidden > prompt > allow. Forbiddens
//!   tie-break by addition order — the first matching forbidden
//!   rule's justification is the refusal sentence.
//!
//! A rule never widens the sandbox boundary: `allow` skips the prompt
//! for the call, `prompt` asks, `forbidden` refuses — the wrap decision
//! at spawn is untouched by all three.

use openbutler_protocol::payloads::integrations::RuleDecision;

use crate::store::command_rules::StoredRule;
use crate::tool_runtime::pipeline::ToolCallContext;
use crate::tools::shell::classify::segment_split;
use crate::tools::shell::tokens::path_tokens;

/// The granular `rules=false` refusal: a prompt-category rule the
/// approval policy will not surface, auto-rejected with no run.
pub(crate) const GRANULAR_RULES_REFUSAL: &str =
    "Refused by this session's approval policy: command rule approvals are off.";

/// The default forbidden sentence when the matching rule carries no
/// justification of its own.
const FORBIDDEN_DEFAULT: &str =
    "Refused by a command rule: this command is forbidden for this account.";

/// What the rule layer decided for one call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RulesOutcome {
    NoMatch,
    /// Some rule allows the call: the prompt is skipped.
    Allow,
    /// Some (non-forbidden) rule asks: the call surfaces a prompt in
    /// the rules category.
    Prompt,
    /// A rule forbids the call; carries the refusal sentence.
    Forbidden {
        message: String,
    },
}

/// The rules governing one call, loaded for its effective account:
/// the session owner's account id on the context, or the host scope
/// (the empty account) for the ownerless machine sessions — the same
/// split the policy triple's host seed makes. An unreadable store
/// reads as no rules; the removal is logged, and the state, read-only
/// and scope layers still decide around it.
pub(crate) fn load_for(context: &ToolCallContext) -> Vec<StoredRule> {
    match crate::store::command_rules::list_for_account(&context.data_dir, &context.account_id) {
        Ok(rules) => rules,
        Err(error) => {
            context.logger.error(
                "rules.load_failed",
                serde_json::json!({ "account": context.account_id, "error": error.to_string() })
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
            );
            Vec::new()
        }
    }
}

/// Evaluates `command` against `rules` (in addition order) and answers
/// the most restrictive matching decision.
pub(crate) fn evaluate(rules: &[StoredRule], command: &str) -> RulesOutcome {
    let invocations = invocations(command);
    let mut best: Option<RuleDecision> = None;
    let mut forbidden_message: Option<String> = None;
    for rule in rules {
        if !invocations
            .iter()
            .any(|invocation| pattern_matches(&rule.pattern, invocation))
        {
            continue;
        }
        let rank = |decision: RuleDecision| match decision {
            RuleDecision::Allow => 1,
            RuleDecision::Prompt => 2,
            RuleDecision::Forbidden => 3,
        };
        if best.is_none_or(|current| rank(rule.decision) > rank(current)) {
            best = Some(rule.decision);
        }
        if rule.decision == RuleDecision::Forbidden && forbidden_message.is_none() {
            forbidden_message = Some(forbidden_message_for(&rule.justification));
        }
    }
    match best {
        None => RulesOutcome::NoMatch,
        Some(RuleDecision::Allow) => RulesOutcome::Allow,
        Some(RuleDecision::Prompt) => RulesOutcome::Prompt,
        Some(RuleDecision::Forbidden) => RulesOutcome::Forbidden {
            message: forbidden_message.unwrap_or_else(|| FORBIDDEN_DEFAULT.to_owned()),
        },
    }
}

/// The refusal sentence for one forbidden match: the rule's own
/// justification behind the fixed prefix, or the pinned default.
fn forbidden_message_for(justification: &str) -> String {
    let justification = justification.trim();
    if justification.is_empty() {
        FORBIDDEN_DEFAULT.to_owned()
    } else {
        format!("Refused by a command rule: {justification}")
    }
}

/// Whether `pattern` prefix-matches `invocation`: every position's
/// token must equal one of its alternatives, exactly.
fn pattern_matches(pattern: &[Vec<String>], invocation: &[String]) -> bool {
    !pattern.is_empty()
        && pattern.len() <= invocation.len()
        && pattern
            .iter()
            .zip(invocation.iter())
            .all(|(alternatives, token)| alternatives.iter().any(|alt| alt == token))
}

/// The invocations one command line runs: one token list per compound
/// segment when every segment tokenizes simply, else the whole
/// command as a single invocation (see the module docs).
fn invocations(command: &str) -> Vec<Vec<String>> {
    let mut split: Vec<Vec<String>> = Vec::new();
    for segment in segment_split(command) {
        let segment = segment.trim();
        if segment.is_empty() {
            continue;
        }
        match segment_tokens(segment) {
            Some(tokens) if !tokens.is_empty() => split.push(tokens),
            _ => return whole_command_invocation(command),
        }
    }
    split
}

/// The unsplittable fallback: the whole command's token stream as one
/// invocation, through the path tokenizer the scope classifier uses.
fn whole_command_invocation(command: &str) -> Vec<Vec<String>> {
    let tokens = path_tokens(command);
    if tokens.is_empty() {
        Vec::new()
    } else {
        vec![tokens]
    }
}

/// Tokenizes one compound segment into argv tokens. Quotes group and
/// never survive (the path tokenizer's rule); `<`/`>` end the argv
/// (what follows is a redirection target, not an argument). Returns
/// `None` for shapes that are not a simple invocation: substitutions
/// and subshells, or a quote left open.
fn segment_tokens(segment: &str) -> Option<Vec<String>> {
    if segment.contains("$(") || segment.contains('`') {
        return None;
    }
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for ch in segment.chars() {
        match quote {
            Some(delimiter) => {
                if ch == delimiter {
                    quote = None;
                } else {
                    current.push(ch);
                }
            }
            None => match ch {
                '\'' | '"' => quote = Some(ch),
                ch if ch.is_whitespace() => {
                    if !current.is_empty() {
                        tokens.push(std::mem::take(&mut current));
                    }
                }
                '<' | '>' => {
                    if !current.is_empty() {
                        tokens.push(std::mem::take(&mut current));
                    }
                    break;
                }
                '(' | ')' => return None,
                _ => current.push(ch),
            },
        }
    }
    if quote.is_some() {
        return None;
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    Some(tokens)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    fn rule(pattern: &[&[&str]], decision: RuleDecision, justification: &str) -> StoredRule {
        StoredRule {
            id: "rule-test".to_owned(),
            account_id: "usr-A".to_owned(),
            pattern: pattern
                .iter()
                .map(|position| position.iter().map(|token| (*token).to_owned()).collect())
                .collect(),
            decision,
            justification: justification.to_owned(),
        }
    }

    #[test]
    fn a_pattern_matches_as_a_prefix_with_alternatives() {
        let rules = vec![rule(
            &[&["git", "hg"], &["status", "log"]],
            RuleDecision::Allow,
            "",
        )];
        assert_eq!(evaluate(&rules, "git status --short"), RulesOutcome::Allow);
        assert_eq!(evaluate(&rules, "hg log"), RulesOutcome::Allow);
        // A longer pattern than the invocation cannot match.
        assert_eq!(evaluate(&rules, "git"), RulesOutcome::NoMatch);
        // Position matters: swapped tokens do not match.
        assert_eq!(evaluate(&rules, "status git"), RulesOutcome::NoMatch);
    }

    #[test]
    fn tokens_match_wholly_including_hyphen_tokens() {
        let rules = vec![rule(&[&["rm"], &["-rf"]], RuleDecision::Forbidden, "no")];
        assert_eq!(
            evaluate(&rules, "rm -rf /tmp/x"),
            RulesOutcome::Forbidden {
                message: "Refused by a command rule: no".to_owned()
            }
        );
        // `-r` is not `-rf`: no partial-token matching.
        assert_eq!(evaluate(&rules, "rm -r /tmp/x"), RulesOutcome::NoMatch);
        assert_eq!(evaluate(&rules, "rm -fr /tmp/x"), RulesOutcome::NoMatch);
    }

    #[test]
    fn compound_segments_each_match_and_the_worst_wins() {
        let rules = vec![
            rule(&[&["git"], &["status"]], RuleDecision::Allow, ""),
            rule(&[&["rm"], &["-rf"]], RuleDecision::Forbidden, "never"),
        ];
        assert_eq!(
            evaluate(&rules, "git status && rm -rf build"),
            RulesOutcome::Forbidden {
                message: "Refused by a command rule: never".to_owned()
            }
        );
        assert_eq!(
            evaluate(&rules, "git status; echo done | cat"),
            RulesOutcome::Allow
        );
    }

    #[test]
    fn an_unsplittable_compound_matches_as_one_invocation() {
        let rules = vec![rule(&[&["rm"], &["-rf"]], RuleDecision::Forbidden, "never")];
        // Substitution: the inner `rm -rf` is not an invocation prefix
        // of the whole command, so the rule does not fire.
        assert_eq!(
            evaluate(&rules, "echo $(rm -rf /tmp/x)"),
            RulesOutcome::NoMatch
        );
        // But the whole command's own prefix still matches.
        assert_eq!(
            evaluate(&rules, "rm -rf /tmp/x $(whoami)"),
            RulesOutcome::Forbidden {
                message: "Refused by a command rule: never".to_owned()
            }
        );
        // A quote the segment split lands inside also falls back to
        // the single-invocation reading.
        let echo_rules = vec![rule(&[&["echo"]], RuleDecision::Prompt, "")];
        assert_eq!(
            evaluate(&echo_rules, "echo \"a; rm -rf /\""),
            RulesOutcome::Prompt
        );
    }

    #[test]
    fn the_most_restrictive_decision_wins_across_rules() {
        let rules = vec![
            rule(&[&["git"]], RuleDecision::Allow, ""),
            rule(&[&["git"], &["push"]], RuleDecision::Prompt, ""),
            rule(
                &[&["git"], &["push"], &["--force"]],
                RuleDecision::Forbidden,
                "no force",
            ),
        ];
        assert_eq!(evaluate(&rules, "git status"), RulesOutcome::Allow);
        assert_eq!(
            evaluate(&rules, "git push origin main"),
            RulesOutcome::Prompt
        );
        assert_eq!(
            evaluate(&rules, "git push --force"),
            RulesOutcome::Forbidden {
                message: "Refused by a command rule: no force".to_owned()
            }
        );
    }

    #[test]
    fn forbidden_without_justification_uses_the_pinned_default() {
        let rules = vec![rule(&[&["rm"]], RuleDecision::Forbidden, "")];
        assert_eq!(
            evaluate(&rules, "rm x"),
            RulesOutcome::Forbidden {
                message: FORBIDDEN_DEFAULT.to_owned()
            }
        );
        assert_eq!(
            FORBIDDEN_DEFAULT,
            "Refused by a command rule: this command is forbidden for this account."
        );
    }

    #[test]
    fn no_rules_and_no_match_read_the_same() {
        let rules = vec![rule(&[&["git"]], RuleDecision::Allow, "")];
        assert_eq!(evaluate(&rules, "ls -la"), RulesOutcome::NoMatch);
        assert_eq!(evaluate(&[], "git status"), RulesOutcome::NoMatch);
        assert_eq!(evaluate(&rules, ""), RulesOutcome::NoMatch);
    }

    #[test]
    fn redirection_ends_the_argv() {
        let rules = vec![rule(&[&["cat"], &["input.txt"]], RuleDecision::Allow, "")];
        assert_eq!(
            evaluate(&rules, "cat input.txt > output.txt"),
            RulesOutcome::Allow
        );
        // The redirect target is outside the argv: a pattern reaching
        // for it does not match.
        let target_rules = vec![rule(
            &[&["cat"], &["input.txt"], &["output.txt"]],
            RuleDecision::Allow,
            "",
        )];
        assert_eq!(
            evaluate(&target_rules, "cat input.txt > output.txt"),
            RulesOutcome::NoMatch
        );
    }
}
