//! `als-probe`: временная диагностическая программа (этапы 0–2).
//!
//! Проверяет Windows API, связанные с раскладками клавиатуры, и (команда
//! `hook`) работу `WH_KEYBOARD_LL`, который лишь считает события по типу.
//! Команда `focus-safety` определяет по классу и стилю окна, является ли
//! элемент с фокусом защищённым полем пароля. Не читает коды клавиш и текст,
//! не блокирует и не отправляет ввод, не меняет раскладку и не сохраняет текст.

#![forbid(unsafe_code)]
#![cfg_attr(not(windows), allow(dead_code))]

mod cli;
#[cfg(windows)]
mod commands;

use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();

    match cli::parse(&args) {
        Ok(command) => run(command),
        Err(message) => {
            eprintln!("Ошибка: {message}\n\n{}", cli::USAGE);
            ExitCode::from(2)
        }
    }
}

#[cfg(windows)]
fn run(command: cli::Command) -> ExitCode {
    match commands::execute(command) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("Ошибка: {message}");
            ExitCode::from(1)
        }
    }
}

#[cfg(not(windows))]
fn run(command: cli::Command) -> ExitCode {
    match command {
        cli::Command::Help => {
            println!("{}", cli::USAGE);
            ExitCode::SUCCESS
        }
        _ => {
            eprintln!("als-probe работает только в Windows 10/11.");
            ExitCode::from(1)
        }
    }
}
