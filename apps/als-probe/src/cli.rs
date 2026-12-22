//! Разбор аргументов командной строки без внешних зависимостей.

use als_core::key::{parse_scan_code, ScanCode};

pub const USAGE: &str = "\
als-probe: диагностика раскладок клавиатуры Windows (этап 0)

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
  als-probe help
      Эта справка.

Программа только читает сведения о раскладках и окнах. Хуки, SendInput,
смена раскладки и чтение содержимого окон не используются.
";

/// Предельная задержка для `foreground --delay`, секунд.
const MAX_DELAY_SECS: u64 = 3600;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Help,
    Layouts,
    Foreground { delay_secs: u64 },
    Translate(TranslateArgs),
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
        assert!(parse(&args(&["foreground", "--delay"])).is_err());
        assert!(parse(&args(&["foreground", "--delay", "x"])).is_err());
        assert!(parse(&args(&["foreground", "--delay", "99999"])).is_err());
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
    }

    #[test]
    fn translate_requires_valid_scan_code() {
        assert!(parse(&args(&["translate"])).is_err());
        assert!(parse(&args(&["translate", "--scan-code"])).is_err());
        assert!(parse(&args(&["translate", "--scan-code", "0"])).is_err());
        assert!(parse(&args(&["translate", "--scan-code", "0x10", "--bogus"])).is_err());
    }
}
