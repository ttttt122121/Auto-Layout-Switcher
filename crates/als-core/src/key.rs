//! Физическая клавиша: scan code и состояние клавиатуры для тестового
//! преобразования, а также абстрактное описание одного нажатия
//! ([`KeyStroke`]) со снимком модификаторов ([`Modifiers`]).

use std::fmt;

/// Индекс виртуальной клавиши Shift в массиве состояния клавиатуры.
pub const VK_SHIFT: usize = 0x10;
/// Индекс виртуальной клавиши CapsLock.
pub const VK_CAPITAL: usize = 0x14;
/// Индекс виртуальной клавиши левый Shift.
pub const VK_LSHIFT: usize = 0xA0;
/// Индекс виртуальной клавиши правый Shift.
pub const VK_RSHIFT: usize = 0xA1;
/// Индекс общей виртуальной клавиши Ctrl.
pub const VK_CONTROL: usize = 0x11;
/// Индекс виртуальной клавиши левый Ctrl.
pub const VK_LCONTROL: usize = 0xA2;
/// Индекс виртуальной клавиши правый Ctrl.
pub const VK_RCONTROL: usize = 0xA3;
/// Индекс общей виртуальной клавиши Alt.
pub const VK_MENU: usize = 0x12;
/// Индекс виртуальной клавиши левый Alt.
pub const VK_LMENU: usize = 0xA4;
/// Индекс виртуальной клавиши правый Alt.
pub const VK_RMENU: usize = 0xA5;
/// Индекс виртуальной клавиши левый Win.
pub const VK_LWIN: usize = 0x5B;
/// Индекс виртуальной клавиши правый Win.
pub const VK_RWIN: usize = 0x5C;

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

/// Строит массив состояния клавиатуры из снимка [`Modifiers`].
///
/// Удерживаемые клавиши получают бит `0x80`, CapsLock — бит переключателя
/// `0x01`. Левая и правая стороны сохраняются раздельно; общие `VK_SHIFT`,
/// `VK_CONTROL` и `VK_MENU` выставляются, если зажата хотя бы одна сторона.
/// Значения передаются как есть: AltGr не определяется, Ctrl и правый Alt не
/// объединяются и не добавляются друг к другу. Остальные элементы равны нулю.
pub fn build_key_state_from_modifiers(modifiers: &Modifiers) -> [u8; 256] {
    let mut state = [0u8; 256];

    let mut hold = |index: usize, pressed: bool| {
        if pressed {
            state[index] = KEY_DOWN;
        }
    };
    hold(VK_LSHIFT, modifiers.left_shift);
    hold(VK_RSHIFT, modifiers.right_shift);
    hold(VK_SHIFT, modifiers.left_shift || modifiers.right_shift);
    hold(VK_LCONTROL, modifiers.left_ctrl);
    hold(VK_RCONTROL, modifiers.right_ctrl);
    hold(VK_CONTROL, modifiers.left_ctrl || modifiers.right_ctrl);
    hold(VK_LMENU, modifiers.left_alt);
    hold(VK_RMENU, modifiers.right_alt);
    hold(VK_MENU, modifiers.left_alt || modifiers.right_alt);
    hold(VK_LWIN, modifiers.left_win);
    hold(VK_RWIN, modifiers.right_win);

    if modifiers.caps_lock {
        state[VK_CAPITAL] = KEY_TOGGLED;
    }
    state
}

/// Снимок модификаторов на момент нажатия клавиши.
///
/// Левая и правая стороны хранятся раздельно, как их сообщила система. Модель
/// ничего не выводит из этих признаков: AltGr не определяется, Ctrl+Alt не
/// объединяются, `caps_lock` — состояние переключателя (включён/выключен), а не
/// удержание клавиши. Решение о смысле комбинаций принимает вызывающий код.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Modifiers {
    pub left_shift: bool,
    pub right_shift: bool,
    pub left_ctrl: bool,
    pub right_ctrl: bool,
    pub left_alt: bool,
    pub right_alt: bool,
    pub left_win: bool,
    pub right_win: bool,
    pub caps_lock: bool,
}

/// Одно нажатие физической клавиши: scan code, признак префикса `0xE0` и
/// снимок модификаторов.
///
/// `extended = true` соответствует только префиксу `0xE0`; префикс `0xE1`
/// (например, Pause) не моделируется, и такое нажатие вызывающему коду следует
/// считать неописуемым (инвалидировать слово).
///
/// Последовательность нажатий отражает ввод, поэтому `Debug` скрывает все поля.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct KeyStroke {
    pub scan_code: ScanCode,
    pub extended: bool,
    pub modifiers: Modifiers,
}

impl KeyStroke {
    pub fn new(scan_code: ScanCode, extended: bool, modifiers: Modifiers) -> Self {
        Self {
            scan_code,
            extended,
            modifiers,
        }
    }
}

impl fmt::Debug for KeyStroke {
    /// Scan code, префикс и модификаторы намеренно скрыты.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("KeyStroke(..)")
    }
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

    #[test]
    fn modifiers_default_to_nothing_pressed() {
        assert_eq!(
            Modifiers::default(),
            Modifiers {
                left_shift: false,
                right_shift: false,
                left_ctrl: false,
                right_ctrl: false,
                left_alt: false,
                right_alt: false,
                left_win: false,
                right_win: false,
                caps_lock: false,
            }
        );
    }

    #[test]
    fn left_and_right_modifiers_are_distinct() {
        let left = Modifiers {
            left_shift: true,
            ..Modifiers::default()
        };
        let right = Modifiers {
            right_shift: true,
            ..Modifiers::default()
        };
        let both = Modifiers {
            left_shift: true,
            right_shift: true,
            ..Modifiers::default()
        };
        assert_ne!(left, right);
        assert_ne!(left, both);
        assert_ne!(right, both);
    }

    #[test]
    fn key_stroke_keeps_all_fields_and_is_copy() {
        let modifiers = Modifiers {
            left_ctrl: true,
            right_alt: true,
            caps_lock: true,
            ..Modifiers::default()
        };
        let stroke = KeyStroke::new(ScanCode::new(0x1D).unwrap(), true, modifiers);
        let copy = stroke;
        assert_eq!(stroke, copy);
        assert_eq!(copy.scan_code.value(), 0x1D);
        assert!(copy.extended);
        assert_eq!(copy.modifiers, modifiers);
    }

    #[test]
    fn key_stroke_equality_depends_on_extended_flag_and_scan_code() {
        let scan = ScanCode::new(0x10).unwrap();
        let plain = KeyStroke::new(scan, false, Modifiers::default());
        assert_ne!(plain, KeyStroke::new(scan, true, Modifiers::default()));
        assert_ne!(
            plain,
            KeyStroke::new(ScanCode::new(0x11).unwrap(), false, Modifiers::default())
        );
    }

    #[test]
    fn key_stroke_debug_hides_everything() {
        let modifiers = Modifiers {
            left_shift: true,
            ..Modifiers::default()
        };
        let stroke = KeyStroke::new(ScanCode::new(0x23).unwrap(), true, modifiers);
        let debug = format!("{stroke:?}");
        assert_eq!(debug, "KeyStroke(..)");
        assert!(!debug.contains("35") && !debug.contains("23") && !debug.contains("shift"));
    }

    fn nonzero(state: &[u8; 256]) -> Vec<(usize, u8)> {
        state
            .iter()
            .enumerate()
            .filter(|(_, &b)| b != 0)
            .map(|(i, &b)| (i, b))
            .collect()
    }

    #[test]
    fn modifier_state_is_empty_for_no_modifiers() {
        let state = build_key_state_from_modifiers(&Modifiers::default());
        assert_eq!(state, [0u8; 256]);
    }

    #[test]
    fn modifier_state_single_modifiers() {
        let cases: [(Modifiers, Vec<(usize, u8)>); 8] = [
            (
                Modifiers {
                    left_shift: true,
                    ..Modifiers::default()
                },
                vec![(VK_SHIFT, 0x80), (VK_LSHIFT, 0x80)],
            ),
            (
                Modifiers {
                    right_shift: true,
                    ..Modifiers::default()
                },
                vec![(VK_SHIFT, 0x80), (VK_RSHIFT, 0x80)],
            ),
            (
                Modifiers {
                    left_ctrl: true,
                    ..Modifiers::default()
                },
                vec![(VK_CONTROL, 0x80), (VK_LCONTROL, 0x80)],
            ),
            (
                Modifiers {
                    right_ctrl: true,
                    ..Modifiers::default()
                },
                vec![(VK_CONTROL, 0x80), (VK_RCONTROL, 0x80)],
            ),
            (
                Modifiers {
                    left_alt: true,
                    ..Modifiers::default()
                },
                vec![(VK_MENU, 0x80), (VK_LMENU, 0x80)],
            ),
            (
                Modifiers {
                    right_alt: true,
                    ..Modifiers::default()
                },
                vec![(VK_MENU, 0x80), (VK_RMENU, 0x80)],
            ),
            (
                Modifiers {
                    left_win: true,
                    ..Modifiers::default()
                },
                vec![(VK_LWIN, 0x80)],
            ),
            (
                Modifiers {
                    right_win: true,
                    ..Modifiers::default()
                },
                vec![(VK_RWIN, 0x80)],
            ),
        ];
        for (modifiers, expected) in cases {
            let state = build_key_state_from_modifiers(&modifiers);
            assert_eq!(nonzero(&state), expected);
        }
    }

    #[test]
    fn modifier_state_both_shifts() {
        let state = build_key_state_from_modifiers(&Modifiers {
            left_shift: true,
            right_shift: true,
            ..Modifiers::default()
        });
        assert_eq!(
            nonzero(&state),
            vec![(VK_SHIFT, 0x80), (VK_LSHIFT, 0x80), (VK_RSHIFT, 0x80)]
        );
    }

    #[test]
    fn modifier_state_ctrl_and_right_alt_keep_both_without_altgr() {
        let state = build_key_state_from_modifiers(&Modifiers {
            left_ctrl: true,
            right_alt: true,
            ..Modifiers::default()
        });
        assert_eq!(state[VK_LCONTROL], 0x80);
        assert_eq!(state[VK_CONTROL], 0x80);
        assert_eq!(state[VK_RMENU], 0x80);
        assert_eq!(state[VK_MENU], 0x80);
        // Правый Ctrl и левый Alt не подставляются.
        assert_eq!(state[VK_RCONTROL], 0);
        assert_eq!(state[VK_LMENU], 0);
        assert_eq!(nonzero(&state).len(), 4);
    }

    #[test]
    fn modifier_state_caps_lock_is_toggle_bit_only() {
        let state = build_key_state_from_modifiers(&Modifiers {
            caps_lock: true,
            ..Modifiers::default()
        });
        assert_eq!(nonzero(&state), vec![(VK_CAPITAL, 0x01)]);
    }

    #[test]
    fn modifier_state_all_modifiers() {
        let state = build_key_state_from_modifiers(&Modifiers {
            left_shift: true,
            right_shift: true,
            left_ctrl: true,
            right_ctrl: true,
            left_alt: true,
            right_alt: true,
            left_win: true,
            right_win: true,
            caps_lock: true,
        });
        let expected = vec![
            (VK_SHIFT, 0x80),
            (VK_CONTROL, 0x80),
            (VK_MENU, 0x80),
            (VK_CAPITAL, 0x01),
            (VK_LWIN, 0x80),
            (VK_RWIN, 0x80),
            (VK_LSHIFT, 0x80),
            (VK_RSHIFT, 0x80),
            (VK_LCONTROL, 0x80),
            (VK_RCONTROL, 0x80),
            (VK_LMENU, 0x80),
            (VK_RMENU, 0x80),
        ];
        let mut actual = nonzero(&state);
        let mut expected_sorted = expected;
        actual.sort();
        expected_sorted.sort();
        assert_eq!(actual, expected_sorted);
    }

    #[test]
    fn modifier_state_matches_legacy_builder_for_shift_and_caps() {
        let from_modifiers = build_key_state_from_modifiers(&Modifiers {
            left_shift: true,
            caps_lock: true,
            ..Modifiers::default()
        });
        assert_eq!(from_modifiers, build_key_state(true, true));
    }
}
