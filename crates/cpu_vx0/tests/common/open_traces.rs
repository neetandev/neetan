//! Open trace list: failing tests that no mechanism of the core explains.
//!
//! The cause of these traces is unknown. They can be electrical effects of the captured chip or
//! defined behavior of the CPU. Every entry names a group of the list header and the first
//! divergence of the test.

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
};

use cpu_vx0::NecVx0Model;

use super::single_step::{first_divergences, suite_file_path};

/// Prefix of a header line that declares a group.
const GROUP_PREFIX: &str = "# Group ";

/// Entry of the open trace list.
struct OpenEntry {
    /// Directory of the suite relative to the SingleStepTests submodule.
    suite: String,
    /// Suite file stem.
    stem: String,
    /// Test hash.
    hash: String,
    /// Group tag.
    group: String,
    /// First divergence as signal@clock.
    first_divergence: String,
}

/// Content of the open trace list.
struct OpenList {
    /// Group tags of the header with their declared test counts, in header order.
    groups: Vec<(String, usize)>,
    /// Entries in file order.
    entries: Vec<OpenEntry>,
}

/// Loads the open trace list.
fn load_list() -> OpenList {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/open_traces.txt");
    let text = fs::read_to_string(&path).unwrap_or_else(|error| panic!("{path:?}: {error}"));
    parse_list(&text).unwrap_or_else(|error| panic!("{path:?}: {error}"))
}

/// Parses the text of the open trace list. Returns the malformed line as the error.
fn parse_list(text: &str) -> Result<OpenList, String> {
    let mut groups = Vec::new();
    let mut entries = Vec::new();
    for line in text.lines().map(str::trim) {
        if let Some(declaration) = line.strip_prefix(GROUP_PREFIX) {
            let (tag, count) = declaration
                .split_once(':')
                .and_then(|(head, _)| head.split_once(' '))
                .ok_or_else(|| format!("malformed group line {line}"))?;
            let count = count
                .parse()
                .map_err(|_| format!("malformed group count in {line}"))?;
            groups.push((tag.to_owned(), count));
            continue;
        }
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let [file, hash, group, first_divergence] = line.split_whitespace().collect::<Vec<_>>()[..]
        else {
            return Err(format!("malformed line {line}"));
        };
        let (suite, stem) = file
            .rsplit_once('/')
            .ok_or_else(|| format!("malformed suite file in {line}"))?;
        entries.push(OpenEntry {
            suite: suite.to_owned(),
            stem: stem.to_owned(),
            hash: hash.to_ascii_lowercase(),
            group: group.to_owned(),
            first_divergence: first_divergence.to_owned(),
        });
    }
    Ok(OpenList { groups, entries })
}

/// Returns the problems of the list that need no test run: a duplicated group line, a group
/// with the count 0, a duplicated entry, a group outside the header and a group count that
/// differs from the header.
fn list_problems(list: &OpenList) -> Vec<String> {
    let mut problems = Vec::new();
    let mut declared = HashSet::new();
    for (tag, count) in &list.groups {
        if !declared.insert(tag.as_str()) {
            problems.push(format!("group {tag}: duplicated group line"));
        }
        if *count == 0 {
            problems.push(format!("group {tag}: count 0"));
        }
    }
    let mut seen = HashSet::new();
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for entry in &list.entries {
        let name = format!("{}/{} {}", entry.suite, entry.stem, entry.hash);
        if !declared.contains(entry.group.as_str()) {
            problems.push(format!(
                "{name}: group {} is not in the header",
                entry.group
            ));
        }
        if !seen.insert(name.clone()) {
            problems.push(format!("{name}: duplicated entry"));
        }
        *counts.entry(entry.group.as_str()).or_default() += 1;
    }
    for (tag, count) in &list.groups {
        let listed = counts.get(tag.as_str()).copied().unwrap_or(0);
        if listed != *count {
            problems.push(format!(
                "group {tag}: header count {count}, {listed} entries"
            ));
        }
    }
    problems
}

/// Returns the hashes of the listed tests of the file `stem` of the suite `suite`.
pub fn open_hashes(suite: &str, stem: &str) -> HashSet<String> {
    load_list()
        .entries
        .into_iter()
        .filter(|entry| entry.suite == suite && entry.stem == stem)
        .map(|entry| entry.hash)
        .collect()
}

/// Checks the structure of the open trace list and every entry of the suite `suite`: the suite
/// file exists, and the test exists and fails with the listed first divergence on a CPU of
/// `model`. Panics with the problems.
pub fn check_list(model: NecVx0Model, suite: &str) {
    let list = load_list();
    let mut problems = list_problems(&list);
    let files: HashSet<PathBuf> = list
        .entries
        .iter()
        .map(|entry| suite_file_path(&entry.suite, &entry.stem))
        .collect();
    for file in files.iter().filter(|file| !file.exists()) {
        problems.push(format!("{}: no such suite file", file.display()));
    }
    let mut grouped: HashMap<&str, Vec<&OpenEntry>> = HashMap::new();
    for entry in list.entries.iter().filter(|entry| entry.suite == suite) {
        grouped.entry(entry.stem.as_str()).or_default().push(entry);
    }
    for (stem, entries) in &grouped {
        let hashes = entries.iter().map(|entry| entry.hash.clone()).collect();
        let divergences = first_divergences(model, suite, stem, &hashes);
        for entry in entries {
            match divergences.get(&entry.hash) {
                None => problems.push(format!("{stem} {}: no such test", entry.hash)),
                Some(None) => problems.push(format!("{stem} {}: passes", entry.hash)),
                Some(Some(divergence)) if *divergence != entry.first_divergence => {
                    problems.push(format!(
                        "{stem} {}: first divergence {divergence}, listed {}",
                        entry.hash, entry.first_divergence
                    ));
                }
                Some(Some(_)) => {}
            }
        }
    }
    assert!(
        problems.is_empty(),
        "problems of open_traces.txt:\n{}",
        problems.join("\n")
    );
}

#[cfg(test)]
mod tests {
    use super::{list_problems, parse_list};

    /// List text with two groups and three entries.
    const LIST: &str = "\
# Group first 2: picture
# Group second 1: picture
suite/core/A4 AAAA first ALE@10
suite/core/A5 bbbb first LOCK@10
suite/core/A5 cccc second T-state@14
";

    #[test]
    fn lines_hold_groups_and_entries() {
        let list = parse_list(LIST).unwrap();
        assert_eq!(
            list.groups,
            [("first".to_owned(), 2), ("second".to_owned(), 1)]
        );
        assert_eq!(list.entries.len(), 3);
        assert_eq!(list.entries[0].suite, "suite/core");
        assert_eq!(list.entries[0].stem, "A4");
        assert_eq!(list.entries[0].hash, "aaaa");
        assert_eq!(list.entries[1].first_divergence, "LOCK@10");
        assert!(list_problems(&list).is_empty());
    }

    #[test]
    fn duplicates_unknown_groups_and_wrong_counts_are_problems() {
        let text = format!(
            "{LIST}# Group first 2: picture\n# Group empty 0: picture\n\
             suite/core/A5 cccc second T-state@14\nsuite/core/A6 dddd third ALE@9\n"
        );
        let mut problems = list_problems(&parse_list(&text).unwrap());
        problems.sort();
        assert_eq!(
            problems,
            [
                "group empty: count 0",
                "group first: duplicated group line",
                "group second: header count 1, 2 entries",
                "suite/core/A5 cccc: duplicated entry",
                "suite/core/A6 dddd: group third is not in the header",
            ]
        );
    }

    #[test]
    fn incomplete_entry_is_malformed() {
        assert!(parse_list("suite/core/A4 aaaa first\n").is_err());
        assert!(parse_list("A4 aaaa first ALE@9\n").is_err());
    }
}
