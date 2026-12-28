//! The keys and secrets that the operator gives in a variable or a file: the keys shared with the
//! app's server, and the object storage's secret ([`read_secret`]).

use cairndb_crypto::Key;
use cairndb_relay::parse_keys;
use zeroize::Zeroizing;

/// The keys in the variable `name`, or in the file that `name` with `_FILE` names; `None` when
/// neither is set. Adds to `warnings` when other users can read the file.
pub(crate) fn read_keys(
    variable: &impl Fn(&str) -> Option<String>,
    name: &str,
    warnings: &mut Vec<String>,
) -> Result<Option<Vec<Key>>, String> {
    read_secret(variable, name, warnings)?
        .map(|(name, text)| parse_keys(&name, &text))
        .transpose()
}

/// The text in the variable `name`, or in the file that `name` with `_FILE` names, with the name
/// of the variable that gave it; `None` when neither is set. The text is wiped from memory once
/// dropped. Adds to `warnings` when other users can read the file.
pub(crate) fn read_secret(
    variable: &impl Fn(&str) -> Option<String>,
    name: &str,
    warnings: &mut Vec<String>,
) -> Result<Option<(String, Zeroizing<String>)>, String> {
    let file = format!("{name}_FILE");
    match (variable(name).map(Zeroizing::new), variable(&file)) {
        (None, None) => Ok(None),
        (Some(text), None) => Ok(Some((name.to_owned(), text))),
        (None, Some(path)) => {
            let text = std::fs::read_to_string(&path)
                .map(Zeroizing::new)
                .map_err(|e| format!("{file}: {path}: {e}"))?;
            if shared_with_others(&path) {
                warnings.push(format!(
                    "{file}: {path} can be read by users other than its owner; \
                     make it readable by the relay's user only (chmod 600)"
                ));
            }
            Ok(Some((file, text)))
        }
        (Some(_), Some(_)) => Err(format!("{name} and {file}: set only one")),
    }
}

/// Whether the file at `path` can be read by its group or by others (Unix only).
#[cfg(unix)]
fn shared_with_others(path: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o044 != 0)
}

/// Other systems have no mode bits to look at.
#[cfg(not(unix))]
fn shared_with_others(_: &str) -> bool {
    false
}
