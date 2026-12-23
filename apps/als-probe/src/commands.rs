//! Выполнение диагностических команд (только Windows).

use std::io::Write;
use std::thread;
use std::time::Duration;

use als_core::focus::FocusSafety;
use als_core::hkl::{format_hkl, format_word, high_word, langid};
use als_core::key::build_key_state;
use als_core::translate::{format_units, format_units_hex, TranslateOutcome};
use als_win::focus::focus_safety as read_focus_safety;
use als_win::hook::run_keyboard_hook_diagnostic;
use als_win::{
    foreground_info, installed_layouts, translate_scan_code, InstalledLayout, KeyTranslation,
};

use crate::cli::{Command, TranslateArgs, USAGE};

pub fn execute(command: Command) -> Result<(), String> {
    match command {
        Command::Help => {
            println!("{USAGE}");
            Ok(())
        }
        Command::Layouts => layouts(),
        Command::Foreground { delay_secs } => foreground(delay_secs),
        Command::Translate(args) => translate(&args),
        Command::Hook { duration_secs } => hook(duration_secs),
        Command::FocusSafety { delay_secs } => focus_safety(delay_secs),
    }
}

fn describe_layout(layout: &InstalledLayout) -> String {
    let raw = layout.raw();
    format!(
        "#{} hkl={} langid={} high_word={}",
        layout.index(),
        format_hkl(raw),
        format_word(langid(raw)),
        format_word(high_word(raw)),
    )
}

fn layouts() -> Result<(), String> {
    let layouts = installed_layouts().map_err(|e| e.to_string())?;
    println!("Установлено входных раскладок: {}", layouts.len());
    for layout in &layouts {
        println!("{}", describe_layout(layout));
    }
    Ok(())
}

fn foreground(delay_secs: u64) -> Result<(), String> {
    if delay_secs > 0 {
        println!("Через {delay_secs} с будет считано foreground-окно; переключитесь на нужное.");
        let _ = std::io::stdout().flush();
        thread::sleep(Duration::from_secs(delay_secs));
    }

    let Some(info) = foreground_info().map_err(|e| e.to_string())? else {
        println!("Foreground-окна нет.");
        return Ok(());
    };

    println!("foreground_hwnd=0x{:X}", info.hwnd);
    println!("foreground_thread_id={}", info.thread_id);
    println!("foreground_process_id={}", info.process_id);
    println!(
        "foreground_thread_hkl={}",
        format_hkl(info.foreground_thread_hkl)
    );

    if let Some(error) = &info.gui_thread_info_error {
        println!("focus: недоступен ({error})");
        return Ok(());
    }

    match info.focus_hwnd {
        Some(focus_hwnd) => {
            println!("focus_hwnd=0x{focus_hwnd:X}");
            if let Some(thread_id) = info.focus_thread_id {
                println!("focus_thread_id={thread_id}");
            }
            if let Some(process_id) = info.focus_process_id {
                println!("focus_process_id={process_id}");
            }
            match info.focus_thread_hkl {
                Some(hkl) => println!(
                    "focus_thread_hkl={} langid={}",
                    format_hkl(hkl),
                    format_word(langid(hkl))
                ),
                None => println!("focus_thread_hkl: не определён"),
            }
        }
        None => println!("focus: у потока foreground-окна нет элемента с фокусом"),
    }
    Ok(())
}

fn hook(duration_secs: u64) -> Result<(), String> {
    println!("WH_KEYBOARD_LL будет установлен на {duration_secs} с.");
    println!("Нажимайте клавиши в любых окнах. Считается только количество событий по типам;");
    println!("клавиши, символы и scan codes не читаются и не сохраняются.");
    let _ = std::io::stdout().flush();

    let counts = run_keyboard_hook_diagnostic(Duration::from_secs(duration_secs))
        .map_err(|e| e.to_string())?;

    println!("Hook снят.");
    println!("key_down={}", counts.key_down);
    println!("key_up={}", counts.key_up);
    println!("sys_key_down={}", counts.sys_key_down);
    println!("sys_key_up={}", counts.sys_key_up);
    println!("total={}", counts.total());
    Ok(())
}

fn focus_safety(delay_secs: u64) -> Result<(), String> {
    if delay_secs > 0 {
        println!("Через {delay_secs} с будет проверен элемент с фокусом; переключитесь на нужное.");
        let _ = std::io::stdout().flush();
        thread::sleep(Duration::from_secs(delay_secs));
    }

    let report = read_focus_safety();

    println!("state={}", report.safety.as_str());
    match report.focus_hwnd {
        Some(hwnd) => println!("focus_hwnd=0x{hwnd:X}"),
        None => println!("focus_hwnd: недоступен"),
    }
    match &report.class_name {
        Some(class_name) => println!("class_name={class_name}"),
        None => println!("class_name: недоступен"),
    }
    if let Some(style) = report.style {
        println!("window_style=0x{style:08X}");
    }
    if let Some(note) = &report.note {
        println!("details: {note}");
    }

    if report.safety == FocusSafety::Unknown {
        if report.class_name.is_some() && report.note.is_none() {
            println!("Элемент не является стандартным EDIT, его тип неизвестен.");
        }
        println!("Состояние Unknown: любая будущая обработка ввода в этом элементе запрещена.");
    }
    Ok(())
}

fn translate(args: &TranslateArgs) -> Result<(), String> {
    let layouts = installed_layouts().map_err(|e| e.to_string())?;
    let key_state = build_key_state(args.shift, args.caps_lock);

    println!(
        "scan_code=0x{:02X} extended={} shift={} caps_lock={}",
        args.scan_code.value(),
        args.extended,
        args.shift,
        args.caps_lock
    );

    for layout in &layouts {
        let result = translate_scan_code(layout, args.scan_code, args.extended, &key_state);
        let vk = match result.virtual_key {
            Some(vk) => format!("0x{vk:02X}"),
            None => "нет".to_string(),
        };
        let outcome = match &result.translation {
            KeyTranslation::NoVirtualKey => {
                "scan code не сопоставлен виртуальной клавише".to_string()
            }
            KeyTranslation::Translated(TranslateOutcome::NoCharacter) => {
                "символ не получен".to_string()
            }
            KeyTranslation::Translated(TranslateOutcome::DeadKey { units }) => format!(
                "мёртвая клавиша: {} [units: {}]",
                format_units(units),
                format_units_hex(units)
            ),
            KeyTranslation::Translated(TranslateOutcome::Text { units }) => format!(
                "{} [units: {}]",
                format_units(units),
                format_units_hex(units)
            ),
            KeyTranslation::Unexpected(error) => format!("ошибка: {error}"),
        };
        println!("{} vk={} -> {}", describe_layout(layout), vk, outcome);
    }
    Ok(())
}
