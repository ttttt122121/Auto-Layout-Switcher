//! Разбор аргументов командной строки без внешних зависимостей.

use als_core::key::{parse_scan_code, ScanCode};

pub const USAGE: &str = "\
als-probe: диагностика раскладок клавиатуры Windows (этапы 0–2)

Использование:
  als-probe layouts
      Список установленных входных раскладок (HKL, LANGID, номер).
  als-probe foreground [--delay <секунды>]
      Foreground-окно, поток, процесс, элемент с фокусом и HKL.
      --delay ждёт указанное число секунд, чтобы успеть переключиться
      в другое окно (иначе будет считано окно самого терминала).
  als-probe translate --scan-code <код> [--shift] [--caps-lock] [--extended]
      Преобразование одной физической клавиши во всех установленных раскладках.
      --scan-code  scan code: 0x10 или 16 (диапазон 0x01..=0xFF, без префикса)
      --shift      считать Shift нажатым
      --caps-lock  считать CapsLock включённым
      --extended   extended-клавиша (префикс 0xE0)
  als-probe hook [--duration <секунды>]
      Диагностика WH_KEYBOARD_LL: на ограниченное время устанавливает
      низкоуровневый клавиатурный hook, считает события по типам (key down,
      key up, system key down, system key up) и выводит только итоговые
      счётчики. Клавиши, символы и scan codes не читаются, события не
      блокируются и не сохраняются.
      --duration  длительность в секундах, 1..=300 (по умолчанию 10)
  als-probe focus-safety [--delay <секунды>]
      Классифицирует элемент с клавиатурным фокусом по классу и стилю окна:
      Protected (стандартный EDIT с ES_PASSWORD), StandardEdit (стандартный
      EDIT без ES_PASSWORD) или Unknown (тип неизвестен или сведения
      недоступны). Выводит состояние, HWND и имя класса. Для Unknown любая
      будущая обработка ввода запрещена. Текст элемента и заголовок окна
      не читаются.
      --delay  как у foreground: время переключиться в проверяемое окно.
  als-probe help
      Эта справка.

Программа читает сведения о раскладках и окнах; команда hook лишь считает
количество клавиатурных событий; команда focus-safety читает только класс
и стиль окна. SendInput, смена раскладки и чтение текста и содержимого окон
не используются.
";

/// Предельная задержка для `foreground --delay`, секунд.
const MAX_DELAY_SECS: u64 = 3600;

/// Длительность `hook` по умолчанию, секунд.
const DEFAULT_HOOK_SECS: u64 = 10;

/// Предельная длительность `hook --duration`, секунд.
const MAX_HOOK_SECS: u64 = 300;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Help,
    Layouts,
    Foreground { delay_secs: u64 },
    Translate(TranslateArgs),
    Hook { duration_secs: u64 },
    FocusSafety { delay_secs: u64 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranslateArgs {
    pub scan_code: ScanCode,
    pub extended: bool,
    pub shift: bool,
    pub caps_lock: bool,
}

/// Разбирает аргументы (без имени программы).
pub fn parse(args: &[String]) -> Result<Command, String> {
    let Some(name) = args.first() else {
        return Err("не указана команда".to_string());
    };
    let rest = &args[1..];

    match name.as_str() {
        "help" | "--help" | "-h" => Ok(Command::Help),
        "layouts" => {
            reject_extra(rest)?;
            Ok(Command::Layouts)
        }
        "foreground" => parse_foreground(rest),
        "translate" => parse_translate(rest),
        "hook" => parse_hook(rest),
        "focus-safety" => parse_focus_safety(rest),
        other => Err(format!("неизвестная команда: {other}")),
    }
}

fn reject_extra(rest: &[String]) -> Result<(), String> {
    match rest.first() {
        Some(extra) => Err(format!("лишний аргумент: {extra}")),
        None => Ok(()),
    }
}

fn parse_foreground(rest: &[String]) -> Result<Command, String> {
    let mut delay_secs = 0;
    let mut iter = rest.iter();
    while let Some(arg) = iter.next() {
        if arg == "--delay" {
            let value = iter
                .next()
                .ok_or("после --delay нужно указать число секунд")?;
            delay_secs = parse_delay(value)?;
        } else if let Some(value) = arg.strip_prefix("--delay=") {
            delay_secs = parse_delay(value)?;
        } else {
            return Err(format!("неизвестный аргумент: {arg}"));
        }
    }
    Ok(Command::Foreground { delay_secs })
}

fn parse_delay(value: &str) -> Result<u64, String> {
    let seconds: u64 = value
        .trim()
        .parse()
        .map_err(|_| format!("задержка «{value}» не является целым числом секунд"))?;
    if seconds > MAX_DELAY_SECS {
        return Err(format!("задержка не должна превышать {MAX_DELAY_SECS} с"));
    }
    Ok(seconds)
}

fn parse_hook(rest: &[String]) -> Result<Command, String> {
    let mut duration_secs = DEFAULT_HOOK_SECS;
    let mut iter = rest.iter();
    while let Some(arg) = iter.next() {
        if arg == "--duration" {
            let value = iter
                .next()
                .ok_or("после --duration нужно указать число секунд")?;
            duration_secs = parse_hook_duration(value)?;
        } else if let Some(value) = arg.strip_prefix("--duration=") {
            duration_secs = parse_hook_duration(value)?;
        } else {
            return Err(format!("неизвестный аргумент: {arg}"));
        }
    }
    Ok(Command::Hook { duration_secs })
}

fn parse_hook_duration(value: &str) -> Result<u64, String> {
    let seconds: u64 = value
        .trim()
        .parse()
        .map_err(|_| format!("длительность «{value}» не является целым числом секунд"))?;
    if !(1..=MAX_HOOK_SECS).contains(&seconds) {
        return Err(format!(
            "длительность должна быть в диапазоне 1..={MAX_HOOK_SECS} с"
        ));
    }
    Ok(seconds)
}

fn parse_focus_safety(rest: &[String]) -> Result<Command, String> {
    let mut delay_secs = 0;
    let mut iter = rest.iter();
    while let Some(arg) = iter.next() {
        if arg == "--delay" {
            let value = iter
                .next()
                .ok_or("после --delay нужно указать число секунд")?;
            delay_secs = parse_delay(value)?;
        } else if let Some(value) = arg.strip_prefix("--delay=") {
            delay_secs = parse_delay(value)?;
        } else {
            return Err(format!("неизвестный аргумент: {arg}"));
        }
    }
    Ok(Command::FocusSafety { delay_secs })
}

fn parse_translate(rest: &[String]) -> Result<Command, String> {
    let mut scan_code = None;
    let mut extended = false;
    let mut shift = false;
    let mut caps_lock = false;

    let mut iter = rest.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--scan-code" => {
                let value = iter
                    .next()
                    .ok_or("после --scan-code нужно указать значение")?;
                scan_code = Some(parse_scan_code(value).map_err(|e| e.to_string())?);
            }
            "--shift" => shift = true,
            "--caps-lock" => caps_lock = true,
            "--extended" => extended = true,
            other => match other.strip_prefix("--scan-code=") {
                Some(value) => {
                    scan_code = Some(parse_scan_code(value).map_err(|e| e.to_string())?);
                }
                None => return Err(format!("неизвестный аргумент: {other}")),
            },
        }
    }

    let scan_code = scan_code.ok_or("не указан обязательный параметр --scan-code")?;
    Ok(Command::Translate(TranslateArgs {
        scan_code,
        extended,
        shift,
        caps_lock,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parses_simple_commands() {
        assert_eq!(parse(&args(&["layouts"])), Ok(Command::Layouts));
        assert_eq!(parse(&args(&["help"])), Ok(Command::Help));
        assert_eq!(parse(&args(&["--help"])), Ok(Command::Help));
        assert_eq!(parse(&args(&["-h"])), Ok(Command::Help));
    }

    #[test]
    fn rejects_missing_and_unknown_command() {
        assert!(parse(&[]).is_err());
        assert!(parse(&args(&["nope"])).is_err());
        assert!(parse(&args(&["layouts", "x"])).is_err());
    }

    #[test]
    fn parses_foreground_delay() {
        assert_eq!(
            parse(&args(&["foreground"])),
            Ok(Command::Foreground { delay_secs: 0 })
        );
        assert_eq!(
            parse(&args(&["foreground", "--delay", "5"])),
            Ok(Command::Foreground { delay_secs: 5 })
        );
        assert_eq!(
            parse(&args(&["foreground", "--delay=7"])),
            Ok(Command::Foreground { delay_secs: 7 })
        );
        assert_eq!(
            parse(&args(&["foreground", "--delay=3600"])),
            Ok(Command::Foreground { delay_secs: 3600 })
        );
        assert_eq!(
            parse(&args(&["foreground", "--delay=0"])),
            Ok(Command::Foreground { delay_secs: 0 })
        );
        assert!(parse(&args(&["foreground", "--delay"])).is_err());
        assert!(parse(&args(&["foreground", "--delay", "x"])).is_err());
        assert!(parse(&args(&["foreground", "--delay", "99999"])).is_err());
        assert!(parse(&args(&["foreground", "--delay", "3601"])).is_err());
        assert!(parse(&args(&["foreground", "--delay="])).is_err());
        assert!(parse(&args(&["foreground", "--delay", "-1"])).is_err());
        assert!(parse(&args(&["foreground", "--bogus"])).is_err());
    }

    #[test]
    fn parses_hook_duration() {
        assert_eq!(
            parse(&args(&["hook"])),
            Ok(Command::Hook { duration_secs: 10 })
        );
        assert_eq!(
            parse(&args(&["hook", "--duration", "5"])),
            Ok(Command::Hook { duration_secs: 5 })
        );
        assert_eq!(
            parse(&args(&["hook", "--duration=300"])),
            Ok(Command::Hook { duration_secs: 300 })
        );
        assert_eq!(
            parse(&args(&["hook", "--duration", "1"])),
            Ok(Command::Hook { duration_secs: 1 })
        );
        assert!(parse(&args(&["hook", "--duration"])).is_err());
        assert!(parse(&args(&["hook", "--duration", "x"])).is_err());
        assert!(parse(&args(&["hook", "--duration", "0"])).is_err());
        assert!(parse(&args(&["hook", "--duration", "301"])).is_err());
        assert!(parse(&args(&["hook", "--duration=0"])).is_err());
        assert!(parse(&args(&["hook", "--duration=301"])).is_err());
        assert!(parse(&args(&["hook", "--duration="])).is_err());
        assert!(parse(&args(&["hook", "--bogus"])).is_err());
    }

    #[test]
    fn parses_focus_safety() {
        assert_eq!(
            parse(&args(&["focus-safety"])),
            Ok(Command::FocusSafety { delay_secs: 0 })
        );
        assert_eq!(
            parse(&args(&["focus-safety", "--delay", "5"])),
            Ok(Command::FocusSafety { delay_secs: 5 })
        );
        assert_eq!(
            parse(&args(&["focus-safety", "--delay=7"])),
            Ok(Command::FocusSafety { delay_secs: 7 })
        );
        assert_eq!(
            parse(&args(&["focus-safety", "--delay=3600"])),
            Ok(Command::FocusSafety { delay_secs: 3600 })
        );
        assert_eq!(
            parse(&args(&["focus-safety", "--delay=0"])),
            Ok(Command::FocusSafety { delay_secs: 0 })
        );
        assert!(parse(&args(&["focus-safety", "--delay"])).is_err());
        assert!(parse(&args(&["focus-safety", "--delay", "x"])).is_err());
        assert!(parse(&args(&["focus-safety", "--delay", "99999"])).is_err());
        assert!(parse(&args(&["focus-safety", "--delay", "3601"])).is_err());
        assert!(parse(&args(&["focus-safety", "--delay="])).is_err());
        assert!(parse(&args(&["focus-safety", "--delay", "-1"])).is_err());
        assert!(parse(&args(&["focus-safety", "--bogus"])).is_err());
        assert!(parse(&args(&["focus-safety", "extra"])).is_err());
    }

    #[test]
    fn parses_translate_flags() {
        let expected = Command::Translate(TranslateArgs {
            scan_code: ScanCode::new(0x10).unwrap(),
            extended: false,
            shift: true,
            caps_lock: false,
        });
        assert_eq!(
            parse(&args(&["translate", "--scan-code", "0x10", "--shift"])),
            Ok(expected.clone())
        );
        assert_eq!(
            parse(&args(&["translate", "--shift", "--scan-code=16"])),
            Ok(expected)
        );

        let all_flags = Command::Translate(TranslateArgs {
            scan_code: ScanCode::new(0x1D).unwrap(),
            extended: true,
            shift: true,
            caps_lock: true,
        });
        assert_eq!(
            parse(&args(&[
                "translate",
                "--extended",
                "--caps-lock",
                "--shift",
                "--scan-code=0x1D"
            ])),
            Ok(all_flags)
        );
    }

    #[test]
    fn translate_requires_valid_scan_code() {
        assert!(parse(&args(&["translate"])).is_err());
        assert!(parse(&args(&["translate", "--scan-code"])).is_err());
        assert!(parse(&args(&["translate", "--scan-code", "0"])).is_err());
        assert!(parse(&args(&["translate", "--scan-code=0"])).is_err());
        assert!(parse(&args(&["translate", "--scan-code="])).is_err());
        assert!(parse(&args(&["translate", "--scan-code", "0x100"])).is_err());
        assert!(parse(&args(&["translate", "--scan-code", "0xE010"])).is_err());
        assert!(parse(&args(&["translate", "--scan-code", "0x10", "--bogus"])).is_err());
    }
}
