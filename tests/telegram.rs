use std::{fs, os::unix::fs::PermissionsExt, process::Command};

#[test]
fn transport_contract() {
    let tmp = tempfile::tempdir().unwrap();
    let curl = tmp.path().join("curl");
    fs::write(&curl, r#"#!/bin/sh
test -z "$POD2NOTION_TELEGRAM_TOKEN" || exit 1
case "$*" in *dummy*) exit 1;; esac
/bin/cat >> requests
if [ -f reject ]; then echo '{"ok":false,"error_code":401,"description":"dummy"}'; else echo '{"ok":true,"result":{"id":42}}'; fi
printf 200
"#).unwrap();
    fs::set_permissions(curl, fs::Permissions::from_mode(0o700)).unwrap();
    let config = tmp.path().join("config.toml");
    let run = |body: &str| {
        fs::write(&config, body).unwrap();
        Command::new(env!("CARGO_BIN_EXE_pod2notion"))
            .current_dir(tmp.path())
            .env_clear()
            .env("HOME", tmp.path())
            .env("PATH", tmp.path())
            .env("POD2NOTION_TELEGRAM_TOKEN", "42:dummy")
            .args(["--config", "config.toml", "telegram", "check"])
            .output()
            .unwrap()
    };
    let cloud = cfg!(feature = "telegram-bot");
    let local = cfg!(feature = "telegram-tdlib");
    let default = run("");
    assert_eq!(default.status.success(), cloud);
    if !(cloud || local) {
        assert!(String::from_utf8_lossy(&default.stderr).contains("unrecognized subcommand"));
        return;
    }
    if cloud || local {
        use std::os::unix::ffi::OsStringExt;
        fs::write(
            &config,
            if cloud {
                ""
            } else {
                "[telegram]\nmode='local'\nendpoint='http://127.0.0.1:8081'"
            },
        )
        .unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_pod2notion"))
            .current_dir(tmp.path())
            .env_clear()
            .env("HOME", tmp.path())
            .env("PATH", tmp.path())
            .env(
                "POD2NOTION_TELEGRAM_TOKEN",
                std::ffi::OsString::from_vec(b"42:private_marker\xff".to_vec()),
            )
            .args(["--config", "config.toml", "telegram", "check"])
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(!String::from_utf8_lossy(&output.stderr).contains("private_marker"));
    }
    if cloud {
        assert!(String::from_utf8_lossy(&default.stdout).contains("50000000"));
        assert_eq!(
            fs::read_to_string(tmp.path().join("requests")).unwrap(),
            "url = \"https://api.telegram.org/bot42:dummy/getMe\"\n"
        );
    }
    if local {
        let out = run("[telegram]\nmode='local'\nendpoint='http://127.0.0.1:8081'");
        assert!(out.status.success());
        assert!(String::from_utf8_lossy(&out.stdout).contains("2000000000"));
    }
    for (mode, ok) in [("cloud", cloud), ("local", local)] {
        let endpoint = if mode == "local" {
            "endpoint='http://127.0.0.1:8081'"
        } else {
            ""
        };
        let cfg = format!("[telegram]\nmode='{mode}'\n{endpoint}\nmax_upload_bytes=1234");
        let out = run(&cfg);
        assert_eq!(out.status.success(), ok);
        if ok {
            assert!(String::from_utf8_lossy(&out.stdout).contains("1234"));
            let path = tmp.path().join("requests");
            let before = fs::read_to_string(&path).unwrap();
            let origin = if mode == "cloud" {
                "https://api.telegram.org"
            } else {
                "http://127.0.0.1:8081"
            };
            assert!(before.ends_with(&format!("url = \"{origin}/bot42:dummy/getMe\"\n")));
            fs::write(tmp.path().join("reject"), "").unwrap();
            let err = run(&cfg);
            assert!(!err.status.success());
            assert!(!String::from_utf8_lossy(&err.stderr).contains("dummy"));
            assert_eq!(
                fs::read_to_string(path).unwrap().lines().count(),
                before.lines().count() + 1
            );
            fs::remove_file(tmp.path().join("reject")).unwrap();
        } else {
            assert!(String::from_utf8_lossy(&out.stderr).contains("requires telegram-"));
        }
    }
    assert!(
        !run("[telegram]\nmode='local'\nendpoint='http://example.com'")
            .status
            .success()
    );
    assert!(
        !run("[telegram]\nmax_upload_bytes=2000000001")
            .status
            .success()
    );
}

#[cfg(any(feature = "telegram-bot", feature = "telegram-tdlib"))]
#[test]
fn real_delivery_media() {
    assert!(
        Command::new("python3")
            .args([
                "tests/telegram_media.py",
                env!("CARGO_BIN_EXE_pod2notion"),
                if cfg!(feature = "telegram-bot") {
                    "cloud"
                } else {
                    "local"
                }
            ])
            .status()
            .unwrap()
            .success()
    );
}

#[cfg(any(feature = "telegram-bot", feature = "telegram-tdlib"))]
#[test]
fn private_delivery_workflow() {
    assert!(
        Command::new("python3")
            .args([
                "tests/telegram_workflow.py",
                env!("CARGO_BIN_EXE_pod2notion"),
                if cfg!(feature = "telegram-tdlib") {
                    "local"
                } else {
                    "cloud"
                }
            ])
            .status()
            .unwrap()
            .success()
    );
}
