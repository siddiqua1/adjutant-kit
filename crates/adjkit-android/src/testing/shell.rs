//! Just enough of a shell to understand the scripts that this crate sends to devices.

/// One command of a script.
pub(super) struct Step {
    /// Decides from the exit code of the previous command whether this one runs.
    pub(super) runs_after: fn(i32) -> bool,
    pub(super) words: Vec<String>,
    /// Error messages are thrown away.
    pub(super) is_quiet: bool,
}

/// Splits a script at `;`, `&&`, and `||`, and its commands into words. Quotes are removed.
pub(super) fn parse(script: &str) -> Vec<Step> {
    let mut steps = Vec::new();
    let mut runs_after: fn(i32) -> bool = |_| true;
    let mut words: Vec<String> = Vec::new();
    let mut word: Option<String> = None;
    let mut quote = None;
    let mut chars = script.chars().peekable();
    while let Some(next) = chars.next() {
        let next_runs_after: fn(i32) -> bool = match next {
            char if quote.is_some() => {
                if quote == Some(char) {
                    quote = None;
                } else {
                    word.get_or_insert_default().push(char);
                }
                continue;
            }
            '&' if chars.next_if_eq(&'&').is_some() => |code| code == 0,
            '|' if chars.next_if_eq(&'|').is_some() => |code| code != 0,
            ';' => |_| true,
            ' ' => {
                words.extend(word.take());
                continue;
            }
            '\'' | '"' => {
                quote = Some(next);
                word.get_or_insert_default();
                continue;
            }
            '\\' => {
                word.get_or_insert_default().extend(chars.next());
                continue;
            }
            char => {
                word.get_or_insert_default().push(char);
                continue;
            }
        };
        words.extend(word.take());
        steps.push(Step::new(runs_after, std::mem::take(&mut words)));
        runs_after = next_runs_after;
    }
    words.extend(word);
    steps.push(Step::new(runs_after, words));
    steps
}

impl Step {
    fn new(runs_after: fn(i32) -> bool, mut words: Vec<String>) -> Self {
        let count = words.len();
        words.retain(|word| word != "2>/dev/null");
        Self {
            runs_after,
            is_quiet: words.len() < count,
            words,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scripts_are_split_like_a_shell_does() {
        let steps = parse(r#"a 'b;  c' && d "e f"; g 2>/dev/null || h '' i'j'\''k'"#);
        let words: Vec<Vec<&str>> = steps
            .iter()
            .map(|step| step.words.iter().map(String::as_str).collect())
            .collect();
        assert_eq!(
            words,
            [
                vec!["a", "b;  c"],
                vec!["d", "e f"],
                vec!["g"],
                vec!["h", "", "ij'k"]
            ]
        );
        assert_eq!(
            steps.iter().map(|step| step.is_quiet).collect::<Vec<_>>(),
            [false, false, true, false]
        );
        let after_failure: Vec<bool> = steps.iter().map(|step| (step.runs_after)(1)).collect();
        assert_eq!(after_failure, [true, false, true, true]);
        assert!(!(steps[3].runs_after)(0));
    }
}
