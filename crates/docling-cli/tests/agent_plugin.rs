//! The coding-agent plugin (`plugin/`, listed by `.claude-plugin/marketplace.json`)
//! says only what the binary does: the manifests name one plugin, the server
//! is started with flags it takes, the skills have the front matter agents
//! load them by, and every flag a skill teaches is one `docling-rs --help`
//! or `docling-rs mcp --help` lists. An agent follows a stale skill to the
//! letter, so a renamed flag has to fail here.

use std::path::PathBuf;
use std::process::Command;

use serde_json::Value;

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read(rel: &str) -> String {
    std::fs::read_to_string(repo().join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

fn json(rel: &str) -> Value {
    serde_json::from_str(&read(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

fn help(args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_docling-rs"))
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// `(directory name, SKILL.md)` of every skill the plugin ships.
fn skills() -> Vec<(String, String)> {
    let mut skills: Vec<_> = std::fs::read_dir(repo().join("plugin/skills"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .map(|name| {
            let text = read(&format!("plugin/skills/{name}/SKILL.md"));
            (name, text)
        })
        .collect();
    skills.sort();
    assert!(!skills.is_empty());
    skills
}

#[test]
fn the_marketplace_lists_the_plugin() {
    let market = json(".claude-plugin/marketplace.json");
    let plugin = json("plugin/.claude-plugin/plugin.json");
    let [entry] = market["plugins"].as_array().unwrap().as_slice() else {
        panic!("one plugin");
    };
    assert_eq!(entry["name"], plugin["name"]);
    assert_eq!(entry["description"], plugin["description"]);
    assert_eq!(entry["source"], "./plugin");
    // A version pins every installed copy until someone raises it, and no
    // release step does; without one an update follows the commit.
    assert!(plugin.get("version").is_none() && entry.get("version").is_none());
}

#[test]
fn the_plugin_starts_the_launcher_with_flags_it_takes() {
    let config = json("plugin/.mcp.json");
    let server = &config["mcpServers"]["docling"];
    assert_eq!(server["command"], "uvx");
    let args = server["args"].as_array().unwrap();
    assert_eq!(args[0], "docling-rs-mcp");
    let help = help(&["mcp", "--help"]);
    for arg in &args[1..] {
        let arg = arg.as_str().unwrap();
        if arg.starts_with("--") {
            assert!(help.contains(arg), "the plugin passes {arg}");
        }
    }
}

/// The Agent Skills rules (agentskills.io): `name` is the directory's, at
/// most 64 of `a-z0-9-`; `description` at most 1024 characters, on one
/// line and without the `: ` that ends a plain YAML scalar.
#[test]
fn the_skills_have_the_front_matter_agents_read() {
    for (dir, text) in skills() {
        let front = text
            .strip_prefix("---\n")
            .and_then(|t| t.split_once("\n---\n"))
            .unwrap_or_else(|| panic!("{dir}: no front matter"))
            .0;
        let field = |key: &str| {
            front
                .lines()
                .find_map(|l| l.strip_prefix(key)?.strip_prefix(": "))
                .unwrap_or_else(|| panic!("{dir}: no {key}"))
        };
        assert_eq!(field("name"), dir);
        assert!(
            dir.len() <= 64
                && dir
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
            "{dir}"
        );
        let description = field("description");
        assert!(description.chars().count() <= 1024, "{dir}");
        assert!(
            !description.contains(": ") && !description.contains(" #"),
            "{dir}: not a plain YAML scalar"
        );
    }
}

#[test]
fn the_skills_teach_flags_that_exist() {
    // uv's, cargo's, docker's and the launcher's own.
    const OTHERS: [&str; 5] = [
        "--no-project",
        "--with",
        "--locked",
        "--download-models",
        "--help",
    ];
    let known = help(&["--help"]) + &help(&["mcp", "--help"]);
    let known: Vec<&str> = flags(&known).collect();
    let mut seen = 0;
    for (dir, text) in skills() {
        for flag in flags(&text).filter(|f| !OTHERS.contains(f)) {
            assert!(known.contains(&flag), "{dir} teaches {flag}");
            seen += 1;
        }
    }
    assert!(seen > 5, "the scan found {seen} flags");
}

/// The `--long-flags` in `text`.
fn flags(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
        .filter(|w| {
            w.strip_prefix("--")
                .is_some_and(|f| f.starts_with(|c: char| c.is_ascii_lowercase()))
        })
}
