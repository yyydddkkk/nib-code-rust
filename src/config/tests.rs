use super::*;
use crate::auth::{Source, Store};

#[test]
fn provider_model_catalogs_and_explicit_effort() {
    let env = Env::new();
    let store = Store::default();
    let lookup = Lookup {
        env: &env,
        nib: &store,
        codex: &store,
    };
    let file = FileConfig::parse("").unwrap();
    let cfg = file.resolve(&env, &lookup, None).unwrap();
    assert_eq!(cfg.provider, "codex");
    assert_eq!(cfg.context_window, 500000);
    for id in ["codex", "openai"] {
        let def = catalog::definition(id).unwrap();
        assert_eq!(def.default_model, "gpt-6.2-sol");
        for model in ["gpt-6.2-sol", "gpt-6.2-astra"] {
            let info = def.models.iter().find(|m| m.id == model).unwrap();
            assert!(!info.can_disable_reasoning);
            assert_eq!(info.max_output, 128000);
            let selected = Env::from([
                ("NIB_PROVIDER".into(), id.into()),
                ("NIB_MODEL".into(), model.into()),
            ]);
            let cfg = file.resolve(&selected, &lookup, Some(Effort::Off)).unwrap();
            assert!(cfg.vision);
            assert!(!cfg.can_disable_reasoning);
            assert_eq!(cfg.reasoning.thinking, Some(false));
            assert_eq!(cfg.reasoning.effort, None);
            let cfg = file
                .resolve(&selected, &lookup, Some(Effort::High))
                .unwrap();
            assert_eq!(cfg.reasoning.effort, Some(Effort::High));
        }
    }
    let codex = catalog::definition("codex").unwrap();
    assert_eq!(
        codex
            .models
            .iter()
            .map(|m| (m.id, m.context_window, m.can_disable_reasoning))
            .collect::<Vec<_>>(),
        [
            ("gpt-6.2-sol", 500000, false),
            ("gpt-6.2-astra", 272000, false),
            ("gpt-6.1-terra", 500000, true),
            ("gpt-6.1-sol", 500000, false),
            ("gpt-6-astra", 272000, false),
            ("gpt-6-sol", 272000, true),
            ("gpt-6-luna", 272000, true),
            ("gpt-5.6-luna", 272000, true),
            ("gpt-5.6-sol", 272000, true),
            ("gpt-5.6-terra", 272000, true)
        ]
    );
    for effort in [
        Effort::Default,
        Effort::Off,
        Effort::None,
        Effort::Minimal,
        Effort::Low,
        Effort::Medium,
        Effort::High,
        Effort::Xhigh,
        Effort::Max,
    ] {
        let file = FileConfig::parse(&format!("effort = \"{}\"", effort.as_str())).unwrap();
        let cfg = file.resolve(&env, &lookup, None).unwrap();
        let mut expected = Reasoning::default();
        expected.set(effort);
        assert_eq!(cfg.reasoning.thinking, expected.thinking);
        assert_eq!(cfg.reasoning.effort, expected.effort);
    }
}

#[test]
fn limits_and_provider_options_use_file_environment_and_strict_bounds() {
    for (name, min, max) in [
        ("llm_concurrency", 1, 64),
        ("llm_calls_per_run", 1, 10000),
        ("llm_input_kib", 1, 65536),
        ("agent_concurrency", 1, 64),
        ("max_steps", 1, 100000),
        ("stream_idle_timeout_s", 1, 3600),
        ("stream_content_timeout_s", 1, 3600),
        ("request_timeout_s", 1, 3600),
        ("run_background_after_ms", 1, 3600000),
        ("run_output_bytes", 16384, 16777216),
    ] {
        for value in [min, max] {
            assert!(FileConfig::parse(&format!("[limits]\n{name} = {value}")).is_ok());
        }
        for value in [
            "0".to_owned(),
            "-1".into(),
            "true".into(),
            "\"1\"".into(),
            "1.5".into(),
            (max + 1).to_string(),
        ] {
            let error = FileConfig::parse(&format!("[limits]\n{name} = {value}"))
                .err()
                .unwrap();
            assert!(
                error.to_string().starts_with("config.toml:2:"),
                "{name}={value}: {error}"
            );
        }
    }
    let store = Store::default();
    let env = Env::from([
        ("HOME".into(), "/home/fixture".into()),
        ("NIB_CODEX_TRANSPORT".into(), "websocket".into()),
        ("NIB_CODEX_RUN_TOOL".into(), "custom".into()),
        ("NIB_REASONING_SUMMARY".into(), "off".into()),
        ("NIB_RUN_OUTPUT_BYTES".into(), "65536".into()),
        ("NIB_SANDBOX".into(), "workspace".into()),
    ]);
    let file=FileConfig::parse("[codex]\ntransport = \"sse\"\nrun_tool = \"function\"\nreasoning_summary = \"auto\"\nfast = true\n[limits]\nrun_output_bytes = 16384\n[sandbox]\nmode = \"off\"\nwritable = [\"~/extra\"]").unwrap();
    let cfg = file
        .resolve(
            &env,
            &Lookup {
                env: &env,
                nib: &store,
                codex: &store,
            },
            None,
        )
        .unwrap();
    assert!(matches!(cfg.codex_transport, CodexTransport::Websocket));
    assert!(matches!(cfg.codex_run_tool, RunTool::Custom));
    assert!(matches!(cfg.reasoning_summary, Summary::Off));
    assert!(cfg.codex_fast);
    assert_eq!(cfg.limits.run_output_bytes, 65536);
    assert!(matches!(cfg.sandbox.mode, SandboxMode::Workspace));
    if cfg!(not(windows)) {
        assert_eq!(cfg.sandbox.writable, ["/home/fixture/extra"]);
    }
    for (key, value) in [
        ("NIB_CODEX_TRANSPORT", "invalid"),
        ("NIB_CODEX_RUN_TOOL", "invalid"),
        ("NIB_REASONING_SUMMARY", "invalid"),
        ("NIB_SANDBOX", "maybe"),
        ("NIB_RUN_OUTPUT_BYTES", "16383"),
        ("NIB_CONTEXT_WINDOW", "0"),
    ] {
        let mut bad = env.clone();
        bad.insert(key.into(), value.into());
        assert!(
            file.resolve(
                &bad,
                &Lookup {
                    env: &bad,
                    nib: &store,
                    codex: &store
                },
                None
            )
            .is_err()
        );
    }
}

#[test]
fn startup_model_entries_and_resume_isolate_provider_overrides() {
    let file = FileConfig::parse(
        r#"
provider = "deepseek"
effort = "high"
[deepseek]
base_url = "https://deepseek.test"
[providers.z-first]
protocol = "chat_completions"
base_url = "http://127.0.0.1:1"
model = "local-first"
context_window = 32768
[providers.a-second]
protocol = "responses"
base_url = "http://127.0.0.1:2"
model = "local-second"
context_window = 32768
"#,
    )
    .unwrap();
    let empty = Store::default();
    let env = Env::from([("OPENAI_API_KEY".into(), "fake-openai".into())]);
    let lookup = Lookup {
        env: &env,
        nib: &empty,
        codex: &empty,
    };
    let cfg = file.startup(&env, &lookup, None).unwrap();
    assert_eq!(cfg.provider, "openai");
    assert_eq!(
        cfg.credential.source,
        Source::Environment("OPENAI_API_KEY".into())
    );
    let entries = file.model_entries(&lookup, &cfg);
    assert_eq!(entries[0], ("openai".into(), "gpt-6.2-sol".into()));
    assert!(entries.contains(&("openai".into(), "gpt-6.1-terra".into())));
    assert!(entries.contains(&("deepseek".into(), "deepseek-flash".into())));
    assert!(entries.contains(&("z-first".into(), "local-first".into())));
    assert!(
        !entries
            .iter()
            .any(|(id, _)| id == "codex" || id == "chat_completions" || id == "anthropic")
    );
    let no_keys = Env::new();
    let cfg = file
        .startup(
            &no_keys,
            &Lookup {
                env: &no_keys,
                nib: &empty,
                codex: &empty,
            },
            None,
        )
        .unwrap();
    assert_eq!(cfg.provider, "z-first"); // custom file order, not alphabetical
    let env = Env::from([
        ("NIB_PROVIDER".into(), "openai".into()),
        ("NIB_MODEL".into(), "other".into()),
        ("NIB_CONTEXT_WINDOW".into(), "12345".into()),
        ("NIB_BASE_URL".into(), "https://openai.test".into()),
    ]);
    let cfg = file.resolve(&env, &lookup, None).unwrap();
    let restored = file
        .resume(
            &env,
            &lookup,
            &cfg,
            "deepseek",
            Some("deepseek-v4-pro"),
            None,
        )
        .unwrap();
    assert_eq!(restored.provider, "deepseek");
    assert_eq!(restored.base_url, "https://deepseek.test");
    assert_eq!(restored.context_window, 1000000);
    assert_eq!(restored.model, "deepseek-v4-pro");
    assert_eq!(restored.reasoning.effort, Some(Effort::High));
    assert!(
        file.resume(&env, &lookup, &cfg, "unknown", None, None)
            .is_err()
    );
}

#[test]
fn custom_services_with_same_model_keep_distinct_identity_and_keyless_selection() {
    let file = FileConfig::parse(
        r#"[providers.one]
protocol="responses"
base_url="http://127.0.0.1:1"
model="local-model"
context_window=128000
[providers.two]
protocol="responses"
base_url="http://127.0.0.1:2"
model="local-model"
context_window=128000
"#,
    )
    .unwrap();
    let store = Store::default();
    let env = Env::new();
    let lookup = Lookup {
        env: &env,
        nib: &store,
        codex: &store,
    };
    let one = file.startup(&env, &lookup, None).unwrap();
    assert_eq!(one.provider, "one");
    assert_eq!(one.credential.source, Source::NoKey);
    let env = Env::from([("NIB_PROVIDER".into(), "two".into())]);
    let lookup = Lookup {
        env: &env,
        nib: &store,
        codex: &store,
    };
    let two = file.startup(&env, &lookup, None).unwrap();
    assert_eq!(two.model, one.model);
    assert!(!two.same_service(&one));
    assert!(!two.same_model(&one));
    let restored = file
        .resume(&env, &lookup, &two, "one", Some("local-model"), None)
        .unwrap();
    assert_eq!(restored.base_url, "http://127.0.0.1:1");
    assert_eq!(restored.credential.source, Source::NoKey);
}

#[test]
fn save_model_preserves_comments_and_resets_effort_atomically() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("config.toml");
    let original = "# keep\nprovider = \"deepseek\"\neffort = \"high\" # keep effort comment\n[openai]\nbase_url = \"http://127.0.0.1:3\"\n[deepseek]\nbase_url = \"http://127.0.0.1:4\"\n";
    fs::write(&path, original).unwrap();
    save_model(home.path(), "openai", "gpt-6.1-terra", None).unwrap();
    let text = fs::read_to_string(&path).unwrap();
    assert!(
        text.starts_with("# keep\nprovider = \"openai\"\n# keep effort comment\n"),
        "{text}"
    );
    assert!(text.contains("model = \"gpt-6.1-terra\""));
    assert!(!text.contains("effort ="));
    assert!(text.contains("[deepseek]\nbase_url = \"http://127.0.0.1:4\""));
    save_effort(home.path(), Effort::High).unwrap();
    let before = fs::read_to_string(&path).unwrap();
    save_model(home.path(), "openai", "gpt-6.1-terra", None).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), before);
    save_model(home.path(), "openai", "gpt-6.1-sol", Some(Effort::High)).unwrap();
    assert_eq!(
        FileConfig::load(home.path()).unwrap().effort,
        Some(Effort::High)
    );
    save_effort(home.path(), Effort::Default).unwrap();
    assert_eq!(FileConfig::load(home.path()).unwrap().effort, None);
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 1);
}

#[test]
fn endpoint_write_is_validated_and_preserves_config_on_error() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("config.toml");
    let s = Settings {
        protocol: Some(Protocol::ChatCompletions),
        base_url: Some("http://127.0.0.1:4/".into()),
        model: Some("m-one".into()),
        context_window: Some(32768),
        ..Settings::default()
    };
    assert!(add_endpoint(home.path(), "openai", &s).is_err());
    assert!(!path.exists());
    fs::write(&path, "# keep\nprovider = \"openai\"\neffort = \"high\"\n").unwrap();
    add_endpoint(home.path(), "local1", &s).unwrap();
    let text = fs::read_to_string(&path).unwrap();
    assert!(
        text.starts_with("# keep\nprovider = \"openai\"\neffort = \"high\"\n"),
        "{text}"
    );
    assert!(text.contains("[providers.local1]"));
    assert!(text.contains("base_url = \"http://127.0.0.1:4\""));
    assert!(text.contains("context_window = 32768"));
    assert!(add_endpoint(home.path(), "local1", &s).is_err());
    assert!(add_endpoint(home.path(), "local2", &Settings::default()).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), text);
    fs::write(&path, "effort = bad input # fake-secret").unwrap();
    let err = save_effort(home.path(), Effort::High).unwrap_err();
    assert!(!format!("{err:#}").contains("fake-secret"));
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "effort = bad input # fake-secret"
    );
}

#[test]
fn codex_fast_writeback_is_scoped_and_preserves_crlf() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("config.toml");
    let original =
        "# header\r\n[codex] # keep\r\nmodel = \"gpt-6.1-terra\"\r\n[limits]\r\nmax_steps = 7\r\n";
    fs::write(&path, original).unwrap();
    save_codex_fast(home.path(), true).unwrap();
    let expected = original.replace("model =", "fast = true\r\nmodel =");
    assert_eq!(fs::read_to_string(&path).unwrap(), expected);
    save_codex_fast(home.path(), true).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), expected);
    save_codex_fast(home.path(), false).unwrap();
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        expected.replace("fast = true", "fast = false")
    );
    fs::remove_file(&path).unwrap();
    save_codex_fast(home.path(), true).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "[codex]\nfast = true\n");
}

#[cfg(unix)]
#[test]
fn effort_write_preserves_symlink_and_mode() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let home = tempfile::tempdir().unwrap();
    let target = home.path().join("settings.toml");
    let path = home.path().join("config.toml");
    fs::write(&target, "effort = \"low\"\n").unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();
    symlink("settings.toml", &path).unwrap();
    save_effort(home.path(), Effort::High).unwrap();
    assert!(fs::symlink_metadata(&path).unwrap().is_symlink());
    assert_eq!(
        fs::metadata(&target).unwrap().permissions().mode() & 0o777,
        0o640
    );
    assert_eq!(fs::read_to_string(&target).unwrap(), "effort = \"high\"\n");
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 2);
}

#[test]
fn invalid_configs_fail_before_overrides_and_home_is_explicit() {
    for text in [
        "provider = \"unknown\"",
        "effort = \"huge\"",
        "[limits]\nrun_output_bytes = 16383",
        "[limits]\nmax_steps = 100001",
        "[codex]\ncontext_window = 0",
        "[providers.local]\nprotocol = \"chat_completions\"",
        "[providers.openai]\nmodel = \"m\"",
        "[deepseek]\napi_key = \"fake-secret\"",
        "[chat_completions]\nmodel = \"first\"\nmodel = \"second\"",
        "[sandbox]\nwritable = [\"relative\"]",
    ] {
        assert!(FileConfig::parse(text).is_err(), "{text}");
    }
    let mut env = Env::from([
        ("HOME".into(), "/fictional".into()),
        ("XDG_CONFIG_HOME".into(), "/unused".into()),
    ]);
    if cfg!(not(windows)) {
        assert_eq!(home(&env).unwrap(), Path::new("/fictional/.nib"));
    }
    env.insert("NIB_HOME".into(), "/another".into());
    assert_eq!(home(&env).unwrap(), Path::new("/another"));
    assert!(!record_tools(&env));
    for value in ["on", "", "1", "0", "true", "false", "OFF", "legacy", "off"] {
        env.insert("NIB_RECORD".into(), value.into());
        assert_eq!(record_tools(&env), value != "off");
    }
}

#[test]
fn configuration_diagnostics_keep_source_lines_without_echoing_values() {
    for (source, line, message) in [
        ("# comment\n[unknown]\n", 2, "unknown section"),
        ("\nunknown = true\n", 2, "unknown top-level key"),
        ("[codex]\neffort = \"high\"\n", 2, "unknown provider key"),
        ("provider = false", 1, "must be a string"),
        ("effort = 42", 1, "must be a string"),
        ("[codex]\nmodel = true", 2, "must be a string"),
        ("[codex]\nbase_url = 1", 2, "must be a string"),
        (
            "[codex]\ncontext_window = \"500000\"",
            2,
            "must be an integer",
        ),
        ("[codex]\ncontext_window = false", 2, "must be an integer"),
        ("[codex]\ncontext_window = 0", 2, "positive integer"),
        ("[codex]\ncontext_window = -1", 2, "positive integer"),
        (
            "[codex]\ncontext_window = 18446744073709551616",
            2,
            "Invalid TOML",
        ),
        ("[codex]\ncontext_window = 1.5", 2, "must be an integer"),
        ("[codex]\ncontext_window = 01", 2, "Invalid TOML"),
        ("[codex]\ncontext_window = 1__0", 2, "Invalid TOML"),
        ("effort = \"invalid\"", 1, "invalid effort"),
        ("provider = \"invalid\"", 1, "provider must be"),
        ("effort \"high\"", 1, "Invalid TOML"),
        ("[codex", 1, "Invalid TOML"),
        ("[codex] trailing", 1, "Invalid TOML"),
        ("effort = \"high", 1, "Invalid TOML"),
        ("effort = \"high\" extra", 1, "Invalid TOML"),
        ("effort = \"hi\\q\"", 1, "Invalid TOML"),
        ("effort = \"high\"\neffort = \"low\"", 2, "Invalid TOML"),
        ("[codex]\n[codex]", 2, "Invalid TOML"),
        ("\napi_key = \"synthetic-secret\"", 2, "use NIB_API_KEY"),
        (
            "[codex]\naccess_token = \"synthetic-secret\"",
            2,
            "use NIB_API_KEY",
        ),
        (
            "[chat_completions]\napi-key = \"synthetic-secret\"",
            2,
            "use NIB_API_KEY",
        ),
        ("[credentials]", 1, "use NIB_API_KEY"),
        ("effort = \"high\"\r", 1, "Invalid TOML"),
    ] {
        let error = FileConfig::parse(source)
            .err()
            .expect("invalid fixture")
            .to_string();
        assert!(
            error.starts_with(&format!("config.toml:{line}:")),
            "{source:?}: {error}"
        );
        assert!(error.contains(message), "{source:?}: {error}");
        assert!(!error.contains("synthetic-secret"));
    }
}

#[test]
fn mcp_switches_preserve_definition_bytes_and_other_config_edits() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("config.toml");
    let original = concat!(
        "effort = \"high\" # preference\r\n",
        "[ mcp ] # switches\r\n\tx\t= false  # keep\r\n# retained\r\n",
        "[mcp.x] # definition\r\ncommand = \"fixture\" # keep\r\n",
        "args = [\"#literal\", \"[MCP]\"]\r\nenv = [\"FIXTURE_TOKEN\"]\r\n",
    );
    fs::write(&path, original).unwrap();
    save_mcp(home.path(), "x", true).unwrap();
    let enabled = original.replace("false", "true");
    assert_eq!(fs::read_to_string(&path).unwrap(), enabled);
    save_mcp(home.path(), "new", false).unwrap();
    let inserted = enabled.replace("[mcp.x]", "new = false\r\n[mcp.x]");
    assert_eq!(fs::read_to_string(&path).unwrap(), inserted);
    save_effort(home.path(), Effort::Low).unwrap();
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        inserted.replace("high", "low")
    );
    let parsed = FileConfig::load(home.path()).unwrap();
    assert!(!parsed.mcp["new"]);
    assert!(parsed.mcp_servers[0].enabled);
    assert_eq!(parsed.mcp_servers[0].args, ["#literal", "[MCP]"]);
}

#[test]
fn mcp_append_after_definition_ignores_multiline_string_headers() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("config.toml");
    let input = "open = \"\"\"\n[mcp]\nx = false\n[plugins]\nfake = true\n\"\"\"\n[mcp.x]\ncommand = \"fixture\"";
    fs::write(&path, input).unwrap();
    assert!(!FileConfig::load(home.path()).unwrap().mcp_servers[0].enabled);
    save_mcp(home.path(), "x", true).unwrap();
    let expected = format!("{input}\n[mcp]\nx = true\n");
    assert_eq!(fs::read_to_string(&path).unwrap(), expected);
    let parsed = FileConfig::load(home.path()).unwrap();
    assert!(parsed.mcp_servers[0].enabled);
    assert!(parsed.plugins.is_empty());
    assert!(parsed.open.unwrap().starts_with("[mcp]"));
    assert!(save_mcp(home.path(), "bad.name", false).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), expected);
}

#[test]
fn mcp_invalid_config_is_never_rewritten_or_echoed() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("config.toml");
    for invalid in [
        "[mcp]\nx = true\nx = false",
        "[mcp]\n\"x\" = true",
        "[mcp]\nx = { command = \"fixture\" }",
        "[mcp.\"x\"]\ncommand = \"fixture\"",
        "[MCP]\nx = true",
        "[mcp.x]\ncommand = 'fixture'",
        "[mcp.x]\ncommand = \"fixture\"\nargs = [\n\"stdio\"\n]",
        "[mcp.x]\ncommand = \"fixture\"\nargs = [\"\\t\"]",
        "[mcp]\nx = true\n[mcp.x]\ncommand = \"fixture\"\nunknown = \"sensitive\"",
        "[mcp]\nx = false\n[mcp.x]\nurl = \"https://user:sensitive@example.invalid\"",
        "[mcp]\nx = true\n[mcp.x]\ncommand = \"fixture\"\n[limits]\nmax_steps = 0",
    ] {
        fs::write(&path, invalid).unwrap();
        let err = save_mcp(home.path(), "x", true).unwrap_err();
        assert!(!err.to_string().contains("sensitive"));
        assert!(save_codex_fast(home.path(), true).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), invalid);
    }
}
