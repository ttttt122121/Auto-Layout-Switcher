//! Трактовка результата `ToUnicodeEx` и форматирование символов для вывода.

use std::fmt;

/// Размер буфера UTF-16 для `ToUnicodeEx` (в кодовых единицах).
pub const UNIT_BUFFER_LEN: usize = 8;

/// Результат преобразования одной клавиши в конкретной раскладке.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranslateOutcome {
    /// Возвращено 0: символ не получен.
    NoCharacter,
    /// Возвращено отрицательное значение: мёртвая клавиша.
    /// `units` содержит символ диакритики из буфера.
    DeadKey { units: Vec<u16> },
    /// Возвращено положительное значение: `units` — ровно столько
    /// UTF-16 кодовых единиц, сколько сообщила функция.
    Text { units: Vec<u16> },
}

/// Функция сообщила длину, не помещающуюся в переданный буфер.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranslateError {
    pub reported: i32,
    pub capacity: usize,
}

impl fmt::Display for TranslateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "ToUnicodeEx вернула {}, что не помещается в буфер из {} единиц",
            self.reported, self.capacity
        )
    }
}

impl std::error::Error for TranslateError {}

/// Преобразует возвращаемое значение `ToUnicodeEx` и буфер в результат.
///
/// Буфер не считается завершённым нулём: берётся ровно столько единиц,
/// сколько сообщено. Для мёртвой клавиши количество единиц равно модулю
/// возвращённого значения (обычно -1, то есть одна единица).
pub fn classify(returned: i32, buffer: &[u16]) -> Result<TranslateOutcome, TranslateError> {
    if returned == 0 {
        return Ok(TranslateOutcome::NoCharacter);
    }

    let count = returned.unsigned_abs() as usize;
    if count > buffer.len() {
        return Err(TranslateError {
            reported: returned,
            capacity: buffer.len(),
        });
    }

    let units = buffer[..count].to_vec();
    if returned < 0 {
        Ok(TranslateOutcome::DeadKey { units })
    } else {
        Ok(TranslateOutcome::Text { units })
    }
}

/// Кодовые единицы в шестнадцатеричном виде, например `0071` или `D83D DE00`.
pub fn format_units_hex(units: &[u16]) -> String {
    units
        .iter()
        .map(|unit| format!("{unit:04X}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Символы в читаемом виде: `'q' U+0071`. Управляющие символы показываются
/// только кодом, непарные суррогаты помечаются явно.
pub fn format_units(units: &[u16]) -> String {
    char::decode_utf16(units.iter().copied())
        .map(|decoded| match decoded {
            Ok(c) => format_char(c),
            Err(error) => format!("<непарный суррогат {:04X}>", error.unpaired_surrogate()),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn format_char(c: char) -> String {
    let code = c as u32;
    if c.is_control() {
        format!("U+{code:04X}")
    } else {
        format!("'{c}' U+{code:04X}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_means_no_character() {
        assert_eq!(classify(0, &[0x0041; 8]), Ok(TranslateOutcome::NoCharacter));
    }

    #[test]
    fn positive_takes_exactly_reported_units() {
        // Буфер не завершён нулём: после первой единицы лежит мусор.
        let buffer = [0x0071, 0x0042, 0x0043, 0, 0, 0, 0, 0];
        assert_eq!(
            classify(1, &buffer),
            Ok(TranslateOutcome::Text {
                units: vec![0x0071]
            })
        );
    }

    #[test]
    fn positive_keeps_multi_unit_results() {
        let buffer = [0xD83D, 0xDE00, 0x0041, 0, 0, 0, 0, 0];
        assert_eq!(
            classify(2, &buffer),
            Ok(TranslateOutcome::Text {
                units: vec![0xD83D, 0xDE00]
            })
        );
    }

    #[test]
    fn does_not_trim_embedded_zero_units() {
        let buffer = [0x0041, 0x0000, 0x0042, 0, 0, 0, 0, 0];
        assert_eq!(
            classify(3, &buffer),
            Ok(TranslateOutcome::Text {
                units: vec![0x0041, 0x0000, 0x0042]
            })
        );
    }

    #[test]
    fn negative_means_dead_key() {
        let buffer = [0x00B4, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(
            classify(-1, &buffer),
            Ok(TranslateOutcome::DeadKey {
                units: vec![0x00B4]
            })
        );
    }

    #[test]
    fn negative_keeps_multi_unit_dead_key() {
        let buffer = [0x0301, 0x0308, 0, 0, 0, 0, 0, 0];
        assert_eq!(
            classify(-2, &buffer),
            Ok(TranslateOutcome::DeadKey {
                units: vec![0x0301, 0x0308]
            })
        );
    }

    #[test]
    fn rejects_length_beyond_buffer() {
        assert_eq!(
            classify(1, &[]),
            Err(TranslateError {
                reported: 1,
                capacity: 0
            })
        );
        assert_eq!(
            classify(9, &[0; 8]),
            Err(TranslateError {
                reported: 9,
                capacity: 8
            })
        );
        assert_eq!(
            classify(-9, &[0; 8]),
            Err(TranslateError {
                reported: -9,
                capacity: 8
            })
        );
        assert!(classify(i32::MIN, &[0; 8]).is_err());
    }

    #[test]
    fn accepts_length_equal_to_buffer() {
        let buffer = [0x0061; UNIT_BUFFER_LEN];
        assert!(matches!(
            classify(UNIT_BUFFER_LEN as i32, &buffer),
            Ok(TranslateOutcome::Text { units }) if units.len() == UNIT_BUFFER_LEN
        ));
    }

    #[test]
    fn formats_printable_char() {
        assert_eq!(format_units(&[0x0071]), "'q' U+0071");
    }

    #[test]
    fn formats_cyrillic_char() {
        assert_eq!(format_units(&[0x0439]), "'й' U+0439");
    }

    #[test]
    fn formats_control_char_without_glyph() {
        assert_eq!(format_units(&[0x001B]), "U+001B");
    }

    #[test]
    fn formats_surrogate_pair_as_one_char() {
        assert_eq!(format_units(&[0xD83D, 0xDE00]), "'😀' U+1F600");
    }

    #[test]
    fn marks_unpaired_surrogate() {
        assert_eq!(format_units(&[0xD800]), "<непарный суррогат D800>");
    }

    #[test]
    fn formats_several_chars_separated_by_space() {
        assert_eq!(format_units(&[0x0061, 0x0062]), "'a' U+0061 'b' U+0062");
        assert_eq!(format_units(&[]), "");
    }

    #[test]
    fn formats_hex_units() {
        assert_eq!(format_units_hex(&[0x0071]), "0071");
        assert_eq!(format_units_hex(&[0xD83D, 0xDE00]), "D83D DE00");
        assert_eq!(format_units_hex(&[]), "");
    }

    #[test]
    fn formats_translate_error() {
        assert_eq!(
            TranslateError {
                reported: 9,
                capacity: 8
            }
            .to_string(),
            "ToUnicodeEx вернула 9, что не помещается в буфер из 8 единиц"
        );
    }
}
