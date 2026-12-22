use std::collections::HashSet;

use unicode_general_category::{get_general_category, GeneralCategory};

use crate::RouterError;

pub fn default_prefixes() -> Vec<String> {
    ["-", ",", "，"].map(String::from).into()
}

fn visible(ch: char) -> bool {
    use GeneralCategory::*;

    !matches!(
        ch,
        '\u{115f}' | '\u{1160}' | '\u{2800}' | '\u{3164}' | '\u{ffa0}'
    ) && matches!(
        get_general_category(ch),
        UppercaseLetter
            | LowercaseLetter
            | TitlecaseLetter
            | ModifierLetter
            | OtherLetter
            | DecimalNumber
            | LetterNumber
            | OtherNumber
            | ConnectorPunctuation
            | DashPunctuation
            | OpenPunctuation
            | ClosePunctuation
            | InitialPunctuation
            | FinalPunctuation
            | OtherPunctuation
            | MathSymbol
            | CurrencySymbol
            | ModifierSymbol
            | OtherSymbol
            | PrivateUse
    )
}

/// Deduplicate in configuration order. Matching uses the longest literal
/// prefix, even when the command following that prefix does not exist.
pub fn validate_prefixes(values: &[String]) -> Result<Vec<String>, RouterError> {
    use GeneralCategory::{Control, Format};

    if values.is_empty() {
        return Err(RouterError::Prefix(
            "at least one prefix is required".into(),
        ));
    }
    let mut seen = HashSet::new();
    let mut unique = Vec::new();
    for value in values {
        if value.starts_with('/') {
            return Err(RouterError::Prefix("leading / is reserved for sudo".into()));
        }
        if value.chars().any(|ch| {
            ch.is_whitespace()
                || (ch != '\u{200d}' && matches!(get_general_category(ch), Control | Format))
        }) {
            return Err(RouterError::Prefix(
                "whitespace and control characters are reserved".into(),
            ));
        }
        if !value
            .split('\u{200d}')
            .all(|part| part.chars().any(visible))
        {
            return Err(RouterError::Prefix(
                "each joined component needs a visible character".into(),
            ));
        }
        if seen.insert(value) {
            unique.push(value.clone());
        }
    }
    Ok(unique)
}

/// Compute the replacement list for the prefix command before committing it.
/// All operations validate the whole result and leave their inputs untouched.
pub fn update_prefixes(
    current: &[String],
    action: &str,
    values: &[String],
) -> Result<Vec<String>, RouterError> {
    match action {
        "reset" if values.is_empty() => Ok(default_prefixes()),
        "reset" => Err(RouterError::Prefix("reset takes no prefixes".into())),
        "set" => validate_prefixes(values),
        "add" => {
            let mut next = current.to_vec();
            next.extend(validate_prefixes(values)?);
            validate_prefixes(&next)
        }
        "remove" => {
            let remove = validate_prefixes(values)?;
            if remove.iter().any(|prefix| !current.contains(prefix)) {
                return Err(RouterError::Prefix(
                    "cannot remove an unconfigured prefix".into(),
                ));
            }
            let next: Vec<_> = current
                .iter()
                .filter(|prefix| !remove.contains(prefix))
                .cloned()
                .collect();
            validate_prefixes(&next)
        }
        _ => Err(RouterError::Prefix(format!("unknown action {action:?}"))),
    }
}
