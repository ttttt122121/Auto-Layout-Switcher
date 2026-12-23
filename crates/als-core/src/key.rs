//! Физическая клавиша: scan code и состояние клавиатуры для тестового
//! преобразования.

use std::fmt;

/// Индекс виртуальной клавиши Shift в массиве состояния клавиатуры.
pub const VK_SHIFT: usize = 0x10;
/// Индекс виртуальной клавиши CapsLock.
pub const VK_CAPITAL: usize = 0x14;
/// Индекс виртуальной клавиши левый Shift.
pub const VK_LSHIFT: usize = 0xA0;

/// Бит «клавиша нажата» в элементе массива состояния.
const KEY_DOWN: u8 = 0x80;
/// Бит «переключатель включён» (для CapsLock).
const KEY_TOGGLED: u8 = 0x01;

/// Scan code физической клавиши без префикса: значение от 1 до 0xFF.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanCode(u8);

/// Ошибки разбора scan code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanCodeError {
    Empty,
    NotANumber(String),
    Zero,
    /// Значение с префиксом 0xE0 или 0xE1: префикс задаётся флагом `--extended`.
    PrefixedValue(u32),
    OutOfRange(u32),
}

impl ScanCode {
    /// Создаёт scan code; ноль не является допустимым значением.
    pub fn new(value: u8) -> Option<Self> {
        if value == 0 {
            None
        } else {
            Some(Self(value))
        }
    }

    /// Значение без префикса.
    pub fn value(self) -> u8 {
        self.0
    }

    /// Значение для `MapVirtualKeyEx` с `MAPVK_VSC_TO_VK_EX`.
    ///
    /// Для extended-клавиш старший байт равен 0xE0.
    pub fn mapping_code(self, extended: bool) -> u32 {
        if extended {
            0xE000 | u32::from(self.0)
        } else {
            u32::from(self.0)
        }
    }
}

impl fmt::Display for ScanCodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(f, "scan code не указан"),
            Self::NotANumber(text) => {
                write!(f, "scan code «{text}» не является числом (пример: 0x10 или 16)")
            }
            Self::Zero => write!(f, "scan code не может быть равен нулю"),
            Self::PrefixedValue(value) => write!(
                f,
                "значение 0x{value:X} содержит префикс; укажите scan code без префикса и добавьте --extended"
            ),
            Self::OutOfRange(value) => {
                write!(f, "scan code {value} вне диапазона 1..=255 (0x01..=0xFF)")
            }
        }
    }
}

impl std::error::Error for ScanCodeError {}

/// Разбирает scan code из строки: `0x10`, `0X10` или десятичное число.
pub fn parse_scan_code(text: &str) -> Result<ScanCode, ScanCodeError> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(ScanCodeError::Empty);
    }

    let parsed = match trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        Some(hex) => u32::from_str_radix(hex, 16),
        None => trimmed.parse::<u32>(),
    };
    let value = parsed.map_err(|_| ScanCodeError::NotANumber(trimmed.to_string()))?;

    match u8::try_from(value) {
        Ok(byte) => ScanCode::new(byte).ok_or(ScanCodeError::Zero),
        Err(_) => {
            let prefix = value >> 8;
            if value <= 0xFFFF && (prefix == 0xE0 || prefix == 0xE1) {
                Err(ScanCodeError::PrefixedValue(value))
            } else {
                Err(ScanCodeError::OutOfRange(value))
            }
        }
    }
}

/// Строит массив состояния клавиатуры для `ToUnicodeEx`.
///
/// Заполняются только Shift и CapsLock; остальные клавиши не нажаты.
pub fn build_key_state(shift: bool, caps_lock: bool) -> [u8; 256] {
    let mut state = [0u8; 256];
    if shift {
        state[VK_SHIFT] = KEY_DOWN;
        state[VK_LSHIFT] = KEY_DOWN;
    }
    if caps_lock {
        state[VK_CAPITAL] = KEY_TOGGLED;
    }
    state
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hex_and_decimal() {
        assert_eq!(parse_scan_code("0x10").unwrap().value(), 0x10);
        assert_eq!(parse_scan_code("0X1c").unwrap().value(), 0x1C);
        assert_eq!(parse_scan_code("16").unwrap().value(), 16);
        assert_eq!(parse_scan_code("  0xFF ").unwrap().value(), 0xFF);
    }

    #[test]
    fn rejects_empty_and_garbage() {
        assert_eq!(parse_scan_code(""), Err(ScanCodeError::Empty));
        assert_eq!(parse_scan_code("   "), Err(ScanCodeError::Empty));
        assert!(matches!(
            parse_scan_code("abc"),
            Err(ScanCodeError::NotANumber(_))
        ));
        assert!(matches!(
            parse_scan_code("0x"),
            Err(ScanCodeError::NotANumber(_))
        ));
        assert!(matches!(
            parse_scan_code("-1"),
            Err(ScanCodeError::NotANumber(_))
        ));
    }

    #[test]
    fn rejects_zero_and_out_of_range() {
        assert_eq!(parse_scan_code("0"), Err(ScanCodeError::Zero));
        assert_eq!(parse_scan_code("0x00"), Err(ScanCodeError::Zero));
        assert_eq!(
            parse_scan_code("0x100"),
            Err(ScanCodeError::OutOfRange(0x100))
        );
        assert_eq!(parse_scan_code("256"), Err(ScanCodeError::OutOfRange(256)));
    }

    #[test]
    fn rejects_prefixed_values() {
        assert_eq!(
            parse_scan_code("0xE010"),
            Err(ScanCodeError::PrefixedValue(0xE010))
        );
        assert_eq!(
            parse_scan_code("0xE11D"),
            Err(ScanCodeError::PrefixedValue(0xE11D))
        );
        assert_eq!(
            parse_scan_code("0xE000"),
            Err(ScanCodeError::PrefixedValue(0xE000))
        );
        // Без второго байта 0xE0 — допустимое однобайтовое значение.
        assert_eq!(parse_scan_code("0xE0").unwrap().value(), 0xE0);
    }

    #[test]
    fn formats_error_messages() {
        assert_eq!(ScanCodeError::Empty.to_string(), "scan code не указан");
        assert_eq!(
            ScanCodeError::NotANumber("abc".to_string()).to_string(),
            "scan code «abc» не является числом (пример: 0x10 или 16)"
        );
        assert_eq!(
            ScanCodeError::Zero.to_string(),
            "scan code не может быть равен нулю"
        );
        assert_eq!(
            ScanCodeError::PrefixedValue(0xE010).to_string(),
            "значение 0xE010 содержит префикс; укажите scan code без префикса и добавьте --extended"
        );
        assert_eq!(
            ScanCodeError::OutOfRange(0x100).to_string(),
            "scan code 256 вне диапазона 1..=255 (0x01..=0xFF)"
        );
    }

    #[test]
    fn mapping_code_adds_extended_prefix() {
        let scan = ScanCode::new(0x1D).unwrap();
        assert_eq!(scan.mapping_code(false), 0x1D);
        assert_eq!(scan.mapping_code(true), 0xE01D);
    }

    #[test]
    fn zero_scan_code_is_not_constructible() {
        assert!(ScanCode::new(0).is_none());
        assert!(ScanCode::new(1).is_some());
    }

    #[test]
    fn key_state_is_empty_by_default() {
        assert!(build_key_state(false, false).iter().all(|&b| b == 0));
    }

    #[test]
    fn key_state_sets_shift_and_caps() {
        let state = build_key_state(true, true);
        assert_eq!(state[VK_SHIFT], 0x80);
        assert_eq!(state[VK_LSHIFT], 0x80);
        assert_eq!(state[VK_CAPITAL], 0x01);
        assert_eq!(state.iter().filter(|&&b| b != 0).count(), 3);
    }

    #[test]
    fn key_state_caps_without_shift() {
        let state = build_key_state(false, true);
        assert_eq!(state[VK_SHIFT], 0);
        assert_eq!(state[VK_CAPITAL], 0x01);
    }

    #[test]
    fn key_state_shift_without_caps() {
        let state = build_key_state(true, false);
        assert_eq!(state[VK_SHIFT], 0x80);
        assert_eq!(state[VK_LSHIFT], 0x80);
        assert_eq!(state[VK_CAPITAL], 0);
        assert_eq!(state.iter().filter(|&&b| b != 0).count(), 2);
    }
}
