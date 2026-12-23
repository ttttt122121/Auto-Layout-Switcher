//! Разбор числового значения HKL (идентификатора входной раскладки).
//!
//! HKL передаётся как полное значение, как его вернула Windows. Раскладки
//! с одинаковым языком не объединяются: их различает старшее слово.

/// Полное значение HKL в шестнадцатеричном виде (16 цифр).
pub fn format_hkl(raw: u64) -> String {
    format!("0x{raw:016X}")
}

/// LANGID: младшие 16 бит HKL.
pub fn langid(raw: u64) -> u16 {
    (raw & 0xFFFF) as u16
}

/// Старшее слово младших 32 бит HKL.
///
/// У обычных раскладок оно совпадает с LANGID, у альтернативных
/// раскладок и IME отличается. Конкретные значения проверяются на Windows.
pub fn high_word(raw: u64) -> u16 {
    ((raw >> 16) & 0xFFFF) as u16
}

/// LANGID в шестнадцатеричном виде (4 цифры).
pub fn format_word(value: u16) -> String {
    format!("0x{value:04X}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_full_value_with_padding() {
        assert_eq!(format_hkl(0x0419_0419), "0x0000000004190419");
    }

    #[test]
    fn keeps_sign_extended_value_intact() {
        assert_eq!(format_hkl(0xFFFF_FFFF_F0A8_0419), "0xFFFFFFFFF0A80419");
    }

    #[test]
    fn extracts_langid_and_high_word() {
        let raw = 0xFFFF_FFFF_F0A8_0419;
        assert_eq!(langid(raw), 0x0419);
        assert_eq!(high_word(raw), 0xF0A8);
    }

    #[test]
    fn same_language_layouts_stay_distinct() {
        let first = 0x0409_0409_u64;
        let second = 0xF001_0409_u64;
        assert_eq!(langid(first), langid(second));
        assert_ne!(format_hkl(first), format_hkl(second));
        assert_ne!(high_word(first), high_word(second));
    }

    #[test]
    fn formats_word_with_four_digits() {
        assert_eq!(format_word(0x9), "0x0009");
    }

    #[test]
    fn masks_words_at_full_range() {
        let raw = u64::MAX;
        assert_eq!(langid(raw), 0xFFFF);
        assert_eq!(high_word(raw), 0xFFFF);
        assert_eq!(format_word(0xFFFF), "0xFFFF");
        assert_eq!(format_hkl(0), "0x0000000000000000");
    }
}
