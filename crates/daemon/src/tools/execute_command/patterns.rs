//! The regex shapes the classifier scans for.

use std::sync::OnceLock;

use regex::Regex;

pub(super) fn regex(pattern: &str) -> Regex {
    // Every pattern here is a static constant verified by
    // `static_patterns_compile`; a failure is a programmer error.
    Regex::new(pattern)
        .unwrap_or_else(|error| panic!("static pattern `{pattern}` is valid: {error}"))
}

pub(super) fn cd_regex() -> &'static Regex {
    static CD: OnceLock<Regex> = OnceLock::new();
    CD.get_or_init(|| {
        regex(r"(?i)\b(cd|chdir|pushd|push-location|popd|pop-location|set-location|sl)\b(.*)$")
    })
}

/// The install/privilege/home/environment access rules, verbatim from
/// the source (one pattern per rule).
pub(super) fn install_regexes() -> &'static [Regex] {
    static PATTERNS: OnceLock<Vec<Regex>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        [
            r"(?i)\b(?:npm|pnpm|bun)\s+(?:install|i|add)\b[^&;|]*(?:\s-g\b|\s--global\b|\s--location=global\b|\s--prefix(?:=|\s))",
            r"(?i)\b(?:npm|pnpm|bun)\s+link\b|\byarn\s+global\s+(?:add|remove|upgrade)\b",
            r"(?i)\b(?:pip\d*|python(?:\d+(?:\.\d+)?)?)\s+(?:-m\s+pip\s+)?(?:install|uninstall)\b",
            r"(?i)\b(?:brew|apt|apt-get|dnf|yum|pacman|zypper|choco|scoop|winget)\s+(?:install|remove|uninstall|upgrade|update|link|tap)\b",
            r"(?:^|[;&|\s])(?:sudo|doas)\s|\b(?:Invoke-Expression|iex)\b",
            r"(?i)\$\(|`[^`]*`|\$\{[^}]+\}|\$(?:HOME|USERPROFILE|APPDATA|LOCALAPPDATA)\b|\$env:(?:USERPROFILE|APPDATA|LOCALAPPDATA|HOMEDRIVE|HOMEPATH)\b|%(?:USERPROFILE|APPDATA|LOCALAPPDATA)%",
        ]
        .iter()
        .map(|pattern| regex(pattern))
        .collect()
    })
}

pub(super) fn remote_regex() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        regex(
            r"(?i)\b(?:curl|wget|iwr|Invoke-WebRequest|irm|Invoke-RestMethod|Start-BitsTransfer|bitsadmin)\b",
        )
    })
}

pub(super) fn piped_shell_regex() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        regex(
            r"(?i)\|\s*(?:[^\s|;&]*[\\/])?(?:sh|bash|zsh|dash|ksh|csh|tcsh|fish|python\d*|node|perl|ruby|php|lua|osascript|iex|Invoke-Expression|cmd|powershell|pwsh)\b",
        )
    })
}

pub(super) fn url_mask_regex() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| regex(r#"(?i)https?://[^\s"'`<>|;&,\)\]\}]*"#))
}

/// The five path shapes the source scans after URLs are masked out.
pub(super) fn path_patterns() -> &'static [Regex] {
    static PATTERNS: OnceLock<Vec<Regex>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        [
            r#"(?:^|[\s"'=:(])([A-Za-z]:[\\/][^\s"'`<>|;&,\)\]\}]*)"#,
            r#"(?:^|[\s"'=:(])(\\\\[^\\/\s]+[\\/][^\s"'`<>|;&,\)\]\}]*)"#,
            r#"(?:^|[\s"'=:(])((?:\.\.|\.\.?)[\\/][^\s"'`<>|;&,\)\]\}]*)"#,
            r#"(?:^|[\s"'=:(])(~[\\/][^\s"'`<>|;&,\)\]\}]*)"#,
            // The source uses a negative lookahead (`/(?!/)`); the Rust
            // engine has none, so the alternation states it directly: a
            // slash leading a token, or a lone slash on a boundary.
            r#"(?:^|[\s"'=:(])((?:/[^/\s"'`<>|;&,\)\]\}][^\s"'`<>|;&,\)\]\}]*)|(?:/[\s"'`<>|;&,\)\]\}]|$))"#,
        ]
        .iter()
        .map(|pattern| regex(pattern))
        .collect()
    })
}
