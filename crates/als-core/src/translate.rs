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

/// Причина, по которой результат нельзя безопасно свести к одному символу.
///
/// Варианты не содержат данных: символы и кодовые единицы вводимого текста
/// чувствительны, поэтому ни `Debug`, ни `Display` их не раскрывают.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolveCharError {
    /// Клавиша не дала символа ([`TranslateOutcome::NoCharacter`]).
    NoCharacter,
    /// Мёртвая клавиша; в этой версии не поддерживается.
    DeadKey,
    /// `Text` без единиц UTF-16.
    EmptyText,
    /// `Text` содержит несколько Unicode scalar values.
    MultipleCharacters,
    /// `Text` не является корректной UTF-16 (непарный суррогат и т. п.).
    InvalidUtf16,
    /// Единственный символ — управляющий (`char::is_control()`).
    ControlCharacter,
}

impl ResolveCharError {
    /// `true`, если результат есть, но однозначно свести его к одному обычному
    /// символу нельзя (пусто, несколько символов, неверная UTF-16, управляющий).
    pub fn is_ambiguous_or_invalid(self) -> bool {
        !matches!(self, Self::NoCharacter | Self::DeadKey)
    }
}

impl fmt::Display for ResolveCharError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::NoCharacter => "клавиша не дала символа",
            Self::DeadKey => "мёртвые клавиши не поддерживаются",
            Self::EmptyText => "результат не содержит кодовых единиц",
            Self::MultipleCharacters => "результат содержит несколько символов",
            Self::InvalidUtf16 => "результат не является корректной UTF-16",
            Self::ControlCharacter => "результат — управляющий символ",
        };
        f.write_str(text)
    }
}

impl std::error::Error for ResolveCharError {}

/// Строго сводит результат преобразования клавиши к одному `char`.
///
/// Успех только для `Text` ровно с одним Unicode scalar value: одной кодовой
/// единицей либо корректной суррогатной парой. Пробел возвращается как пробел.
/// Нормализация и обрезка не выполняются, результаты нескольких клавиш не
/// склеиваются. Управляющие символы (`char::is_control()`, включая `U+0000`)
/// отклоняются. `NoCharacter` и `DeadKey` дают одноимённые ошибки; пустой
/// `Text`, несколько символов и любая некорректная UTF-16 — остальные.
pub fn resolve_single_char(outcome: &TranslateOutcome) -> Result<char, ResolveCharError> {
    let units = match outcome {
        TranslateOutcome::NoCharacter => return Err(ResolveCharError::NoCharacter),
        TranslateOutcome::DeadKey { .. } => return Err(ResolveCharError::DeadKey),
        TranslateOutcome::Text { units } => units,
    };

    let mut decoded = char::decode_utf16(units.iter().copied());
    let first = match decoded.next() {
        None => return Err(ResolveCharError::EmptyText),
        Some(Err(_)) => return Err(ResolveCharError::InvalidUtf16),
        Some(Ok(c)) => c,
    };

    // Остаток проверяется целиком: некорректная UTF-16 важнее «нескольких».
    let mut extra = false;
    for item in decoded {
        match item {
            Ok(_) => extra = true,
            Err(_) => return Err(ResolveCharError::InvalidUtf16),
        }
    }
    if extra {
        return Err(ResolveCharError::MultipleCharacters);
    }
    if first.is_control() {
        return Err(ResolveCharError::ControlCharacter);
    }
    Ok(first)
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

    fn text(units: &[u16]) -> TranslateOutcome {
        TranslateOutcome::Text {
            units: units.to_vec(),
        }
    }

    #[test]
    fn resolve_rejects_no_character() {
        assert_eq!(
            resolve_single_char(&TranslateOutcome::NoCharacter),
            Err(ResolveCharError::NoCharacter)
        );
    }

    #[test]
    fn resolve_rejects_dead_key() {
        for units in [vec![0x00B4], vec![0x0301, 0x0308], vec![]] {
            assert_eq!(
                resolve_single_char(&TranslateOutcome::DeadKey { units }),
                Err(ResolveCharError::DeadKey)
            );
        }
    }

    #[test]
    fn resolve_accepts_single_ascii() {
        assert_eq!(resolve_single_char(&text(&[0x0071])), Ok('q'));
    }

    #[test]
    fn resolve_accepts_cyrillic_and_ukrainian() {
        assert_eq!(resolve_single_char(&text(&[0x0439])), Ok('й'));
        assert_eq!(resolve_single_char(&text(&[0x0457])), Ok('ї'));
        assert_eq!(resolve_single_char(&text(&[0x0491])), Ok('ґ'));
    }

    #[test]
    fn resolve_accepts_valid_surrogate_pair() {
        assert_eq!(resolve_single_char(&text(&[0xD83D, 0xDE00])), Ok('😀'));
    }

    #[test]
    fn resolve_rejects_several_ascii() {
        assert_eq!(
            resolve_single_char(&text(&[0x0061, 0x0062])),
            Err(ResolveCharError::MultipleCharacters)
        );
    }

    #[test]
    fn resolve_rejects_several_unicode_scalars() {
        assert_eq!(
            resolve_single_char(&text(&[0x0439, 0x0457])),
            Err(ResolveCharError::MultipleCharacters)
        );
        assert_eq!(
            resolve_single_char(&text(&[0xD83D, 0xDE00, 0x0061])),
            Err(ResolveCharError::MultipleCharacters)
        );
        assert_eq!(
            resolve_single_char(&text(&[0xD83D, 0xDE00, 0xD83D, 0xDE01])),
            Err(ResolveCharError::MultipleCharacters)
        );
    }

    #[test]
    fn resolve_rejects_empty_text() {
        assert_eq!(
            resolve_single_char(&text(&[])),
            Err(ResolveCharError::EmptyText)
        );
    }

    #[test]
    fn resolve_rejects_unpaired_surrogates() {
        for units in [
            &[0xD800][..],
            &[0xDC00][..],
            &[0xDE00, 0xD83D][..],
            &[0x0061, 0xD800][..],
            &[0xD800, 0x0061][..],
            &[0xD83D, 0xDE00, 0xDC00][..],
        ] {
            assert_eq!(
                resolve_single_char(&text(units)),
                Err(ResolveCharError::InvalidUtf16),
                "{units:04X?}"
            );
        }
    }

    #[test]
    fn resolve_rejects_control_characters() {
        for unit in [0x0000, 0x0008, 0x000D, 0x001B, 0x007F, 0x0085] {
            assert_eq!(
                resolve_single_char(&text(&[unit])),
                Err(ResolveCharError::ControlCharacter),
                "{unit:04X}"
            );
        }
    }

    #[test]
    fn resolve_keeps_space_as_space() {
        assert_eq!(resolve_single_char(&text(&[0x0020])), Ok(' '));
    }

    #[test]
    fn resolve_does_not_normalize_or_trim() {
        // Комбинируемый знак отдельно — всё равно один scalar, без нормализации.
        assert_eq!(resolve_single_char(&text(&[0x0301])), Ok('\u{0301}'));
        // Пробел с символом не обрезается, а считается двумя символами.
        assert_eq!(
            resolve_single_char(&text(&[0x0020, 0x0061])),
            Err(ResolveCharError::MultipleCharacters)
        );
        // «e» + комбинируемый акцент не склеивается в «é».
        assert_eq!(
            resolve_single_char(&text(&[0x0065, 0x0301])),
            Err(ResolveCharError::MultipleCharacters)
        );
    }

    #[test]
    fn resolve_errors_are_distinguishable() {
        assert!(!ResolveCharError::NoCharacter.is_ambiguous_or_invalid());
        assert!(!ResolveCharError::DeadKey.is_ambiguous_or_invalid());
        for error in [
            ResolveCharError::EmptyText,
            ResolveCharError::MultipleCharacters,
            ResolveCharError::InvalidUtf16,
            ResolveCharError::ControlCharacter,
        ] {
            assert!(error.is_ambiguous_or_invalid());
        }
    }

    #[test]
    fn resolve_errors_do_not_leak_text() {
        let error = resolve_single_char(&text(&[0x0061, 0x0062])).unwrap_err();
        assert_eq!(format!("{error:?}"), "MultipleCharacters");
        assert_eq!(error.to_string(), "результат содержит несколько символов");
    }

    #[test]
    fn resolve_does_not_change_classify() {
        let buffer = [0x0061, 0x0062, 0, 0, 0, 0, 0, 0];
        let outcome = classify(2, &buffer).unwrap();
        assert_eq!(outcome, text(&[0x0061, 0x0062]));
        assert_eq!(
            resolve_single_char(&outcome),
            Err(ResolveCharError::MultipleCharacters)
        );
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
