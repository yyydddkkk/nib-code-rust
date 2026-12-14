use super::*;

fn put(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

#[test]
fn frontmatter_forms_and_limits() {
    for value in ["plain", "'plain'", "\"plain\"", "|\n  plain", ">\n  plain"] {
        let s = skills::parse(
            &format!("---\ndescription: {value}\n---\n"),
            "fallback",
            Path::new("/a"),
        )
        .unwrap();
        assert_eq!(s.description, "plain");
        assert_eq!(s.name, "fallback");
    }
    for (value, expected) in [
        (">\n  first\n  second", "first second"),
        ("|\n  first\n  second", "first\nsecond"),
        ("'it''s fine' # comment", "it's fine"),
        ("\"a\\\"b\" # comment", "a\"b"),
    ] {
        assert_eq!(
            skills::parse(
                &format!("---\ndescription: {value}\n---\n"),
                "fallback",
                Path::new("/a")
            )
            .unwrap()
            .description,
            expected
        );
    }
    for text in [
        "---\nname: no\n---",
        "---\ndescription: \"\"\n---",
        "---\ndescription: no",
        "---\ndescription: 'abc\n---",
        "body",
    ] {
        assert!(skills::parse(text, "fallback", Path::new("/a")).is_err());
    }
    let text = format!("---\ndescription: {}\n---", "你".repeat(2048));
    assert_eq!(
        skills::parse(&text, "fallback", Path::new("/a"))
            .unwrap()
            .description,
        "你".repeat(1024)
    );
}

#[test]
fn frozen_index_selection_and_explicit_mentions() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("data");
    let user = temp.path().join("user");
    let project = temp.path().join("project");
    let skill = project.join(".nib/skills/example/SKILL.md");
    put(
        &skill,
        "---\ndescription: Example <task> & 'quote'\n---\nFull instructions",
    );
    put(
        &project.join(".nib/skills/manual/SKILL.md"),
        "---\ndescription: Hidden\ndisable-model-invocation: true\n---\nManual body",
    );
    put(
        &project.join(".nib/skills/bad/SKILL.md"),
        "---\nname: bad\n---",
    );
    assert_eq!(
        Snapshot::load(&home, &user, &project)
            .unwrap()
            .append_index("BASE"),
        "BASE"
    );
    put(
        &home.join("config.toml"),
        "[skills]\nexample = true\nmanual = true\nmissing = true\n",
    );
    let snapshot = Snapshot::load(&home, &user, &project).unwrap();
    assert_eq!(snapshot.indexed, ["example"]);
    assert_eq!(snapshot.skills.len(), 2);
    assert_eq!(snapshot.skipped.len(), 2);
    assert_eq!(snapshot.missing, ["missing"]);
    let index = snapshot.append_index("BASE");
    assert!(index.contains("Example &lt;task&gt; &amp; &apos;quote&apos;"));
    assert!(!index.contains("Manual body") && !index.contains("Full instructions"));
    let matches =
        snapshot.mentioned("use $manual, $manual x$example $HOME $example-other $example");
    assert_eq!(
        matches.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
        ["manual", "example"]
    );
    let wire = serde_json::to_string(&snapshot).unwrap();
    fs::remove_file(skill).unwrap();
    put(&home.join("config.toml"), "[skills]\nexample = false\n");
    let resumed: Snapshot = serde_json::from_str(&wire).unwrap();
    assert_eq!(resumed, snapshot);
    assert_eq!(resumed.append_index("BASE"), index);
    assert_eq!(
        Snapshot::load(&home, &user, &project)
            .unwrap()
            .append_index("BASE"),
        "BASE"
    );
}

#[test]
fn config_strings_do_not_enable_extensions() {
    let settings = Settings::parse(
        "open = \"\"\"\n[skills]\nexample = true\n[plugins]\nexample = true\n#\"\"\"\n",
    )
    .unwrap();
    assert!(settings.skills.is_empty() && settings.plugins.is_empty());
    let settings = Settings::parse("skills = { example = true }").unwrap();
    assert!(settings.skills.contains("example"));
}

#[test]
fn standalone_servers_follow_declarations_not_switches() {
    let settings = Settings::parse(
        r#"[mcp.zulu]
command = "fixture"
[mcp]
alpha = true
middle = false
zulu = true
[mcp.middle]
command = "fixture"
[mcp.alpha]
command = "fixture"
"#,
    )
    .unwrap();
    assert_eq!(
        settings
            .servers
            .iter()
            .map(|s| (s.id.as_str(), s.enabled))
            .collect::<Vec<_>>(),
        [("zulu", true), ("middle", false), ("alpha", true)]
    );
}

#[test]
fn standalone_errors_point_to_fields_or_conflicting_section() {
    for (fields, line, reason) in [
        (
            "command = \"x\"\nenv = [\"BAD=value\"]",
            5,
            "Invalid environment variable name",
        ),
        (
            "url = \"https://example.invalid\"\nheader_env = \"BAD-NAME\"",
            5,
            "Invalid environment variable name",
        ),
        (
            "url = \"file:///x\"",
            4,
            "MCP URL must be HTTP(S) without credentials",
        ),
        ("command = \"x\"\nargs = [1]", 5, "Expected string"),
        (
            "command = \"x\"\nheader_env = \"KEY\"",
            3,
            "header_env requires url",
        ),
    ] {
        let text = format!("[mcp]\nx = false\n[mcp.x]\n{fields}\n");
        assert_eq!(
            Settings::parse(&text).unwrap_err().to_string(),
            format!("config.toml:{line}: {reason}")
        );
    }
}

#[test]
fn config_reference_valid_and_invalid_cases() {
    let parsed = Settings::parse("[mcp]\ngithub = true\n[mcp.github]\ncommand = \"server\"\nargs = [\"stdio\"]\nenv = [\"GITHUB_TOKEN\"]\n[mcp.docs]\nurl = \"https://example.invalid/mcp\"\nheader_env = \"DOCS_MCP_TOKEN\"\n").unwrap();
    assert_eq!(parsed.servers.len(), 2);
    // Zig 87d4578a src/config/parse.zig:587-591 asserts enabled [0],
    // disabled [1], and GITHUB_TOKEN on [0], not alphabetical docs first.
    assert_eq!(parsed.servers[0].id, "github");
    assert!(parsed.servers[0].enabled);
    assert_eq!(parsed.servers[0].env, ["GITHUB_TOKEN"]);
    assert_eq!(parsed.servers[1].id, "docs");
    assert!(!parsed.servers[1].enabled);
    assert_eq!(
        parsed.servers[1].header_env.as_deref(),
        Some("DOCS_MCP_TOKEN")
    );
    for text in [
        "[mcp.x]\ncommand = \"x\"\nurl = \"http://x\"",
        "[mcp.x]\nargs = []",
        "[mcp.x]\nurl = \"file:///x\"",
        "[mcp.x]\nurl = \"https://user:secret@x\"",
        "[mcp.x]\ncommand = \"x\"\nenv = [\"X=secret\"]",
        "[mcp.x]\ncommand = \"x\"\ncommand = \"y\"",
        "[mcp.x]\ncommand = \"x\"\nheader_env = \"KEY\"",
        "[mcp_dynamic]\ncommand = \"x\"",
        "[mcp]\nx = \"true\"",
        "[mcp.bad.id]\ncommand = \"x\"",
        "[mcp.x]\nurl = \"https://x\"\nargs = [\"x\"]",
        "[mcp.x]\nurl = \"https://x\"\nargs = []",
        "[mcp.openai]\ncommand = \"x\"",
        "[mcp.x]\ncommand = \"x\"\n[mcp.x]\ncommand = \"y\"",
        "[plugins]\nx = 1",
    ] {
        assert!(Settings::parse(text).is_err(), "{text}");
    }
}

#[test]
fn frozen_package_catalog_inherited_even_after_registration_removed() {
    let temp = tempfile::tempdir().unwrap();
    let home = fs::canonicalize(temp.path()).unwrap().join("data");
    let root = home.join("plugins/store").join("a".repeat(32));
    put(
        &root.join(".claude-plugin/plugin.json"),
        r#"{"name":"example","defaultEnabled":true}"#,
    );
    put(
        &root.join("skills/review/SKILL.md"),
        "---\ndescription: Review\n---\nbody",
    );
    put(&root.join("commands/check.md"), "Check $ARGUMENTS");
    put(
        &root.join(".mcp.json"),
        r#"{"local":{"command":"fixture","env":{"TOKEN":"${FIXTURE_TOKEN}"}}}"#,
    );
    let record = home.join("plugins/installed/example");
    put(&record, root.to_str().unwrap());
    let user = temp.path().join("user");
    let project = temp.path().join("project");
    let off = Snapshot::load(&home, &user, &project).unwrap();
    assert_eq!(off.installed, ["example"]);
    assert!(
        off.skills.is_empty() && off.servers.is_empty() && off.command("/example:check").is_none()
    );
    put(&home.join("config.toml"), "[plugins]\nexample = true\n");
    let old = Snapshot::load(&home, &user, &project).unwrap();
    assert_eq!(old.indexed, ["example:review"]);
    assert_eq!(
        old.mentioned("$example:review $example:check $example:review")
            .len(),
        2
    );
    assert!(old.command("/example:check one two").unwrap().command);
    assert!(old.command("/example:check-other").is_none());
    assert!(
        old.expand("/example:check one two")
            .contains("Check one two")
    );
    for input in [
        "/ example:check files",
        "/\texample:check files",
        "/\nexample:check files",
        "/example:check\rfiles",
    ] {
        assert!(old.command(input).is_none(), "{input:?}");
        assert_eq!(old.expand(input), input);
    }
    assert_eq!(old.servers[0].env_bindings["TOKEN"], "${FIXTURE_TOKEN}");
    fs::remove_file(record).unwrap();
    put(&home.join("config.toml"), "[plugins]\nexample = false\n");
    let child = old.clone();
    assert_eq!(old, child);
    assert!(child.expand("/example:check again").contains("Check again"));
    #[cfg(unix)]
    {
        // A replaced directory must not redirect a frozen command, even to
        // another directory inside the original package.
        let commands = root.join("commands");
        let replacement = root.join("replacement");
        fs::rename(&commands, &replacement).unwrap();
        std::os::unix::fs::symlink(&replacement, &commands).unwrap();
        assert_eq!(child.expand("/example:check again"), "/example:check again");
        assert!(Package::load(&root).is_err());
    }
    // Validate a frozen catalog without the store, config or registration.
    fs::remove_dir_all(&root).unwrap();
    let value = serde_json::to_value(&old).unwrap();
    let restored: Snapshot = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(restored, old);
    assert_eq!(
        restored.command("/example:check"),
        old.command("/example:check")
    );
    assert_eq!(
        restored.summary(),
        "Skills: 1 on · 2 found · 0 missing · 0 skipped\nPlugins: 1 on · 1 installed\nMCP: 1 declared (not connected)"
    );

    // Each corruption is independently rejected, through the public serde
    // interface used by Session restore, not just a separate CLI validator.
    use serde_json::json;
    type Mutation = (&'static str, fn(&mut serde_json::Value));
    let cases: &[Mutation] = &[
        ("unknown index", |v| v["indexed"] = json!(["absent"])),
        ("manual index", |v| {
            v["indexed"] = json!(["example:check", "example:review"])
        }),
        ("missing package index", |v| v["indexed"] = json!([])),
        ("duplicate index", |v| {
            v["indexed"] = json!(["example:review", "example:review"])
        }),
        ("duplicate skill", |v| {
            let skill = v["skills"][0].clone();
            v["skills"].as_array_mut().unwrap().push(skill);
        }),
        ("missing existing skill", |v| {
            v["missing"] = json!(["example:check"])
        }),
        ("orphan package skill", |v| v["enabled_plugins"] = json!([])),
        ("uninstalled package", |v| v["installed"] = json!([])),
        ("different package copy", |v| {
            v["enabled_plugins"][0]["skills"][0]["description"] = json!("different")
        }),
        ("relative path", |v| {
            v["skills"][0]["location"] = json!("relative.md")
        }),
        ("escaping package path", |v| {
            let path = format!(
                "{}/../outside.md",
                v["enabled_plugins"][0]["root"].as_str().unwrap()
            );
            v["skills"][0]["location"] = json!(path);
            v["enabled_plugins"][0]["skills"][0]["location"] = json!(path);
        }),
        ("disabled server", |v| {
            v["servers"][0]["enabled"] = json!(false)
        }),
        ("duplicate server", |v| {
            let server = v["servers"][0].clone();
            v["servers"].as_array_mut().unwrap().push(server);
        }),
        ("server mismatch", |v| {
            v["enabled_plugins"][0]["servers"][0]["command"] = json!("other")
        }),
        ("invalid template", |v| {
            v["servers"][0]["env_bindings"]["TOKEN"] = json!("${BAD-NAME}");
            v["enabled_plugins"][0]["servers"][0]["env_bindings"]["TOKEN"] = json!("${BAD-NAME}");
        }),
        ("unknown snapshot field", |v| {
            v["unrecognized"] = json!(true)
        }),
    ];
    for (label, mutate) in cases {
        let mut tampered = value.clone();
        mutate(&mut tampered);
        assert!(
            serde_json::from_value::<Snapshot>(tampered).is_err(),
            "{label}"
        );
    }
    assert!(
        Snapshot::load(&home, &user, &project)
            .unwrap()
            .skills
            .is_empty()
    );
}
