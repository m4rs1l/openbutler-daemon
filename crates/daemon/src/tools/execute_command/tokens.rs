//! Shell tokenization for path classification.

/// The command as a shell groups it: whitespace and metacharacters
/// separate, quotes keep words together and never survive into the
/// token, and a backslash is an ordinary character — a path separator
/// on Windows and a harmless fragment elsewhere.
pub(super) fn path_tokens(command: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for ch in command.chars() {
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
                ch if ch.is_whitespace()
                    || matches!(ch, '&' | '|' | ';' | '<' | '>' | '(' | ')') =>
                {
                    if !current.is_empty() {
                        tokens.push(std::mem::take(&mut current));
                    }
                }
                _ => current.push(ch),
            },
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}
