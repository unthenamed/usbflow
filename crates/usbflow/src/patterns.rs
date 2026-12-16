//! Tiny allow/deny pattern matcher.
//!
//! Patterns are case-insensitive and support `*` wildcards, which is enough
//! for ACLs such as:
//!
//! ```text
//! 1-2          exact busid
//! 1-*          every device on bus 1
//! 046d:*       every Logitech device
//! *            everything
//! ```

/// Match `value` against `pattern`, ignoring ASCII case.
pub fn matches(pattern: &str, value: &str) -> bool {
    let p: Vec<char> = pattern.to_ascii_lowercase().chars().collect();
    let v: Vec<char> = value.to_ascii_lowercase().chars().collect();
    glob(&p, &v)
}

fn glob(p: &[char], v: &[char]) -> bool {
    let (mut pi, mut vi) = (0usize, 0usize);
    let (mut star, mut mark) = (None, 0usize);

    while vi < v.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == v[vi]) {
            pi += 1;
            vi += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = vi;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            vi = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// An ordered ACL. `deny` always wins over `allow`.
#[derive(Debug, Clone, Default)]
pub struct Acl {
    allow: Vec<String>,
    deny: Vec<String>,
}

impl Acl {
    pub fn new(allow: &[String], deny: &[String]) -> Self {
        Self {
            allow: allow.to_vec(),
            deny: deny.to_vec(),
        }
    }

    pub fn is_configured(&self) -> bool {
        !self.allow.is_empty()
    }

    /// Candidates are matched one by one; a match on any candidate allows.
    pub fn allows<'a>(&self, candidates: impl IntoIterator<Item = &'a str>) -> bool {
        let candidates: Vec<&str> = candidates.into_iter().collect();
        if self
            .deny
            .iter()
            .any(|p| candidates.iter().any(|c| matches(p, c)))
        {
            return false;
        }
        self.allow
            .iter()
            .any(|p| candidates.iter().any(|c| matches(p, c)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcards() {
        assert!(matches("1-2", "1-2"));
        assert!(!matches("1-2", "1-20"));
        assert!(matches("1-*", "1-2"));
        assert!(matches("1-*", "1-2.4"));
        assert!(matches("046d:*", "046d:c52b"));
        assert!(matches("*", "anything"));
        assert!(matches("*", ""));
        assert!(matches("a*c", "abbbc"));
        assert!(!matches("a*c", "abbb"));
        assert!(matches("A*C", "abc"));
    }

    #[test]
    fn deny_wins() {
        let acl = Acl::new(&["1-*".into()], &["1-9".into()]);
        assert!(acl.allows(["1-2"]));
        assert!(!acl.allows(["1-9"]));
        assert!(!acl.allows(["2-1"]));
    }
}
