//! notifier-chains — notification routing engine plus backend dispatch.
//!
//! Models dunst/mako-style notification routing: incoming
//! notifications are classified by app/urgency/category/summary/body
//! against ordered rules; the first match determines urgency override,
//! timeout, icon, and format string.
#![forbid(unsafe_code)]
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::{Command, ExitStatus};

/// Locate a backend binary on PATH or in sbin dirs.
pub fn find_backend(name: &str) -> Option<String> {
    let mut cands = vec![name.to_string()];
    for d in [
        "/usr/sbin",
        "/sbin",
        "/usr/bin",
        "/usr/local/sbin",
        "/usr/local/bin",
    ] {
        cands.push(format!("{d}/{name}"));
    }
    cands.into_iter().find(|c| PathBuf::from(c).exists())
}

/// Run backend with args.
pub fn run_backend(name: &str, args: &[OsString]) -> std::io::Result<Option<ExitStatus>> {
    match find_backend(name) {
        Some(b) => Ok(Some(Command::new(b).args(args).status()?)),
        None => Ok(None),
    }
}

// ---------- notification model ----------

/// Notification urgency (freedesktop spec values).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Urgency {
    Low,
    Normal,
    Critical,
}

impl Urgency {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "low" => Some(Self::Low),
            "normal" => Some(Self::Normal),
            "critical" => Some(Self::Critical),
            _ => None,
        }
    }
}

/// A freedesktop notification (subset).
#[derive(Debug, Clone, Default)]
pub struct Notification {
    pub app_name: String,
    pub summary: String,
    pub body: String,
    pub urgency: Option<Urgency>,
    pub category: Option<String>,
    pub icon: Option<String>,
    pub timeout_ms: Option<u32>,
}

// ---------- routing rules ----------

/// Match conditions — all present fields must match.
#[derive(Debug, Clone, Default)]
pub struct RuleMatch {
    /// Exact app name.
    pub app: Option<String>,
    /// Exact urgency match (dunst `[urgency=…]`).
    pub urgency: Option<Urgency>,
    /// Exact category.
    pub category: Option<String>,
    /// Case-insensitive substring of summary or body.
    pub text_contains: Option<String>,
    /// App-name glob (`*`, `?`).
    pub app_glob: Option<String>,
}

/// Actions applied when a rule matches.
#[derive(Debug, Clone, Default)]
pub struct RuleAction {
    /// Override urgency.
    pub set_urgency: Option<Urgency>,
    /// Override timeout (ms); `0` = persistent until dismissed.
    pub set_timeout_ms: Option<u32>,
    /// Override icon name.
    pub set_icon: Option<String>,
    /// Suppress the notification entirely.
    pub suppress: bool,
}

/// A routing rule.
#[derive(Debug, Clone)]
pub struct Rule {
    pub match_: RuleMatch,
    pub action: RuleAction,
    /// Rule text location for diagnostics.
    pub line: usize,
}

impl Rule {
    fn matches(&self, n: &Notification) -> bool {
        if let Some(app) = &self.match_.app {
            if !n.app_name.eq_ignore_ascii_case(app) {
                return false;
            }
        }
        if let Some(cat) = &self.match_.category {
            if n.category.as_deref() != Some(cat.as_str()) {
                return false;
            }
        }
        if let Some(want) = self.match_.urgency {
            // freedesktop default when unset is "normal"
            let got = n.urgency.unwrap_or(Urgency::Normal);
            if got != want {
                return false;
            }
        }
        if let Some(pat) = &self.match_.app_glob {
            if !glob_match(pat, &n.app_name) {
                return false;
            }
        }
        if let Some(needle) = &self.match_.text_contains {
            let hay = format!("{} {}", n.summary, n.body).to_lowercase();
            if !hay.contains(&needle.to_lowercase()) {
                return false;
            }
        }
        true
    }
}

/// Routing decision for one notification.
#[derive(Debug, Clone)]
pub struct Route {
    pub suppressed: bool,
    pub urgency: Option<Urgency>,
    pub timeout_ms: Option<u32>,
    pub icon: Option<String>,
    /// Index of the rule that fired.
    pub rule_line: Option<usize>,
}

/// Ordered rule set; first match wins (dunst semantics).
#[derive(Debug, Default)]
pub struct RuleSet {
    pub rules: Vec<Rule>,
}

impl RuleSet {
    /// Route a notification through the chain.
    pub fn route(&self, n: &Notification) -> Route {
        for r in &self.rules {
            if r.matches(n) {
                return Route {
                    suppressed: r.action.suppress,
                    urgency: r.action.set_urgency.or(n.urgency),
                    timeout_ms: r.action.set_timeout_ms.or(n.timeout_ms),
                    icon: r.action.set_icon.clone().or_else(|| n.icon.clone()),
                    rule_line: Some(r.line),
                };
            }
        }
        Route {
            suppressed: false,
            urgency: n.urgency,
            timeout_ms: n.timeout_ms,
            icon: n.icon.clone(),
            rule_line: None,
        }
    }

    /// Parse dunst-style rules:
    /// ```text
    /// [urgency=critical]
    ///     set_urgency_critical
    ///     set_timeout 0
    /// [appname="firefox"]
    ///     set_icon firefox
    ///     set_timeout 5000
    /// ```
    /// Match keys: `urgency=` (low|normal|critical), `appname=".."`,
    /// `category=".."`, `summary="~substr"`.
    pub fn parse(text: &str) -> Result<Self, ParseError> {
        let mut rules = Vec::new();
        let mut current: Option<Rule> = None;
        for (idx, raw) in text.lines().enumerate() {
            let line = raw.trim();
            let line_no = idx + 1;
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if line.starts_with('[') {
                if let Some(r) = current.take() {
                    rules.push(r);
                }
                let Some(end) = line.rfind(']') else {
                    return Err(ParseError::BadHeader { line: line_no });
                };
                current = Some(parse_header(&line[1..end], line_no)?);
            } else if let Some(r) = current.as_mut() {
                parse_action(line, &mut r.action).map_err(|e| match e {
                    ActionError::BadSyntax => ParseError::BadAction { line: line_no },
                    ActionError::Unknown => ParseError::UnknownAction { line: line_no },
                })?;
            } else {
                return Err(ParseError::ActionOutsideRule { line: line_no });
            }
        }
        if let Some(r) = current.take() {
            rules.push(r);
        }
        Ok(Self { rules })
    }
}

#[derive(Debug)]
pub enum ParseError {
    BadHeader { line: usize },
    BadHeaderKey { key: String, line: usize },
    UnknownAction { line: usize },
    BadAction { line: usize },
    ActionOutsideRule { line: usize },
}

enum ActionError {
    BadSyntax,
    Unknown,
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadHeader { line } => write!(f, "malformed rule header at line {line}"),
            Self::BadHeaderKey { key, line } => {
                write!(f, "unknown match key '{key}' at line {line}")
            }
            Self::UnknownAction { line } => write!(f, "unknown action at line {line}"),
            Self::BadAction { line } => write!(f, "malformed action at line {line}"),
            Self::ActionOutsideRule { line } => write!(f, "action outside rule at line {line}"),
        }
    }
}

fn unquote(s: &str) -> String {
    s.trim().trim_matches('"').to_string()
}

fn parse_header(body: &str, line_no: usize) -> Result<Rule, ParseError> {
    let mut m = RuleMatch::default();
    for pair in body.split(',') {
        let pair = pair.trim();
        if pair.is_empty() {
            continue;
        }
        let Some((k, v)) = pair.split_once('=') else {
            return Err(ParseError::BadHeader { line: line_no });
        };
        let k = k.trim();
        let v = v.trim();
        match k {
            "urgency" => {
                m.urgency = Some(Urgency::parse(&unquote(v)).ok_or(ParseError::BadHeaderKey {
                    key: k.to_string(),
                    line: line_no,
                })?);
            }
            "appname" => m.app = Some(unquote(v)),
            "category" => m.category = Some(unquote(v)),
            "summary" => {
                let v = unquote(v);
                m.text_contains = Some(v.strip_prefix('~').unwrap_or(&v).to_string());
            }
            _ => {
                return Err(ParseError::BadHeaderKey {
                    key: k.to_string(),
                    line: line_no,
                })
            }
        }
    }
    Ok(Rule {
        match_: m,
        action: RuleAction::default(),
        line: line_no,
    })
}

fn parse_action(line: &str, a: &mut RuleAction) -> Result<(), ActionError> {
    let mut toks = line.split_whitespace();
    let Some(cmd) = toks.next() else {
        return Err(ActionError::BadSyntax);
    };
    let args: Vec<&str> = toks.collect();
    match cmd {
        "set_urgency_low" => a.set_urgency = Some(Urgency::Low),
        "set_urgency_normal" => a.set_urgency = Some(Urgency::Normal),
        "set_urgency_critical" => a.set_urgency = Some(Urgency::Critical),
        "set_timeout" => {
            let v = args
                .first()
                .and_then(|s| s.parse::<u32>().ok())
                .ok_or(ActionError::BadSyntax)?;
            a.set_timeout_ms = Some(v);
        }
        "set_icon" => {
            a.set_icon = args.first().map(|s| unquote(s));
        }
        // dunst formatting/presentation keywords accepted but inert here
        "format" | "progress_bar" | "height" | "origin" | "offset" | "transparency"
        | "corner_radius" | "stacking" | "history" | "print" | "msg_urgency" => {}
        _ => return Err(ActionError::Unknown),
    }
    Ok(())
}

/// Minimal glob matcher (`*` any-run, `?` single char).
pub fn glob_match(pat: &str, text: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let mut dp = vec![vec![false; t.len() + 1]; p.len() + 1];
    dp[0][0] = true;
    for i in 1..=p.len() {
        if p[i - 1] == '*' {
            dp[i][0] = dp[i - 1][0];
        }
    }
    for i in 1..=p.len() {
        for j in 1..=t.len() {
            dp[i][j] = match p[i - 1] {
                '*' => dp[i - 1][j] || dp[i][j - 1],
                '?' => dp[i - 1][j - 1],
                c => dp[i - 1][j - 1] && c == t[j - 1],
            };
        }
    }
    dp[p.len()][t.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_matching() {
        assert!(glob_match("fire*", "firefox"));
        assert!(glob_match("*fox", "firefox"));
        assert!(glob_match("fire?ox", "firefox"));
        assert!(!glob_match("firefox", "chromium"));
        assert!(glob_match("*", "anything"));
    }

    #[test]
    fn parses_dunst_rules() {
        let cfg = "\
[urgency=critical]
    set_timeout 0
    set_urgency_critical
[appname=\"firefox\"]
    set_icon firefox
    set_timeout 5000
[category=\"email\"]
    set_urgency_normal
";
        let rs = RuleSet::parse(cfg).unwrap();
        assert_eq!(rs.rules.len(), 3);
        assert_eq!(rs.rules[0].match_.urgency, Some(Urgency::Critical));
        assert_eq!(rs.rules[0].action.set_timeout_ms, Some(0));
        assert_eq!(rs.rules[1].match_.app.as_deref(), Some("firefox"));
    }

    #[test]
    fn routes_first_match_wins() {
        let rs = RuleSet::parse(
            "[urgency=critical]\n  set_timeout 0\n[appname=\"firefox\"]\n  set_icon firefox\n",
        )
        .unwrap();
        // critical notif from firefox → first rule wins
        let n = Notification {
            app_name: "firefox".into(),
            urgency: Some(Urgency::Critical),
            ..Default::default()
        };
        let r = rs.route(&n);
        assert_eq!(r.rule_line, Some(1));
        assert_eq!(r.timeout_ms, Some(0));
        // normal firefox → second rule
        let n2 = Notification {
            app_name: "firefox".into(),
            urgency: Some(Urgency::Normal),
            ..Default::default()
        };
        let r2 = rs.route(&n2);
        assert_eq!(r2.rule_line, Some(3));
        assert_eq!(r2.icon.as_deref(), Some("firefox"));
    }

    #[test]
    fn unmatched_notification_passes_through() {
        let rs = RuleSet::parse("[appname=\"firefox\"]\n  set_timeout 1\n").unwrap();
        let n = Notification {
            app_name: "terminal".into(),
            ..Default::default()
        };
        let r = rs.route(&n);
        assert!(!r.suppressed);
        assert_eq!(r.rule_line, None);
    }

    #[test]
    fn suppress_action() {
        // `dunstctl`-style verbs aren't rule actions → parse error
        let bad = RuleSet::parse("[category=\"noise\"]\n  dunstctl close-all\n");
        assert!(matches!(bad, Err(ParseError::UnknownAction { line: 2 })));
        // suppress path via direct RuleSet
        let mut rs2 = RuleSet::default();
        rs2.rules.push(Rule {
            match_: RuleMatch {
                category: Some("noise".into()),
                ..Default::default()
            },
            action: RuleAction {
                suppress: true,
                ..Default::default()
            },
            line: 1,
        });
        let n = Notification {
            category: Some("noise".into()),
            ..Default::default()
        };
        assert!(rs2.route(&n).suppressed);
    }
}
