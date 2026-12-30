use serde_json::Value;

#[derive(Clone, Default)]
pub(crate) struct ToolFilter {
    pub(crate) allow: Vec<String>,
    pub(crate) deny: Vec<String>,
    pub(crate) read_only: bool,
}

impl ToolFilter {
    pub(crate) fn includes(&self, name: &str, descriptor: &Value) -> bool {
        (!self.read_only || is_read_only(descriptor))
            && (self.allow.is_empty() || self.allow.iter().any(|pattern| matches(pattern, name)))
            && !self.deny.iter().any(|pattern| matches(pattern, name))
    }

    /// Deny patterns that match none of `names`: a typo there leaves a tool exposed.
    pub(crate) fn unmatched_deny(&self, names: &[&str]) -> Vec<&str> {
        self.deny
            .iter()
            .map(String::as_str)
            .filter(|pattern| !names.iter().any(|name| matches(pattern, name)))
            .collect()
    }
}

pub(crate) fn is_read_only(descriptor: &Value) -> bool {
    let hints = &descriptor["annotations"];
    hints["readOnlyHint"].as_bool() == Some(true)
        && hints
            .get("destructiveHint")
            .is_none_or(|hint| hint == false)
}

fn matches(pattern: &str, name: &str) -> bool {
    let mut pattern = pattern.chars();
    let mut name = name.chars();
    let mut retry = None;
    loop {
        let next = name.clone().next();
        match pattern.next() {
            Some('*') => retry = Some((pattern.clone(), name.clone())),
            Some(ch) if next.is_some_and(|next| ch == '?' || ch == next) => {
                name.next();
            }
            None if next.is_none() => return true,
            _ => {
                // Extend the last star by one scalar and retry the pattern after it.
                let Some((after_star, remainder)) = &mut retry else {
                    return false;
                };
                if remainder.next().is_none() {
                    return false;
                }
                pattern = after_star.clone();
                name = remainder.clone();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_matches_the_full_case_sensitive_name() {
        for (pattern, name, expected) in [
            ("lookup", "lookup", true),
            ("lookup", "Lookup", false),
            ("lookup", "lookups", false),
            ("a[b]\\.c", "a[b]\\.c", true),
            ("a[b]\\.c", "ab.c", false),
            ("bad/*", "bad/tool", true),
            ("a*b", "ab", true),
            ("*", "", true),
            ("*a*b", "baaab", true),
            ("*a*b", "baaac", false),
            ("caf?", "café", true),
            ("caf?", "caf", false),
            ("caf?", "cafe\u{301}", false),
        ] {
            assert_eq!(matches(pattern, name), expected, "{pattern:?} / {name:?}");
        }
    }

    #[test]
    fn unmatched_deny_lists_only_patterns_that_match_no_name() {
        let filter = ToolFilter {
            deny: ["lookup", "no_such_tool", "bad_*", "wr?te"]
                .map(String::from)
                .into(),
            ..ToolFilter::default()
        };
        let names = ["lookup", "bad_one", "read"];
        assert_eq!(filter.unmatched_deny(&names), ["no_such_tool", "wr?te"]);
        assert!(ToolFilter::default().unmatched_deny(&names).is_empty());
    }

    #[test]
    fn read_only_requires_a_boolean_true_hint() {
        let filter = ToolFilter {
            read_only: true,
            ..ToolFilter::default()
        };
        for hint in [
            Value::Bool(true),
            Value::Null,
            Value::from("false"),
            Value::Bool(false),
        ] {
            let desc =
                serde_json::json!({"annotations": {"readOnlyHint": true, "destructiveHint": hint}});
            assert_eq!(filter.includes("tool", &desc), hint == false);
        }
        for hint in [
            Value::Bool(false),
            Value::Null,
            Value::from("true"),
            Value::from(1),
        ] {
            let descriptor = serde_json::json!({"annotations": {"readOnlyHint": hint}});
            assert!(!filter.includes("tool", &descriptor));
        }
    }
}
