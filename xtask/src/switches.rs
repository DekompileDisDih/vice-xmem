//! Every `VICTORY_*` switch the documents name is read by the code (#49).
//!
//! A switch is read through a string literal of its whole name
//! (`std::env::var("VICTORY_X")`, `crate::switch::on("VICTORY_X")`,
//! `crate::ab::pick("VICTORY_X")`). The launcher also reads switches through
//! braced shell parameter expansions in run.sh. xtask's own files are left
//! out of the search: this module's tests name switches of their own.

use std::collections::BTreeSet;

/// The `VICTORY_*` names in `text`, without trailing underscores (a prefix
/// such as `VICTORY_` alone or `VICTORY_...` is not a name).
fn names(text: &str) -> BTreeSet<String> {
    const PREFIX: &str = "VICTORY_";
    let mut found = BTreeSet::new();
    let mut rest = text;
    while let Some(at) = rest.find(PREFIX) {
        let tail = &rest[at + PREFIX.len()..];
        let len = tail
            .bytes()
            .take_while(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || *b == b'_')
            .count();
        let suffix = tail[..len].trim_end_matches('_');
        if !suffix.is_empty() {
            found.insert(format!("{PREFIX}{suffix}"));
        }
        rest = &tail[len..];
    }
    found
}

/// Recognize the launcher's braced reads, including its default-value form.
/// This is a textual check like the Rust literal check, not a shell parser.
fn shell_reads(source: &str, name: &str) -> bool {
    source
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .flat_map(|line| line.split("${").skip(1))
        .filter_map(|tail| tail.strip_prefix(name))
        .any(|tail| tail.starts_with('}') || tail.starts_with(":-"))
}

/// The documented names absent from both Rust literals and launcher reads.
fn unread<'a>(
    documented: &'a BTreeSet<String>,
    sources: &[String],
    launcher: &str,
) -> Vec<&'a str> {
    documented
        .iter()
        .filter(|name| {
            let quoted = format!("\"{name}\"");
            !sources.iter().any(|s| s.contains(&quoted)) && !shell_reads(launcher, name)
        })
        .map(String::as_str)
        .collect()
}

#[test]
fn documented_switches_are_read() {
    let root = crate::workspace_root();
    let files = crate::policy::list_files(&root, false).unwrap();
    let read = |path: &String| std::fs::read_to_string(root.join(path)).ok();
    let mut documented = BTreeSet::new();
    let mut doc_of = Vec::new();
    for path in files.iter().filter(|p| p.ends_with(".md")) {
        for name in names(&read(path).unwrap_or_default()) {
            doc_of.push((name.clone(), path.clone()));
            documented.insert(name);
        }
    }
    let sources: Vec<String> = files
        .iter()
        .filter(|p| p.ends_with(".rs") && !p.starts_with("xtask/"))
        .filter_map(read)
        .collect();
    assert!(
        !documented.is_empty(),
        "no VICTORY_* names found in the Markdown files"
    );
    let launcher = if files.iter().any(|path| path == "run.sh") {
        std::fs::read_to_string(root.join("run.sh")).expect("read launcher")
    } else {
        String::new()
    };
    let dead = unread(&documented, &sources, &launcher);
    let report: Vec<String> = dead
        .iter()
        .map(|name| {
            let docs: Vec<&str> = doc_of
                .iter()
                .filter(|(n, _)| n == name)
                .map(|(_, p)| p.as_str())
                .collect();
            format!("{name} (named in {})", docs.join(", "))
        })
        .collect();
    assert!(
        dead.is_empty(),
        "switches the documents name but no Rust source or launcher reads: {}",
        report.join("; ")
    );
}

#[test]
fn finds_whole_names_only() {
    let text =
        "`VICTORY_LATE_WAIT=3`, VICTORY_LATE_WAITS, `VICTORY_...`, VICTORY_ alone, VICTORY_X_ end";
    let found: Vec<String> = names(text).into_iter().collect();
    assert_eq!(
        found,
        ["VICTORY_LATE_WAIT", "VICTORY_LATE_WAITS", "VICTORY_X"]
    );
}

#[test]
fn a_longer_name_does_not_read_a_shorter_one() {
    let documented = names("VICTORY_LATE_WAIT and VICTORY_WIDE_BACK");
    let sources = [
        "std::env::var_os(\"VICTORY_LATE_WAITS\")".to_owned(),
        "on(\"VICTORY_WIDE_BACK\")".to_owned(),
    ];
    assert_eq!(unread(&documented, &sources, ""), ["VICTORY_LATE_WAIT"]);
}

#[test]
fn launcher_reads_whole_switches_without_counting_comment_only_lines() {
    let documented = names(
        "VICTORY_GPU_GUARD VICTORY_GPU_GUARD_PERCENT VICTORY_RAM_GUARD_STALL \
         VICTORY_STEAMDECK VICTORY_UNUSED VICTORY_GPU VICTORY_ASSIGNED",
    );
    let launcher = r#"
        # ${VICTORY_UNUSED:-0}
        VICTORY_ASSIGNED=1
        if [ "${VICTORY_GPU_GUARD:-0}" = 1 ] || [ "${VICTORY_STEAMDECK}" = 1 ]; then
          guard=${VICTORY_GPU_GUARD_PERCENT:-85}
          stall=${VICTORY_RAM_GUARD_STALL:-${RAM_GUARD_STALL:-40}}
        fi
    "#;
    assert_eq!(
        unread(&documented, &[], launcher),
        ["VICTORY_ASSIGNED", "VICTORY_GPU", "VICTORY_UNUSED"]
    );
}
