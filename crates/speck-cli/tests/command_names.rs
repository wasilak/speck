use std::os::unix::process::CommandExt;
use std::process::Command;

fn run(name: &str, args: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_spk"))
        .arg0(format!("/usr/local/bin/{name}"))
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn run_home(name: &str, args: &[&str], home: &std::path::Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_spk"))
        .arg0(format!("/usr/local/bin/{name}"))
        .args(args)
        .env("SPECK_HOME", home)
        .output()
        .unwrap()
}

#[test]
fn both_names_work_in_help_version_and_completions() {
    for name in ["spk", "speck"] {
        assert_eq!(
            run(name, &["--version"]).trim(),
            format!("{name} {}", env!("CARGO_PKG_VERSION"))
        );
        assert!(run(name, &["--help"]).contains(&format!("Usage: {name} ")));
        assert!(run(name, &["completion", "zsh"]).starts_with(&format!("#compdef {name}\n")));
    }
}

#[test]
fn readme_reporting_examples_work_without_a_vm() {
    let temp = std::env::temp_dir().join(format!("speck-cli-fixture-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&temp);
    std::fs::create_dir_all(&temp).unwrap();
    for name in ["spk", "speck"] {
        let json = run_home(name, &["status", "-o", "json"], &temp);
        assert_eq!(json.status.code(), Some(1), "{json:?}");
        let document: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
        assert_eq!(document["running"], false);

        let yaml = run_home(name, &["config", "-o", "yaml"], &temp);
        assert!(yaml.status.success(), "{yaml:?}");
        assert!(
            String::from_utf8(yaml.stdout)
                .unwrap()
                .contains("valid: true")
        );

        let plain = run_home(name, &["config"], &temp);
        assert!(plain.status.success(), "{plain:?}");
        assert!(String::from_utf8(plain.stdout).unwrap().contains("Config:"));
    }
    std::fs::remove_dir_all(temp).unwrap();
}
