//! Named sets of environment variables.
//!
//! A request names them with `"preset"`. They come from `presets.json` in
//! the pmq folder, which maps a name to an object of variables:
//!
//! ```json
//! {"compose": {"COMPOSE_PROJECT_NAME": "shop", "COMPOSE_FILE": "compose.ci.yaml"}}
//! ```
//!
//! A few are built in; an entry in the file with the same name replaces one.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use crate::protocol::PRESETS;

pub type Variables = BTreeMap<String, String>;
pub type Presets = BTreeMap<String, Variables>;

fn built_in() -> Presets {
    let set =
        |pairs: &[(&str, &str)]| pairs.iter().map(|(name, value)| (name.to_string(), value.to_string())).collect();
    Presets::from([
        // What tools check to behave as they do on a build server: no
        // prompts, no colour, no progress bars.
        ("ci".to_string(), set(&[("CI", "true"), ("NO_COLOR", "1"), ("TERM", "dumb")])),
        // npm prints one "npm verbose" or "npm http" line per step when its
        // log level was raised; this puts it back to errors only.
        (
            "quiet-npm".to_string(),
            set(&[
                ("npm_config_loglevel", "error"),
                ("npm_config_progress", "false"),
                ("npm_config_fund", "false"),
                ("npm_config_audit", "false"),
                ("npm_config_update_notifier", "false"),
            ]),
        ),
    ])
}

/// Every preset a request may name. An unreadable or malformed file is
/// reported, and the built-in ones still work.
pub fn load(dir: &Path) -> (Presets, Option<String>) {
    let mut presets = built_in();
    let data = match fs::read(dir.join(PRESETS)) {
        Ok(data) => data,
        Err(_) => return (presets, None),
    };
    match serde_json::from_slice::<Presets>(&data) {
        Ok(from_file) => {
            presets.extend(from_file);
            (presets, None)
        }
        Err(error) => (presets, Some(format!("{PRESETS} is not usable: {error}"))),
    }
}

/// The variables of the named presets, in order; a later one wins.
pub fn resolve(dir: &Path, names: &[String]) -> Result<Vec<(String, String)>, String> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let (presets, problem) = load(dir);
    let mut variables = Vec::new();
    for name in names {
        let Some(found) = presets.get(name) else {
            let known: Vec<&str> = presets.keys().map(String::as_str).collect();
            let hint = problem.as_ref().map(|problem| format!(" ({problem})")).unwrap_or_default();
            return Err(format!("unknown \"preset\" {name:?}: there are {}{hint}", known.join(", ")));
        };
        variables.extend(found.iter().map(|(name, value)| (name.clone(), value.clone())));
    }
    Ok(variables)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_file_adds_to_and_replaces_the_built_in_presets() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load(dir.path()).0.contains_key("quiet-npm"));
        fs::write(dir.path().join(PRESETS), r#"{"compose":{"A":"1"},"ci":{"CI":"yes"}}"#).unwrap();
        let (presets, problem) = load(dir.path());
        assert_eq!(problem, None);
        assert_eq!(presets["compose"]["A"], "1");
        assert_eq!(presets["ci"], Variables::from([("CI".to_string(), "yes".to_string())]));
        assert_eq!(
            resolve(dir.path(), &["compose".to_string(), "ci".to_string()]).unwrap(),
            [("A".to_string(), "1".to_string()), ("CI".to_string(), "yes".to_string())]
        );
        assert!(resolve(dir.path(), &["nope".to_string()]).unwrap_err().contains("compose"));
    }

    #[test]
    fn a_broken_file_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(PRESETS), "{not json").unwrap();
        let (presets, problem) = load(dir.path());
        assert!(presets.contains_key("ci"));
        assert!(problem.unwrap().contains("presets.json"));
    }
}
