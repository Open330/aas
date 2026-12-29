//! The commands of the README and of the guide are followed from top to bottom, so their account names have to work
//! together: aas refuses a name that another provider's account has.

use std::collections::HashMap;

/// The `aas` commands in the README's shell blocks, in order and without comments.
fn commands(readme: &str) -> Vec<Vec<&str>> {
    let mut in_block = false;
    let mut found = Vec::new();
    for line in readme.lines() {
        if line.starts_with("```") {
            in_block = line == "```bash";
        } else if in_block {
            let line = line.split('#').next().unwrap();
            let line = line.strip_prefix("eval \"$(").unwrap_or(line);
            if line.starts_with("aas ") {
                let words = line.split(|c: char| c.is_whitespace() || c == ')');
                found.push(words.skip(1).filter(|word| !word.is_empty()).collect());
            }
        }
    }
    found
}

#[test]
fn every_account_the_readme_uses_can_be_added_and_was() {
    // Git may check it out with CRLF on Windows.
    let guide = include_str!("../../../docs/guide.md").replace('\r', "");
    // Only the examples from here on stand for the reader's own accounts.
    let readme = &guide[guide.find("\n## Quick start\n").unwrap()..];
    let quick_start = &readme[..readme.find("## Agent skill").unwrap()];
    let kimi = &readme[readme.find("**Kimi / Moonshot.**").unwrap()..];

    let mut owners: HashMap<&str, &str> = HashMap::new();
    let mut used = 0;
    for command in commands(quick_start).into_iter().chain(commands(kimi)) {
        let providers = ["claude", "codex", "grok", "zai", "kimi", "pi", "agy"];
        match command[..] {
            ["login" | "load", provider, name, ..] if !name.starts_with('-') => {
                let owner = *owners.entry(name).or_insert(provider);
                assert_eq!(owner, provider, "`{name}` is used twice: {command:?}");
            }
            ["switch", provider, name, ..] => {
                assert_eq!(owners.get(name), Some(&provider), "{command:?}");
                used += 1;
            }
            ["exec" | "export" | "email", name, ..]
                if !name.starts_with('-') && !providers.contains(&name) =>
            {
                assert!(
                    owners.contains_key(name),
                    "`{name}` was never added: {command:?}"
                );
                used += 1;
            }
            _ => {}
        }
    }
    assert!(owners.len() >= 8 && used >= 9, "{owners:?} {used}");
}

#[test]
fn the_readme_names_only_commands_that_exist_and_sections_that_the_guide_has() {
    let readme = include_str!("../../../README.md").replace('\r', "");
    let guide = include_str!("../../../docs/guide.md").replace('\r', "");
    let slug = |title: &str| title.trim().to_lowercase().replace(' ', "-");
    let sections: Vec<String> = guide
        .lines()
        .filter_map(|line| line.strip_prefix("## "))
        .map(slug)
        .collect();
    let links: Vec<&str> = readme
        .split("docs/guide.md#")
        .skip(1)
        .map(|rest| rest.split(')').next().unwrap())
        .collect();
    assert!(links.len() >= 6, "{links:?}");
    for link in links {
        assert!(sections.iter().any(|section| section == link), "{link}");
    }
    let start = &readme[readme.find("\n## Quick start\n").unwrap()..];
    let start = &start[..start.find("\n## More\n").unwrap()];
    let words: std::collections::BTreeSet<&str> = start
        .split("aas ")
        .skip(1)
        .filter_map(|rest| rest.split(|c: char| !c.is_ascii_lowercase()).next())
        .collect();
    for command in [
        "load", "login", "setup", "usage", "exec", "switch", "here", "owner",
    ] {
        assert!(words.contains(command), "{command}: {words:?}");
        let help = std::process::Command::new(env!("CARGO_BIN_EXE_aas"))
            .args([command, "--help"])
            .output()
            .unwrap();
        assert!(help.status.success(), "{command}");
    }
}
