use crate::i18n::{tr, tr_fmt, Language};

#[derive(Debug, Clone)]
struct Rule {
    components: Vec<String>,
    directories_only: bool,
    basename_only: bool,
}

/// Exclusion-only globs. Plain names match at any depth; paths are relative to the selected root.
#[derive(Debug, Clone, Default)]
pub struct DirectoryExclusions {
    rules: Vec<Rule>,
}

impl DirectoryExclusions {
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    pub fn len(&self) -> usize {
        self.rules.len()
    }

    pub fn parse(text: &str, lang: Language) -> Result<Self, String> {
        if text.len() > 65_536 {
            return Err(tr(lang, "err.exclusions_too_large"));
        }
        let mut rules = Vec::new();
        let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        for (index, raw_line) in normalized.split('\n').enumerate() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let line_no = (index + 1).to_string();
            if line.len() > 512 {
                let reason = tr(lang, "err.exclusions_line_too_long");
                return Err(tr_fmt(lang, "err.exclusions_line", &[&line_no, &reason]));
            }
            if line.starts_with('!') {
                let reason = tr(lang, "err.exclusions_no_negation");
                return Err(tr_fmt(lang, "err.exclusions_line", &[&line_no, &reason]));
            }
            if line.contains('\\') || line.chars().any(char::is_control) {
                let reason = tr(lang, "err.exclusions_invalid_chars");
                return Err(tr_fmt(lang, "err.exclusions_line", &[&line_no, &reason]));
            }

            let directories_only = line.ends_with('/');
            let anchored = line.starts_with('/');
            let mut pattern = line;
            if anchored {
                pattern = &pattern[1..];
            }
            if directories_only && !pattern.is_empty() {
                pattern = &pattern[..pattern.len() - 1];
            }
            let components: Vec<String> = pattern.split('/').map(|s| s.to_string()).collect();
            if components
                .iter()
                .any(|c| c.is_empty() || c == "." || c == "..")
            {
                let reason = tr(lang, "err.exclusions_invalid_segment");
                return Err(tr_fmt(lang, "err.exclusions_line", &[&line_no, &reason]));
            }

            let basename_only = !anchored && components.len() == 1;
            rules.push(Rule {
                components,
                directories_only,
                basename_only,
            });
            if rules.len() > 200 {
                return Err(tr(lang, "err.exclusions_too_many"));
            }
        }
        Ok(Self { rules })
    }

    pub fn excludes(&self, relative_path: &str, is_directory: bool) -> bool {
        let normalized = relative_path.replace('\\', "/");
        let components: Vec<&str> = normalized.split('/').filter(|s| !s.is_empty()).collect();
        self.rules.iter().any(|rule| {
            if rule.directories_only && !is_directory {
                return false;
            }
            if rule.basename_only {
                let last = components.last().copied().unwrap_or("");
                return component_matches(&rule.components[0], last);
            }

            let mut previous = vec![false; components.len() + 1];
            previous[0] = true;
            for pattern in &rule.components {
                let mut next = vec![false; previous.len()];
                if pattern == "**" {
                    next[0] = previous[0];
                    for idx in 0..components.len() {
                        next[idx + 1] = previous[idx + 1] || next[idx];
                    }
                } else {
                    for idx in 0..components.len() {
                        next[idx + 1] = previous[idx] && component_matches(pattern, components[idx]);
                    }
                }
                previous = next;
            }
            previous[components.len()]
        })
    }
}

fn component_matches(pattern: &str, name: &str) -> bool {
    let chars: Vec<char> = name.chars().collect();
    let mut previous = vec![false; chars.len() + 1];
    previous[0] = true;
    for ch in pattern.chars() {
        let mut next = vec![false; previous.len()];
        if ch == '*' {
            next[0] = previous[0];
            for idx in 0..chars.len() {
                next[idx + 1] = previous[idx + 1] || next[idx];
            }
        } else {
            for idx in 0..chars.len() {
                next[idx + 1] = previous[idx] && (ch == '?' || ch == chars[idx]);
            }
        }
        previous = next;
    }
    previous[chars.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_basename_anchored_dir_only_and_doublestar() {
        let rules = DirectoryExclusions::parse(
            "# comment\n.git/\n*.log\n/dist\n**/src/test/\nprojects\n",
            Language::ZhHans,
        )
        .unwrap();

        assert!(rules.excludes(".git", true));
        assert!(!rules.excludes(".git", false));
        assert!(rules.excludes("sub/app.log", false));
        assert!(rules.excludes("dist", true));
        assert!(!rules.excludes("sub/dist", true));
        assert!(rules.excludes("mod-a/src/test", true));
        assert!(rules.excludes("src/test", true));
        assert!(!rules.excludes("mod-a/src/test", false));
        assert!(rules.excludes("projects", true));
        assert!(rules.excludes("a/b/projects", false));
    }

    #[test]
    fn rejects_invalid_rules() {
        assert!(DirectoryExclusions::parse("!keep.txt", Language::ZhHans).is_err());
        assert!(DirectoryExclusions::parse("a\\b", Language::ZhHans).is_err());
        assert!(DirectoryExclusions::parse("../secret", Language::ZhHans).is_err());
    }
}
