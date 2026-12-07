use std::{
    fs, io,
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

#[test]
fn cli_uses_the_desktop_language_for_help_and_input_errors() -> io::Result<()> {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let profile =
        std::env::temp_dir().join(format!("yadclient-cli-{}-{unique}", std::process::id()));
    let directory = profile.join("YadClient");
    fs::create_dir_all(&directory)?;
    for (language, help, usage) in [
        ("en", "Yandex Disk and Mail.ru Cloud", "Invalid arguments."),
        (
            "ru",
            "Яндекс Диск и Облако Mail.ru",
            "Проверьте аргументы команды.",
        ),
    ] {
        fs::write(
            directory.join("desktop.json"),
            serde_json::to_vec(&serde_json::json!({
                "folder": profile, "resume":false, "language":language
            }))?,
        )?;
        let run = |args: &[&str]| {
            Command::new(env!("CARGO_BIN_EXE_yadclient"))
                .env("LOCALAPPDATA", &profile)
                .env("YADCLIENT_CLIENT_ID", "fixtureclient")
                .args(args)
                .output()
        };
        let output = run(&["--help"])?;
        assert!(output.status.success());
        assert!(String::from_utf8_lossy(&output.stdout).contains(help));
        let output = run(&["unknown"])?;
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains(usage));
        let output = run(&["mail", "status"])?;
        assert!(output.status.success());
        assert!(String::from_utf8_lossy(&output.stdout).contains("O:"));
        let output = run(&["mail", "run", "C:"])?;
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains(usage));
        // Перенаправленный ввод и явный режим токена не должны запускать браузер.
        for args in [&["login"][..], &["login", "--token"]] {
            let output = run(args)?;
            assert!(!output.status.success());
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(stderr.contains(if language == "en" {
                "Enter the OAuth token."
            } else {
                "Введите OAuth-токен."
            }));
        }
    }
    fs::remove_dir_all(profile)
}
