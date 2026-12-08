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
    add_endpoint(home.path(), "local1", &s).unwrap();
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.starts_with("provider = \"local1\"\n"), "{text}");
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
