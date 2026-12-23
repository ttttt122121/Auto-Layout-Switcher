//! Проверка кодов завершения `als-probe` (работает на любой ОС до Windows-команд).

use std::process::Command;

fn probe(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_als-probe"))
        .args(args)
        .output()
        .expect("не удалось запустить als-probe")
}

#[test]
fn help_aliases_exit_successfully() {
    for alias in ["help", "--help", "-h"] {
        let output = probe(&[alias]);
        assert_eq!(output.status.code(), Some(0), "{alias}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("focus-safety"), "{alias}");
        assert!(stdout.contains("hook"), "{alias}");
    }
}

#[test]
fn argument_errors_exit_with_code_2() {
    let cases: &[&[&str]] = &[
        &[],
        &["nope"],
        &["layouts", "extra"],
        &["hook", "--duration", "0"],
        &["hook", "--duration=301"],
        &["focus-safety", "--delay", "3601"],
        &["translate", "--scan-code", "0xE010"],
    ];

    for args in cases {
        let output = probe(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("Ошибка:"), "{args:?}: {stderr}");
        assert!(stderr.contains("als-probe:"), "{args:?}: {stderr}");
    }
}
