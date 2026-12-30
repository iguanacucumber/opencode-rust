//! Permission rule policy evaluation, ported from upstream
//! `packages/core/src/permission/policy.ts` and `util/wildcard.ts`.
//!
//! Layers are ordered last-match-wins (`from_rules` / `override`);
//! saved approvals compose via [`fallback`], which only settles `ask`
//! results and never overrides an explicit `deny` or `allow`.

use serde_json::{Value, json};
use std::collections::BTreeSet;

/// Actions whose resources are file paths (upstream `pathActions`).
pub const PATH_ACTIONS: &[&str] = &["external_directory", "read", "edit"];

/// Actions only an allow rule naming them grants, such as one saved by
/// "Allow always". A blanket allow asks for them instead; deny/ask rules
/// still apply (upstream `explicitActions`).
pub const EXPLICIT_ACTIONS: &[&str] = &["artifact_publish", "handoff"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    pub action: String,
    pub resource: String,
    pub effect: String,
}

impl Rule {
    pub fn new(action: impl Into<String>, resource: impl Into<String>, effect: impl Into<String>) -> Self {
        Self {
            action: action.into(),
            resource: resource.into(),
            effect: effect.into(),
        }
    }

    /// Decode one native `{action, resource, effect}` rule; invalid shapes
    /// and unknown effects are ignored, matching the schema decoder.
    pub fn from_value(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        let action = object.get("action")?.as_str()?;
        let resource = object.get("resource")?.as_str()?;
        let effect = object.get("effect")?.as_str()?;
        if !matches!(effect, "allow" | "ask" | "deny") {
            return None;
        }
        Some(Self::new(action, resource, effect))
    }

    pub fn to_value(&self) -> Value {
        json!({
            "action": self.action,
            "resource": self.resource,
            "effect": self.effect,
        })
    }
}

/// Parse a JSON ruleset array. Non-arrays and malformed rules yield an empty
/// / filtered ruleset rather than failing the caller.
pub fn parse_ruleset(value: Option<&Value>) -> Vec<Rule> {
    let Some(Value::Array(items)) = value else {
        return Vec::new();
    };
    items.iter().filter_map(Rule::from_value).collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Policy {
    Rules(Vec<Rule>),
    Override { base: Box<Policy>, next: Vec<Rule> },
    Fallback { base: Box<Policy>, secondary: Box<Policy> },
}

fn is_empty(policy: &Policy) -> bool {
    matches!(policy, Policy::Rules(rules) if rules.is_empty())
}

pub fn from_rules(rules: Vec<Rule>) -> Policy {
    Policy::Rules(rules)
}

/// Flatten ordered rulesets into one last-match-wins policy
/// (upstream `PermissionPolicy.fromRules(...rulesets)`).
pub fn from_rulesets(rulesets: &[Vec<Rule>]) -> Policy {
    Policy::Rules(rulesets.iter().flat_map(|rules| rules.iter().cloned()).collect())
}

/// Last-match-wins layer on top of `base` (upstream `override`).
pub fn override_policy(base: Policy, next: Vec<Rule>) -> Policy {
    if next.is_empty() {
        return base;
    }
    match base {
        Policy::Rules(mut rules) => {
            rules.extend(next);
            Policy::Rules(rules)
        }
        other => Policy::Override {
            base: Box::new(other),
            next,
        },
    }
}

/// Settles `ask` results using `secondary`; `deny` and `allow` from `base`
/// are preserved unchanged (upstream `fallback`).
pub fn fallback(base: Policy, secondary: Policy) -> Policy {
    if is_empty(&base) {
        return secondary;
    }
    if is_empty(&secondary) {
        return base;
    }
    Policy::Fallback {
        base: Box::new(base),
        secondary: Box::new(secondary),
    }
}

fn ignores_case(action: &str) -> bool {
    if cfg!(target_os = "windows") {
        return true;
    }
    cfg!(target_os = "macos") && PATH_ACTIONS.contains(&action)
}

fn ignores_case_resource(action: &str, resource: &str) -> bool {
    if ignores_case(action) {
        return true;
    }
    let bytes = resource.as_bytes();
    (bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && matches!(bytes[2], b'/' | b'\\'))
        || resource.starts_with("//")
        || resource.starts_with("\\\\")
        || is_windows_environment_resource(resource)
}

fn split_environment_prefix(resource: &str) -> Option<(&str, &str)> {
    let colon = resource.find(':')?;
    if colon <= 1 {
        return None;
    }
    let prefix = &resource[..colon];
    let machine = {
        let mut chars = prefix.chars();
        chars.next().is_some_and(|ch| ch.is_ascii_alphanumeric()) && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
    };
    if prefix == "local" || prefix.starts_with("wrk_") || machine {
        Some((prefix, &resource[colon + 1..]))
    } else {
        None
    }
}

/// True when `resource` has a `local:`, `wrk_…:`, or machine-name prefix
/// followed by a rooted Windows or UNC path.
pub fn is_windows_environment_resource(resource: &str) -> bool {
    let Some((_, rest)) = split_environment_prefix(resource) else {
        return false;
    };
    let bytes = rest.as_bytes();
    (bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && matches!(bytes[2], b'/' | b'\\'))
        || rest.starts_with("//")
        || rest.starts_with("\\\\")
}

fn has_uri_scheme(resource: &str) -> bool {
    let Some(position) = resource.find("://") else {
        return false;
    };
    if position == 0 {
        return false;
    }
    let scheme = &resource[..position];
    let mut chars = scheme.chars();
    chars.next().is_some_and(|ch| ch.is_ascii_alphabetic()) && chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.'))
}

/// Fallback lexical absolute aliases for relative `read`/`edit` resources
/// (upstream `Permission.pathAliases`).
pub fn path_aliases(directory: &std::path::Path, resource: &str, cross_environment: bool) -> Vec<String> {
    if resource.is_empty() || is_universal_pattern(resource) || has_uri_scheme(resource) || std::path::Path::new(resource).is_absolute() {
        return Vec::new();
    }
    if cross_environment && (split_environment_prefix(resource).is_some() || is_windows_environment_resource(resource)) {
        return Vec::new();
    }
    let mut resolved = std::path::PathBuf::new();
    for component in directory.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                resolved.pop();
            }
            other => resolved.push(other.as_os_str()),
        }
    }
    for component in std::path::Path::new(resource).components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                resolved.pop();
            }
            std::path::Component::RootDir | std::path::Component::Prefix(_) => {}
            other => resolved.push(other.as_os_str()),
        }
    }
    let formatted = resolved.to_string_lossy().replace('\\', "/");
    if formatted == resource { Vec::new() } else { vec![formatted] }
}

/// Resource plus any aliases, matched alongside it (upstream `candidates`).
pub fn candidate_resources(resource: &str, aliases: Option<&dyn Fn(&str) -> Vec<String>>) -> Vec<String> {
    let mut out = vec![resource.to_string()];
    if let Some(aliases) = aliases {
        out.extend(aliases(resource));
    }
    out
}

/// Match `input` against `pattern` like upstream `Wildcard.match`: `*`
/// matches any run, `?` one character, backslashes normalize to `/`, and a
/// trailing `" *"` compiles as an optional `( .*)?` suffix.
pub fn wildcard_match(input: &str, pattern: &str, ignore_case: bool) -> bool {
    let normalized_input = input.replace('\\', "/");
    let normalized_pattern = pattern.replace('\\', "/");
    let (normalized_input, mut normalized_pattern) = if ignore_case {
        (normalized_input.to_lowercase(), normalized_pattern.to_lowercase())
    } else {
        (normalized_input, normalized_pattern)
    };
    let optional_tail = normalized_pattern.ends_with(" *");
    if optional_tail {
        normalized_pattern.truncate(normalized_pattern.len() - 2);
    }
    let pattern: Vec<char> = normalized_pattern.chars().collect();
    let text: Vec<char> = normalized_input.chars().collect();
    // Two-row DP: O(text) memory instead of a full pattern x text matrix.
    let mut previous = vec![false; text.len() + 1];
    let mut current = vec![false; text.len() + 1];
    previous[0] = true;
    for &token in &pattern {
        current[0] = token == '*' && previous[0];
        for ti in 1..=text.len() {
            current[ti] = match token {
                '*' => previous[ti] || current[ti - 1],
                '?' => previous[ti - 1],
                literal => previous[ti - 1] && text[ti - 1] == literal,
            };
        }
        std::mem::swap(&mut previous, &mut current);
    }
    if previous[text.len()] {
        return true;
    }
    if optional_tail {
        for ti in 0..text.len() {
            if previous[ti] && text[ti] == ' ' {
                return true;
            }
        }
    }
    false
}

/// True when `pattern` matches every possible string under
/// [`wildcard_match`]: one or more `*`, optionally followed by trailing `" *"`.
pub fn is_universal_pattern(pattern: &str) -> bool {
    if !pattern.is_empty() && pattern.chars().all(|c| c == '*') {
        return true;
    }
    if let Some(prefix) = pattern.strip_suffix(" *") {
        return !prefix.is_empty() && prefix.chars().all(|c| c == '*');
    }
    false
}

fn matches_action(rule: &Rule, action: &str) -> bool {
    if rule.effect == "allow" && rule.action != action && EXPLICIT_ACTIONS.contains(&action) {
        return false;
    }
    wildcard_match(action, &rule.action, cfg!(target_os = "windows"))
}

fn match_last(rules: &[Rule], action: &str, resource: &str, aliases: Option<&dyn Fn(&str) -> Vec<String>>) -> Option<Rule> {
    let candidates = candidate_resources(resource, aliases);
    rules
        .iter()
        .rev()
        .find(|rule| {
            matches_action(rule, action)
                && candidates
                    .iter()
                    .any(|candidate| wildcard_match(candidate, &rule.resource, ignores_case_resource(action, candidate)))
        })
        .cloned()
}

fn evaluate_rule(policy: &Policy, action: &str, resource: &str, aliases: Option<&dyn Fn(&str) -> Vec<String>>) -> Option<Rule> {
    match policy {
        Policy::Rules(rules) => match_last(rules, action, resource, aliases),
        Policy::Override { base, next } => {
            match_last(next, action, resource, aliases).or_else(|| evaluate_rule(base, action, resource, aliases))
        }
        Policy::Fallback { base, secondary } => {
            let primary = evaluate_rule(base, action, resource, aliases);
            if primary.as_ref().is_some_and(|rule| rule.effect != "ask") {
                return primary;
            }
            evaluate_rule(secondary, action, resource, aliases).or(primary)
        }
    }
}

pub fn evaluate_with_aliases(policy: &Policy, action: &str, resource: &str, aliases: Option<&dyn Fn(&str) -> Vec<String>>) -> Rule {
    evaluate_rule(policy, action, resource, aliases).unwrap_or_else(|| Rule::new(action, "*", "ask"))
}

pub fn evaluate(policy: &Policy, action: &str, resource: &str) -> Rule {
    evaluate_with_aliases(policy, action, resource, None)
}

/// Combine resource evaluations under the effect lattice (`deny > ask > allow`).
/// An empty resource list yields `allow` (no rule asked or denied).
pub fn evaluate_all_with_aliases(
    policy: &Policy,
    action: &str,
    resources: &[String],
    aliases: Option<&dyn Fn(&str) -> Vec<String>>,
) -> String {
    let mut ask = false;
    for resource in resources {
        match evaluate_with_aliases(policy, action, resource, aliases).effect.as_str() {
            "deny" => return "deny".to_string(),
            "ask" => ask = true,
            _ => {}
        }
    }
    if ask { "ask".to_string() } else { "allow".to_string() }
}

pub fn evaluate_all(policy: &Policy, action: &str, resources: &[String]) -> String {
    evaluate_all_with_aliases(policy, action, resources, None)
}

fn fold_reachable(initial: BTreeSet<String>, rules: &[Rule], action: &str) -> BTreeSet<String> {
    let mut reachable = initial;
    for rule in rules {
        if !matches_action(rule, action) {
            continue;
        }
        if is_universal_pattern(&rule.resource) {
            reachable.clear();
            reachable.insert(rule.effect.clone());
            continue;
        }
        reachable.insert(rule.effect.clone());
    }
    reachable
}

/// Sound over-approximation of effects [`evaluate`] can return for any
/// resource (upstream `reachableEffects`).
pub fn reachable_effects(policy: &Policy, action: &str) -> BTreeSet<String> {
    match policy {
        Policy::Rules(rules) => fold_reachable(BTreeSet::from(["ask".to_string()]), rules, action),
        Policy::Override { base, next } => fold_reachable(reachable_effects(base, action), next, action),
        Policy::Fallback { base, secondary } => {
            let mut result = reachable_effects(base, action);
            if !result.contains("ask") {
                return result;
            }
            result.remove("ask");
            for effect in reachable_effects(secondary, action) {
                result.insert(effect);
            }
            result
        }
    }
}

/// Sound whole-action denial check: true only when every resource for
/// `action` is guaranteed `deny`.
pub fn is_action_denied(policy: &Policy, action: &str) -> bool {
    let effects = reachable_effects(policy, action);
    effects.len() == 1 && effects.contains("deny")
}

/// Sound check for whether any resource of `action` can evaluate to `deny`.
pub fn has_deny(policy: &Policy, action: &str) -> bool {
    reachable_effects(policy, action).contains("deny")
}

/// Diagnostic list of rules matching `action` for error reporting
/// (upstream `relevant`).
pub fn relevant(policy: &Policy, action: &str) -> Vec<Rule> {
    match policy {
        Policy::Rules(rules) => rules.iter().filter(|rule| matches_action(rule, action)).cloned().collect(),
        Policy::Override { base, next } => {
            let mut out = relevant(base, action);
            out.extend(next.iter().filter(|rule| matches_action(rule, action)).cloned());
            out
        }
        Policy::Fallback { base, secondary } => {
            let base_rules = relevant(base, action);
            if !reachable_effects(base, action).contains("ask") {
                return base_rules;
            }
            let mut out = relevant(secondary, action);
            out.extend(base_rules);
            out
        }
    }
}

fn live_scoped(initial: Vec<Rule>, rules: &[Rule], action: &str) -> Vec<Rule> {
    let mut acc = initial;
    for rule in rules {
        if !matches_action(rule, action) {
            continue;
        }
        if is_universal_pattern(&rule.resource) {
            acc.clear();
            continue;
        }
        acc.push(rule.clone());
    }
    acc
}

/// Live non-universal rules matching `action` that have not been superseded
/// by a later universal rule (upstream `scopedRules`).
pub fn scoped_rules(policy: &Policy, action: &str) -> Vec<Rule> {
    match policy {
        Policy::Rules(rules) => live_scoped(Vec::new(), rules, action),
        Policy::Override { base, next } => live_scoped(scoped_rules(base, action), next, action),
        Policy::Fallback { base, secondary } => {
            let base_rules = scoped_rules(base, action);
            if !reachable_effects(base, action).contains("ask") {
                return base_rules;
            }
            let mut out = scoped_rules(secondary, action);
            out.extend(base_rules);
            out
        }
    }
}

fn join_home(home: &str, relative: &str) -> String {
    let relative = relative.trim_start_matches(['/', '\\']);
    if relative.is_empty() {
        return home.to_string();
    }
    let separator = if home.contains('\\') && !home.contains('/') { '\\' } else { '/' };
    format!("{}{separator}{relative}", home.trim_end_matches(['/', '\\']))
}

pub fn expand_home(resource: &str, home: &str) -> String {
    if resource == "~" || resource == "$HOME" {
        return home.to_string();
    }
    let relative = if let Some(rest) = resource.strip_prefix("~/") {
        Some(rest)
    } else if let Some(rest) = resource.strip_prefix("$HOME/") {
        Some(rest)
    } else {
        resource.strip_prefix("$HOME\\")
    };
    match relative {
        Some(rest) => join_home(home, rest),
        None => resource.to_string(),
    }
}

/// Expand `~`/`$HOME` prefixes on path-action resources (upstream
/// `expandPermissions`); shell and other raw-text resources stay verbatim.
pub fn expand_home_rules(rules: Vec<Rule>, home: Option<&str>) -> Vec<Rule> {
    let Some(home) = home.filter(|home| !home.is_empty()) else {
        return rules;
    };
    rules
        .into_iter()
        .map(|mut rule| {
            if PATH_ACTIONS.contains(&rule.action.as_str()) {
                rule.resource = expand_home(&rule.resource, home);
            }
            rule
        })
        .collect()
}

/// Built-in `Agent.Info.default` permissions: allow everything except
/// reading `.env` secrets (`*.env.example` stays allowed).
pub fn default_agent_rules() -> Vec<Rule> {
    vec![
        Rule::new("*", "*", "allow"),
        Rule::new("read", "*.env", "ask"),
        Rule::new("read", "*.env.*", "ask"),
        Rule::new("read", "*.env.example", "allow"),
    ]
}

/// Outcome of upstream `Permission.evaluateInput` once hooks and the
/// optional `Unattended` ruleset are applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnattendedDecision {
    Allow,
    /// Ask the user. `required` is true for a managed `experimental.tool.auto`
    /// denial (which also strips save candidates).
    Ask {
        required: bool,
    },
    Deny {
        message: String,
    },
}

/// Apply registry `Unattended` semantics (upstream `Permission.evaluateInput`):
/// a request would otherwise ask (or a managed `tool.auto` deny forces an
/// ask); without an unattended ruleset it asks (required for managed
/// auto-deny), otherwise unattended rules must explicitly allow it or the
/// call is denied with the unattended-approval message. Configured denies and
/// hook denies still win before this point.
pub fn evaluate_unattended(
    action: &str,
    resources: &[String],
    effective: &Policy,
    pre_hook_effect: &str,
    hook_effect: &str,
    policy_ask: bool,
    unattended: Option<&[Rule]>,
) -> UnattendedDecision {
    evaluate_unattended_with_aliases(
        action,
        resources,
        effective,
        pre_hook_effect,
        hook_effect,
        policy_ask,
        unattended,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn evaluate_unattended_with_aliases(
    action: &str,
    resources: &[String],
    effective: &Policy,
    pre_hook_effect: &str,
    hook_effect: &str,
    policy_ask: bool,
    unattended: Option<&[Rule]>,
    aliases: Option<&dyn Fn(&str) -> Vec<String>>,
) -> UnattendedDecision {
    let unattended_message = format!("Permission {action} needs approval, and nobody is present to give it");
    if hook_effect != "deny" && policy_ask {
        return match unattended {
            None => UnattendedDecision::Ask { required: true },
            Some(_) => UnattendedDecision::Deny {
                message: unattended_message,
            },
        };
    }
    if hook_effect != "ask" || unattended.is_none() {
        return match hook_effect {
            "allow" => UnattendedDecision::Allow,
            "ask" => UnattendedDecision::Ask { required: false },
            _ => UnattendedDecision::Deny {
                message: format!("Permission denied: {action}"),
            },
        };
    }
    let rules = unattended.unwrap().to_vec();
    let settled = if pre_hook_effect == "ask" {
        override_policy(effective.clone(), rules)
    } else {
        from_rules(rules)
    };
    if (pre_hook_effect == "ask" || !resources.is_empty()) && evaluate_all_with_aliases(&settled, action, resources, aliases) == "allow" {
        UnattendedDecision::Allow
    } else {
        UnattendedDecision::Deny {
            message: unattended_message,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(action: &str, resource: &str, effect: &str) -> Rule {
        Rule::new(action, resource, effect)
    }

    fn evaluate_with(base: Policy, action: &str, resources: &[&str]) -> String {
        let resources: Vec<String> = resources.iter().map(|resource| (*resource).to_string()).collect();
        evaluate_all(&base, action, &resources)
    }

    #[test]
    fn lexical_aliases_match_absolute_rules_and_skip_other_resources() {
        let dir = std::path::Path::new("/project/sub");
        assert_eq!(path_aliases(dir, "secret.json", false), vec!["/project/sub/secret.json"]);
        assert_eq!(path_aliases(dir, "../other/secret.json", false), vec!["/project/other/secret.json"]);
        assert!(path_aliases(dir, "/abs/secret.json", false).is_empty());
        assert!(path_aliases(dir, "*", false).is_empty());
        assert!(path_aliases(dir, "skill://guide/ref.md", false).is_empty());
        assert!(path_aliases(dir, "gpu:/work/a", true).is_empty());
        assert!(path_aliases(dir, "local:C:/a", true).is_empty());
        assert!(path_aliases(dir, "wrk_abc:C:/a", true).is_empty());
        assert!(is_windows_environment_resource("local:C:/a"));
        assert!(is_windows_environment_resource(r"gpu:\\server\share"));
        assert!(is_windows_environment_resource("wrk_abc:C:/a"));
        assert!(!is_windows_environment_resource("wrk_abc:/a"));
        assert!(!is_windows_environment_resource("gpu:/a"));
        assert!(ignores_case_resource("read", "gpu:C:/Secret"));
        assert!(!ignores_case_resource("read", "wrk_abc:/Secret"));

        let policy = from_rules(vec![rule("read", "/project/other/*", "deny")]);
        let aliases = |resource: &str| path_aliases(std::path::Path::new("/project/sub"), resource, false);
        assert_eq!(
            evaluate_with_aliases(&policy, "read", "../other/secret.json", Some(&aliases)).effect,
            "deny"
        );
        let mut resources = vec!["../other/secret.json".to_string()];
        assert_eq!(evaluate_all_with_aliases(&policy, "read", &resources, Some(&aliases)), "deny");
        resources[0] = "public.json".to_string();
        assert_eq!(evaluate_all_with_aliases(&policy, "read", &resources, Some(&aliases)), "ask");
    }

    #[test]
    fn wildcard_match_handles_trailing_optional_space_and_slashes() {
        assert!(wildcard_match("git commit", "git commit *", false));
        assert!(wildcard_match("git commit --amend", "git commit *", false));
        assert!(!wildcard_match("git committee", "git commit *", false));
        assert!(wildcard_match("a/b", "a\\b", false));
        assert!(wildcard_match(".env.example", "*.env.*", false));
        assert!(wildcard_match("abc", "a?c", false));
        assert!(!wildcard_match("ABC", "a?c", false));
        assert!(wildcard_match("ABC", "a?c", true));
        assert!(is_universal_pattern("*"));
        assert!(is_universal_pattern("**"));
        assert!(is_universal_pattern("* *"));
        assert!(!is_universal_pattern(" *"));
        assert!(!is_universal_pattern("* **"));
    }

    #[test]
    fn grants_artifact_publish_only_through_an_allow_that_names_it() {
        let all = rule("*", "*", "allow");
        let named = rule("artifact_publish", "console:*", "allow");
        let publish = |rules: Vec<Rule>| evaluate(&from_rules(rules), "artifact_publish", "console:org_1:private").effect;
        assert_eq!(publish(vec![all.clone()]), "ask");
        assert_eq!(publish(vec![all.clone(), named.clone()]), "allow");
        assert_eq!(publish(vec![named.clone(), rule("*", "*", "deny")]), "deny");
        assert_eq!(publish(vec![named.clone(), rule("artifact_*", "*", "ask")]), "ask");
        assert_eq!(evaluate(&from_rules(vec![all]), "read", "src/index.ts").effect, "allow");

        let policy = from_rules(vec![rule("*", "console:*", "allow")]);
        assert!(scoped_rules(&policy, "artifact_publish").is_empty());
        assert!(relevant(&policy, "artifact_publish").is_empty());
        assert_eq!(scoped_rules(&policy, "read").len(), 1);
    }

    #[test]
    fn is_action_denied_never_reports_reachable_actions_as_denied() {
        let cases: Vec<(&str, Vec<Vec<Rule>>)> = vec![
            ("skill", vec![vec![]]),
            ("bash", vec![vec![rule("bash", "?", "deny")]]),
            ("skill", vec![vec![rule("skill", "*", "deny"), rule("skill", "browser", "ask")]]),
            (
                "bash",
                vec![vec![
                    rule("bash", "*", "deny"),
                    rule("bash", "ab*", "allow"),
                    rule("bash", "ab?", "deny"),
                ]],
            ),
            (
                "skill",
                vec![
                    vec![rule("skill", "*", "deny"), rule("skill", "browser", "deny")],
                    vec![rule("skill", "browser", "allow")],
                ],
            ),
        ];
        for (action, rulesets) in cases {
            let policy = from_rulesets(&rulesets);
            assert!(!is_action_denied(&policy, action), "action={action} rulesets={rulesets:?}");
        }
    }

    #[test]
    fn is_action_denied_reports_blanket_deny_with_only_narrow_trailing_rules() {
        let cases: Vec<(&str, Vec<Rule>)> = vec![
            (
                "skill",
                vec![
                    rule("skill", "*", "deny"),
                    rule("browser", "*", "deny"),
                    rule("skill", "browser", "deny"),
                ],
            ),
            ("shell", vec![rule("*", "*", "deny"), rule("shell", "git *", "deny")]),
            ("skill", vec![rule("skill", "browser", "allow"), rule("skill", "*", "deny")]),
        ];
        for (action, rules) in cases {
            assert!(is_action_denied(&from_rules(rules), action), "action={action}");
        }
    }

    #[test]
    fn composes_override_and_fallback_with_algebraic_laws() {
        let base = from_rules(vec![
            rule("read", "*", "ask"),
            rule("read", ".env", "deny"),
            rule("read", "README.md", "allow"),
        ]);
        let with_saved = fallback(base.clone(), from_rules(vec![rule("read", "*", "allow")]));
        assert_eq!(evaluate(&with_saved, "read", "src/index.ts").effect, "allow");
        assert_eq!(evaluate(&with_saved, "read", ".env").effect, "deny");
        assert_eq!(evaluate(&with_saved, "read", "README.md").effect, "allow");

        assert_eq!(evaluate_with(base.clone(), "read", &["README.md", "src/index.ts"]), "ask");
        assert_eq!(evaluate_with(base.clone(), "read", &["README.md", ".env"]), "deny");
        assert_eq!(evaluate_with(with_saved, "read", &["README.md", "src/index.ts"]), "allow");

        let deny_all = from_rules(vec![rule("*", "*", "deny")]);
        assert!(is_action_denied(&fallback(from_rules(Vec::new()), deny_all.clone()), "execute"));
        assert!(is_action_denied(
            &fallback(from_rules(vec![rule("read", ".env", "deny")]), deny_all),
            "read"
        ));
        assert!(scoped_rules(&from_rules(vec![rule("read", "**", "ask")]), "read").is_empty());

        assert!(!has_deny(
            &from_rules(vec![rule("*", "*", "deny"), rule("shell", "*", "allow")]),
            "shell"
        ));
        assert!(has_deny(
            &from_rules(vec![rule("*", "*", "deny"), rule("shell", "rm *", "allow")]),
            "shell"
        ));
    }

    #[test]
    fn merges_rulesets_in_order_and_falls_back_only_for_ask() {
        let mut policy = from_rulesets(&[
            vec![rule("*", "*", "allow"), rule("edit", "/original/**", "deny")],
            vec![rule("edit", "/original/tmp.txt", "allow")],
        ]);
        assert_eq!(evaluate(&policy, "edit", "/original/src/index.ts").effect, "deny");
        assert_eq!(evaluate(&policy, "edit", "/original/tmp.txt").effect, "allow");

        policy = override_policy(policy, vec![rule("edit", "*", "ask")]);
        assert_eq!(evaluate(&policy, "edit", "/original/src/index.ts").effect, "ask");

        let saved = from_rules(vec![rule("edit", "*", "allow")]);
        let effective = fallback(policy, saved);
        assert_eq!(evaluate(&effective, "edit", "/original/src/index.ts").effect, "allow");
    }

    #[test]
    fn versioned_skill_approval_fallback_settles_ask_but_keeps_base_allow() {
        let defaults = from_rules(default_agent_rules());
        let approval_resources = vec!["team:deploy".to_string(), "team:deploy@sha256:abc".to_string()];
        assert_eq!(evaluate_all(&defaults, "skill", &approval_resources), "allow");

        let ask_versioned = from_rules(vec![default_agent_rules(), vec![rule("skill", "*@sha256:*", "ask")]].concat());
        assert_eq!(evaluate_all(&ask_versioned, "skill", &approval_resources), "ask");

        let saved = from_rules(vec![rule("skill", "team:deploy@sha256:abc", "allow")]);
        let effective = fallback(ask_versioned, saved);
        assert_eq!(evaluate_all(&effective, "skill", &approval_resources), "allow");
    }

    #[test]
    fn expands_home_only_for_path_actions() {
        let rules = vec![
            rule("read", "~/private/**", "ask"),
            rule("read", "$HOME/key", "deny"),
            rule("edit", "~", "allow"),
            rule("shell", "$HOME/private/**", "allow"),
        ];
        let expanded = expand_home_rules(rules, Some("/home/tester"));
        assert_eq!(expanded[0].resource, "/home/tester/private/**");
        assert_eq!(expanded[1].resource, "/home/tester/key");
        assert_eq!(expanded[2].resource, "/home/tester");
        assert_eq!(expanded[3].resource, "$HOME/private/**");
        assert_eq!(
            parse_ruleset(Some(&json!([{"action":"read","resource":"*","effect":"ask"},{"bad":1}]))).len(),
            1
        );
    }
    #[test]
    fn unattended_rules_settle_asks_without_bypassing_denies_or_required_asks() {
        let resources = vec!["git push origin main".to_string()];
        let allow_all = vec![rule("*", "*", "allow")];
        let base_ask = from_rules(vec![rule("shell", "*", "ask")]);

        // An ask without unattended rules asks normally.
        assert_eq!(
            evaluate_unattended("shell", &resources, &base_ask, "ask", "ask", false, None),
            UnattendedDecision::Ask { required: false }
        );
        // Unattended rules must explicitly allow the request or it denies.
        assert_eq!(
            evaluate_unattended("shell", &resources, &base_ask, "ask", "ask", false, Some(&[])),
            UnattendedDecision::Deny {
                message: "Permission shell needs approval, and nobody is present to give it".to_string()
            }
        );
        assert_eq!(
            evaluate_unattended("shell", &resources, &base_ask, "ask", "ask", false, Some(&allow_all)),
            UnattendedDecision::Allow
        );
        assert_eq!(
            evaluate_unattended(
                "shell",
                &resources,
                &base_ask,
                "ask",
                "ask",
                false,
                Some(&[rule("shell", "rm *", "allow")])
            ),
            UnattendedDecision::Deny {
                message: "Permission shell needs approval, and nobody is present to give it".to_string()
            }
        );

        // Configured allow is not touched by unattended denies.
        let base_allow = from_rules(vec![rule("shell", "*", "allow")]);
        assert_eq!(
            evaluate_unattended(
                "shell",
                &resources,
                &base_allow,
                "allow",
                "allow",
                false,
                Some(&[rule("*", "*", "deny")])
            ),
            UnattendedDecision::Allow
        );

        // A hook downgrading allow -> ask must be explicitly allowed by
        // unattended rules; it cannot inherit the pre-hook allow.
        assert_eq!(
            evaluate_unattended("shell", &resources, &base_allow, "allow", "ask", false, Some(&allow_all)),
            UnattendedDecision::Allow
        );
        assert_eq!(
            evaluate_unattended("shell", &resources, &base_allow, "allow", "ask", false, Some(&[])),
            UnattendedDecision::Deny {
                message: "Permission shell needs approval, and nobody is present to give it".to_string()
            }
        );
        // With no resources, evaluateAll trivially allows an empty policy, but
        // upstream still denies because resources.length > 0 is required.
        assert_eq!(
            evaluate_unattended("shell", &[], &base_allow, "allow", "ask", false, Some(&allow_all)),
            UnattendedDecision::Deny {
                message: "Permission shell needs approval, and nobody is present to give it".to_string()
            }
        );

        // Managed tool.auto-denies force a required ask without Unattended,
        // and deny even when Unattended allows the resource.
        assert_eq!(
            evaluate_unattended("shell", &resources, &base_allow, "allow", "allow", true, None),
            UnattendedDecision::Ask { required: true }
        );
        assert_eq!(
            evaluate_unattended("shell", &resources, &base_allow, "allow", "allow", true, Some(&allow_all)),
            UnattendedDecision::Deny {
                message: "Permission shell needs approval, and nobody is present to give it".to_string()
            }
        );
    }
}
