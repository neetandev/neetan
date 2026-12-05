//! Open trace list: failing tests that no mechanism of the core explains and that do not match
//! the clock slip pattern.
//!
//! The cause of these traces is unknown. They can be measurement errors or real behavior of the
//! CPU. Every entry names a group of the list header and the first gate divergence of the test.

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
};

use super::{
    clock_slip,
    moo::load_tests,
    single_step::{run_test, status_and_mask, suite_directory},
    single_step_bus::TestBus,
};

/// Prefix of a header line that declares a group.
const GROUP_PREFIX: &str = "# Group ";

/// Entry of the open trace list.
pub struct OpenEntry {
    /// Suite file stem.
    pub stem: String,
    /// Test hash.
    pub hash: String,
    /// Group tag.
    pub group: String,
    /// First gate divergence as column@row.
    pub first_divergence: String,
}

/// Content of the open trace list.
pub struct OpenList {
    /// Group tags of the header with their declared test counts, in header order.
    pub groups: Vec<(String, usize)>,
    /// Entries in file order.
    pub entries: Vec<OpenEntry>,
}

/// Path of the open trace list.
fn list_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/open_traces.txt")
}

/// Loads the open trace list.
pub fn load_list() -> OpenList {
    let path = list_path();
    let text = fs::read_to_string(&path).unwrap_or_else(|error| panic!("{path:?}: {error}"));
    parse_list(&text).unwrap_or_else(|error| panic!("{path:?}: {error}"))
}

/// Parses the text of the open trace list. Returns the malformed line as the error.
fn parse_list(text: &str) -> Result<OpenList, String> {
    let mut groups = Vec::new();
    let mut entries = Vec::new();
    for line in text.lines().map(str::trim) {
        if let Some(declaration) = line.strip_prefix(GROUP_PREFIX) {
            let (head, _) = declaration
                .split_once(':')
                .ok_or_else(|| format!("malformed group line {line}"))?;
            let (tag, count) = head
                .split_once(' ')
                .ok_or_else(|| format!("malformed group line {line}"))?;
            let count = count
                .parse()
                .map_err(|_| format!("malformed group count in {line}"))?;
            groups.push((tag.to_string(), count));
            continue;
        }
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let [stem, hash, group, first_divergence] = line.split_whitespace().collect::<Vec<_>>()[..]
        else {
            return Err(format!("malformed line {line}"));
        };
        entries.push(OpenEntry {
            stem: stem.to_string(),
            hash: hash.to_ascii_lowercase(),
            group: group.to_string(),
            first_divergence: first_divergence.to_string(),
        });
    }
    Ok(OpenList { groups, entries })
}

/// Returns the problems of the list that need no test run: a duplicated group line, a group
/// with the count 0, a duplicated entry, an entry in the clock slip list, a group outside the
/// header and a group count that differs from the header.
fn list_problems(list: &OpenList, clock_slip_hashes: &HashSet<String>) -> Vec<String> {
    let mut problems = Vec::new();
    let mut declared_tags = HashSet::new();
    for (tag, count) in &list.groups {
        if !declared_tags.insert(tag.as_str()) {
            problems.push(format!("group {tag}: duplicated group line"));
        }
        if *count == 0 {
            problems.push(format!("group {tag}: count 0"));
        }
    }
    let declared: HashMap<&str, usize> = list
        .groups
        .iter()
        .map(|(tag, count)| (tag.as_str(), *count))
        .collect();
    let mut seen = HashSet::new();
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for entry in &list.entries {
        if !seen.insert((entry.stem.as_str(), entry.hash.as_str())) {
            problems.push(format!("{} {}: duplicated entry", entry.stem, entry.hash));
        }
        if clock_slip_hashes.contains(&entry.hash) {
            problems.push(format!(
                "{} {}: also in clock_slip_traces.txt",
                entry.stem, entry.hash
            ));
        }
        if !declared.contains_key(entry.group.as_str()) {
            problems.push(format!(
                "{} {}: group {} is not in the header",
                entry.stem, entry.hash, entry.group
            ));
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

/// Returns the number of entries per group in header order.
pub fn group_counts(list: &OpenList) -> Vec<(String, usize)> {
    list.groups
        .iter()
        .map(|(tag, _)| {
            let count = list
                .entries
                .iter()
                .filter(|entry| &entry.group == tag)
                .count();
            (tag.clone(), count)
        })
        .collect()
}

/// Checks every entry of the open trace list: the test exists in its file, fails the gate with
/// the listed first divergence and is not in the clock slip list, no entry repeats, and every
/// group is a group of the header with the declared count. Panics with the problems.
pub fn check_list() {
    let list = load_list();
    let clock_slip_hashes: HashSet<String> = clock_slip::load_list()
        .into_iter()
        .map(|entry| entry.hash)
        .collect();
    let mut problems = list_problems(&list, &clock_slip_hashes);
    let mut grouped: HashMap<&str, Vec<&OpenEntry>> = HashMap::new();
    for entry in &list.entries {
        grouped.entry(entry.stem.as_str()).or_default().push(entry);
    }
    let mut bus = TestBus::new();
    for (stem, entries) in &grouped {
        let tests = load_tests(&suite_directory().join(format!("{stem}.MOO.gz")));
        for entry in entries {
            let Some(test) = tests.iter().find(|test| test.hash == entry.hash) else {
                problems.push(format!("{stem} {}: no such test", entry.hash));
                continue;
            };
            let flags_mask = status_and_mask(stem, &test.bytes).map_or(0xFFFF, |(_, mask)| mask);
            let run = run_test(&mut bus, test, flags_mask);
            if run.passed() {
                problems.push(format!("{stem} #{}: passes the gate", test.index));
                continue;
            }
            let first_divergence = run.failure_key();
            if first_divergence != entry.first_divergence {
                problems.push(format!(
                    "{stem} #{}: first divergence {first_divergence}, listed {}",
                    test.index, entry.first_divergence
                ));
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
    use std::collections::HashSet;

    use super::{list_problems, parse_list};

    /// List text with two groups and three entries.
    const LIST: &str = "\
# Group first 2: picture
# Group second 1: picture
A4 AAAA first t_state@10
A5 bbbb first lock@10
A5 cccc second t_state@14
";

    #[test]
    fn group_lines_declare_tags_and_counts() {
        let list = parse_list(LIST).unwrap();
        assert_eq!(
            list.groups,
            vec![("first".to_string(), 2), ("second".to_string(), 1)]
        );
        assert_eq!(list.entries.len(), 3);
        assert_eq!(list.entries[0].hash, "aaaa");
        assert_eq!(list.entries[1].first_divergence, "lock@10");
        assert!(list_problems(&list, &HashSet::new()).is_empty());
    }

    #[test]
    fn duplicates_unknown_groups_and_wrong_counts_are_problems() {
        let text = format!("{LIST}A5 cccc second t_state@14\nA6 dddd third t_state@9\n");
        let list = parse_list(&text).unwrap();
        let slip_hashes = HashSet::from(["aaaa".to_string()]);
        let problems = list_problems(&list, &slip_hashes);
        assert_eq!(problems.len(), 4, "{problems:?}");
    }

    #[test]
    fn duplicated_group_line_is_a_problem() {
        let list = parse_list(&format!("# Group first 2: picture\n{LIST}")).unwrap();
        let problems = list_problems(&list, &HashSet::new());
        assert_eq!(
            problems,
            vec!["group first: duplicated group line".to_string()]
        );
    }

    #[test]
    fn group_with_count_zero_is_a_problem() {
        let list = parse_list(&format!("{LIST}# Group empty 0: picture\n")).unwrap();
        let problems = list_problems(&list, &HashSet::new());
        assert_eq!(problems, vec!["group empty: count 0".to_string()]);
    }

    #[test]
    fn entry_without_first_divergence_is_malformed() {
        assert!(parse_list("A4 aaaa first\n").is_err());
    }
}
