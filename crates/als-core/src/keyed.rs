//! Абстрактная модель физических клавиш, синхронизированная с буфером слова.
//!
//! Модуль не знает о Windows и не получает реальные клавиатурные события:
//! вызывающий код сам превращает ввод в [`InputEvent`] и [`KeyStroke`].
//! Хранится только текущее слово и соответствующие ему нажатия; истории слов
//! нет, содержимое нигде не выводится (`Debug` скрывает его).
//!
//! # Ограничение соответствия: один символ — одна клавиша
//!
//! Принимается только соответствие «один [`InputEvent::Char`] — один
//! [`KeyStroke`]». Если будущий преобразователь клавиш в символы получит от
//! клавиши ноль символов, несколько Unicode scalar values, dead-key
//! последовательность или неоднозначное соответствие клавиши и символа, он не
//! должен подгонять результат под эту модель: текущее слово нужно
//! инвалидировать ([`InputEvent::Invalidate`]). То же относится к нажатиям,
//! которые [`KeyStroke`] описать не может (например, с префиксом `0xE1`).

use std::fmt;

use crate::input::{InputEvent, WordBuffer, MAX_WORD_CHARS};
use crate::key::KeyStroke;

/// В [`KeyBuffer`] нет места: достигнут предел [`MAX_WORD_CHARS`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyBufferFull;

/// Ограниченный стек нажатий текущего слова.
///
/// Размер фиксирован: не более [`MAX_WORD_CHARS`] записей, без выделения памяти
/// и без роста. Очистка перезаписывает записи; как и у `WordBuffer`, полной
/// гарантии затирания без внешних зависимостей нет. Состояния отбрасывания у
/// него нет: оно целиком принадлежит [`WordBuffer`] и учитывается в
/// [`KeyedWordBuffer`].
pub struct KeyBuffer {
    keys: [Option<KeyStroke>; MAX_WORD_CHARS],
    len: usize,
}

impl KeyBuffer {
    /// Создаёт пустой буфер.
    pub fn new() -> Self {
        Self {
            keys: [None; MAX_WORD_CHARS],
            len: 0,
        }
    }

    /// Число накопленных нажатий.
    pub fn len(&self) -> usize {
        self.len
    }

    /// `true`, если нажатий нет.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// `true`, если достигнут предел [`MAX_WORD_CHARS`].
    pub fn is_full(&self) -> bool {
        self.len == MAX_WORD_CHARS
    }

    /// Добавляет нажатие; при полном буфере возвращает ошибку и ничего не меняет.
    pub fn push(&mut self, stroke: KeyStroke) -> Result<(), KeyBufferFull> {
        if self.is_full() {
            return Err(KeyBufferFull);
        }
        self.keys[self.len] = Some(stroke);
        self.len += 1;
        Ok(())
    }

    /// Удаляет и возвращает последнее нажатие.
    pub fn pop(&mut self) -> Option<KeyStroke> {
        if self.len == 0 {
            return None;
        }
        self.len -= 1;
        self.keys[self.len].take()
    }

    /// Очищает буфер.
    pub fn clear(&mut self) {
        self.keys = [None; MAX_WORD_CHARS];
        self.len = 0;
    }

    /// Копия накопленных нажатий в порядке ввода.
    fn to_vec(&self) -> Vec<KeyStroke> {
        self.keys[..self.len].iter().flatten().copied().collect()
    }
}

impl Default for KeyBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for KeyBuffer {
    /// Содержимое намеренно скрыто: только число записей.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeyBuffer")
            .field("len", &self.len)
            .finish_non_exhaustive()
    }
}

/// Законченное слово вместе с физическими клавишами, которыми оно набрано.
///
/// Инвариант: `keys.len()` равно числу Unicode scalar values в `text`, а
/// `keys[i]` — клавиша, давшая `i`-й символ. Объектом владеет вызывающий код;
/// затирания его памяти модель не гарантирует.
#[derive(Clone, PartialEq, Eq)]
pub struct BufferedWord {
    pub text: String,
    pub keys: Vec<KeyStroke>,
}

impl fmt::Debug for BufferedWord {
    /// Текст и клавиши намеренно скрыты: только число символов.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BufferedWord")
            .field("len", &self.keys.len())
            .finish_non_exhaustive()
    }
}

/// Буфер слова и буфер физических клавиш, изменяющиеся только вместе.
///
/// Поведение слова целиком определяется [`WordBuffer`] (он не изменяется и не
/// дублируется): здесь к каждому принятому символу добавляется его нажатие, а
/// каждое решение «слово потеряно» распространяется на оба буфера.
///
/// Протокол событий:
/// * `Char` обязан сопровождаться ровно одним [`KeyStroke`];
/// * остальные события приходят без [`KeyStroke`];
/// * `Backspace` удаляет последний символ и его нажатие;
/// * `WordBoundary` возвращает слово вместе с его нажатиями;
/// * `Reset` очищает оба буфера и сразу разрешает сбор;
/// * `Invalidate` очищает оба буфера и запрещает сбор до границы слова;
/// * переполнение (любого из буферов) инвалидирует всё слово целиком.
///
/// Нарушение протокола (нет нажатия у `Char`, лишнее нажатие у другого события)
/// или любое рассогласование буферов безопасно инвалидирует оба буфера: слово
/// не выдаётся, событие не применяется, ввод игнорируется до следующей границы.
pub struct KeyedWordBuffer {
    word: WordBuffer,
    keys: KeyBuffer,
}

impl KeyedWordBuffer {
    /// Создаёт пустую пару буферов в режиме сбора.
    pub fn new() -> Self {
        Self {
            word: WordBuffer::new(),
            keys: KeyBuffer::new(),
        }
    }

    /// Применяет событие и, для [`InputEvent::Char`], связанное с ним нажатие.
    /// Слово выдаётся только на [`InputEvent::WordBoundary`] и только если
    /// [`WordBuffer`] выдал бы его сам.
    pub fn handle(&mut self, event: InputEvent, stroke: Option<KeyStroke>) -> Option<BufferedWord> {
        if !self.is_synced() {
            // Недостижимо при корректном использовании; на всякий случай — fail-safe.
            self.invalidate();
            return None;
        }
        let result = match (event, stroke) {
            (InputEvent::Char(c), Some(stroke)) => {
                self.push_char(c, stroke);
                None
            }
            // Нет нажатия у Char или лишнее нажатие у другого события.
            (InputEvent::Char(_), None) | (_, Some(_)) => {
                self.invalidate();
                None
            }
            (InputEvent::Backspace, None) => {
                self.backspace();
                None
            }
            (InputEvent::WordBoundary, None) => self.finish_word(),
            (InputEvent::Reset, None) => {
                self.word.handle(InputEvent::Reset);
                self.keys.clear();
                None
            }
            (InputEvent::Invalidate, None) => {
                self.invalidate();
                None
            }
        };
        if !self.is_synced() {
            self.invalidate();
            return None;
        }
        result
    }

    /// Число накопленных символов (равно числу накопленных нажатий).
    pub fn len(&self) -> usize {
        self.word.len()
    }

    /// `true`, если накопленных символов нет.
    pub fn is_empty(&self) -> bool {
        self.word.is_empty()
    }

    /// `true`, если буфер в состоянии отбрасывания (по любой причине).
    pub fn is_discarding(&self) -> bool {
        self.word.is_discarding()
    }

    /// `true`, если слово переполнило буфер.
    pub fn is_overflowed(&self) -> bool {
        self.word.is_overflowed()
    }

    fn push_char(&mut self, c: char, stroke: KeyStroke) {
        self.word.handle(InputEvent::Char(c));
        if self.word.is_discarding() {
            // Символ проигнорирован или только что случилось переполнение.
            self.keys.clear();
        } else if self.keys.push(stroke).is_err() {
            self.invalidate();
        }
    }

    fn backspace(&mut self) {
        let before = self.word.len();
        self.word.handle(InputEvent::Backspace);
        if self.word.is_discarding() {
            self.keys.clear();
        } else if self.word.len() < before {
            self.keys.pop();
        }
    }

    fn finish_word(&mut self) -> Option<BufferedWord> {
        let keys = self.keys.to_vec();
        let text = self.word.handle(InputEvent::WordBoundary);
        self.keys.clear();
        text.map(|text| BufferedWord { text, keys })
    }

    fn invalidate(&mut self) {
        self.word.handle(InputEvent::Invalidate);
        self.keys.clear();
    }

    /// В режиме сбора нажатий столько же, сколько символов; при отбрасывании
    /// нажатий нет.
    fn is_synced(&self) -> bool {
        if self.word.is_discarding() {
            self.keys.is_empty()
        } else {
            self.keys.len() == self.word.len()
        }
    }
}

impl Default for KeyedWordBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for KeyedWordBuffer {
    /// Содержимое намеренно скрыто: только состояния обоих буферов.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeyedWordBuffer")
            .field("word", &self.word)
            .field("keys", &self.keys)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::key::{Modifiers, ScanCode};

    /// Нажатие с кодом, зависящим от номера; номера разных нажатий различаются.
    fn stroke(n: usize) -> KeyStroke {
        KeyStroke::new(
            ScanCode::new((n % 200) as u8 + 1).unwrap(),
            n % 2 == 1,
            Modifiers::default(),
        )
    }

    /// Вводит текст; возвращает отправленные нажатия (нумерация с `from`).
    fn type_text(buffer: &mut KeyedWordBuffer, text: &str, from: usize) -> Vec<KeyStroke> {
        text.chars()
            .enumerate()
            .map(|(i, c)| {
                let s = stroke(from + i);
                assert_eq!(buffer.handle(InputEvent::Char(c), Some(s)), None);
                s
            })
            .collect()
    }

    fn boundary(buffer: &mut KeyedWordBuffer) -> Option<BufferedWord> {
        buffer.handle(InputEvent::WordBoundary, None)
    }

    fn assert_empty_and_in_sync(buffer: &KeyedWordBuffer) {
        assert!(buffer.is_empty());
        assert_eq!(buffer.keys.len(), 0);
        assert!(buffer.is_synced());
    }

    #[test]
    fn simple_word_returns_text_and_keys_in_order() {
        let mut buffer = KeyedWordBuffer::new();
        assert!(!buffer.is_discarding());
        let sent = type_text(&mut buffer, "hello", 0);
        assert_eq!(buffer.len(), 5);
        let word = boundary(&mut buffer).unwrap();
        assert_eq!(word.text, "hello");
        assert_eq!(word.keys, sent);
        assert_empty_and_in_sync(&buffer);
        assert!(!buffer.is_discarding());
    }

    #[test]
    fn backspace_removes_last_char_and_its_stroke() {
        let mut buffer = KeyedWordBuffer::new();
        let mut sent = type_text(&mut buffer, "hellp", 0);
        assert_eq!(buffer.handle(InputEvent::Backspace, None), None);
        assert_eq!(buffer.len(), 4);
        assert_eq!(buffer.keys.len(), 4);
        sent.pop();
        sent.extend(type_text(&mut buffer, "o", 100));
        let word = boundary(&mut buffer).unwrap();
        assert_eq!(word.text, "hello");
        assert_eq!(word.keys, sent);
        assert_ne!(word.keys[4], stroke(4)); // удалённое нажатие не осталось
    }

    #[test]
    fn backspace_can_empty_the_word_without_discarding() {
        let mut buffer = KeyedWordBuffer::new();
        type_text(&mut buffer, "ab", 0);
        buffer.handle(InputEvent::Backspace, None);
        buffer.handle(InputEvent::Backspace, None);
        assert_empty_and_in_sync(&buffer);
        assert!(!buffer.is_discarding());
        assert_eq!(boundary(&mut buffer), None);
    }

    #[test]
    fn backspace_on_empty_buffer_discards_like_word_buffer() {
        let mut buffer = KeyedWordBuffer::new();
        assert_eq!(buffer.handle(InputEvent::Backspace, None), None);
        assert!(buffer.is_discarding());
        assert!(!buffer.is_overflowed());
        type_text(&mut buffer, "lost", 0);
        assert_empty_and_in_sync(&buffer);
        assert_eq!(boundary(&mut buffer), None);
        assert!(!buffer.is_discarding());

        // То же сразу после границы слова.
        type_text(&mut buffer, "one", 0);
        assert!(boundary(&mut buffer).is_some());
        buffer.handle(InputEvent::Backspace, None);
        assert!(buffer.is_discarding());
    }

    #[test]
    fn several_words_keep_their_own_keys_without_history() {
        let mut buffer = KeyedWordBuffer::new();
        let first = type_text(&mut buffer, "one", 0);
        let word = boundary(&mut buffer).unwrap();
        assert_eq!((word.text.as_str(), &word.keys), ("one", &first));
        let second = type_text(&mut buffer, "two!", 10);
        let word = boundary(&mut buffer).unwrap();
        assert_eq!((word.text.as_str(), &word.keys), ("two!", &second));
        assert_eq!(boundary(&mut buffer), None);
        assert_empty_and_in_sync(&buffer);
    }

    #[test]
    fn reset_clears_both_buffers_and_allows_collecting_at_once() {
        let mut buffer = KeyedWordBuffer::new();
        type_text(&mut buffer, "secret", 0);
        assert_eq!(buffer.handle(InputEvent::Reset, None), None);
        assert_empty_and_in_sync(&buffer);
        assert!(!buffer.is_discarding());
        let sent = type_text(&mut buffer, "fresh", 20);
        let word = boundary(&mut buffer).unwrap();
        assert_eq!((word.text.as_str(), &word.keys), ("fresh", &sent));
    }

    #[test]
    fn invalidate_clears_both_buffers_and_blocks_collecting() {
        let mut buffer = KeyedWordBuffer::new();
        type_text(&mut buffer, "abc", 0);
        assert_eq!(buffer.handle(InputEvent::Invalidate, None), None);
        assert_empty_and_in_sync(&buffer);
        assert!(buffer.is_discarding());
        assert!(!buffer.is_overflowed());
    }

    #[test]
    fn collecting_resumes_only_after_boundary_following_invalidate() {
        let mut buffer = KeyedWordBuffer::new();
        type_text(&mut buffer, "ab", 0);
        buffer.handle(InputEvent::Invalidate, None);
        type_text(&mut buffer, "ignored", 5);
        assert_eq!(buffer.handle(InputEvent::Backspace, None), None);
        assert_empty_and_in_sync(&buffer);
        assert_eq!(boundary(&mut buffer), None); // слово не выдано
        let sent = type_text(&mut buffer, "next", 30);
        let word = boundary(&mut buffer).unwrap();
        assert_eq!((word.text.as_str(), &word.keys), ("next", &sent));
    }

    #[test]
    fn repeated_invalidate_is_safe() {
        let mut buffer = KeyedWordBuffer::new();
        for _ in 0..3 {
            assert_eq!(buffer.handle(InputEvent::Invalidate, None), None);
            assert!(buffer.is_discarding());
            assert_empty_and_in_sync(&buffer);
        }
        assert_eq!(boundary(&mut buffer), None);
        type_text(&mut buffer, "ok", 0);
        assert!(boundary(&mut buffer).is_some());
    }

    #[test]
    fn reset_recovers_from_invalidate() {
        let mut buffer = KeyedWordBuffer::new();
        type_text(&mut buffer, "ab", 0);
        buffer.handle(InputEvent::Invalidate, None);
        assert_eq!(buffer.handle(InputEvent::Reset, None), None);
        assert!(!buffer.is_discarding());
        let sent = type_text(&mut buffer, "again", 0);
        assert_eq!(boundary(&mut buffer).unwrap().keys, sent);
    }

    #[test]
    fn word_of_exactly_max_length_keeps_all_keys() {
        let mut buffer = KeyedWordBuffer::new();
        let text = "a".repeat(MAX_WORD_CHARS);
        let sent = type_text(&mut buffer, &text, 0);
        assert!(!buffer.is_discarding());
        assert_eq!(buffer.keys.len(), MAX_WORD_CHARS);
        let word = boundary(&mut buffer).unwrap();
        assert_eq!((word.text, word.keys), (text, sent));
    }

    #[test]
    fn overflow_invalidates_everything_and_gives_no_partial_word() {
        let mut buffer = KeyedWordBuffer::new();
        type_text(&mut buffer, &"b".repeat(MAX_WORD_CHARS + 1), 0);
        assert!(buffer.is_overflowed());
        assert!(buffer.is_discarding());
        assert_empty_and_in_sync(&buffer);
        type_text(&mut buffer, "tail", 0);
        assert_eq!(buffer.handle(InputEvent::Backspace, None), None);
        assert_eq!(boundary(&mut buffer), None);
        assert!(!buffer.is_overflowed());
        // После границы сбор продолжается.
        let sent = type_text(&mut buffer, "ok", 0);
        assert_eq!(boundary(&mut buffer).unwrap().keys, sent);
    }

    #[test]
    fn overflow_recovers_on_reset() {
        let mut buffer = KeyedWordBuffer::new();
        type_text(&mut buffer, &"c".repeat(MAX_WORD_CHARS + 5), 0);
        buffer.handle(InputEvent::Reset, None);
        assert!(!buffer.is_discarding());
        let sent = type_text(&mut buffer, "x", 3);
        assert_eq!(boundary(&mut buffer).unwrap().keys, sent);
    }

    #[test]
    fn char_without_stroke_invalidates_both_buffers() {
        let mut buffer = KeyedWordBuffer::new();
        type_text(&mut buffer, "ab", 0);
        assert_eq!(buffer.handle(InputEvent::Char('c'), None), None);
        assert!(buffer.is_discarding());
        assert_empty_and_in_sync(&buffer);
        type_text(&mut buffer, "def", 5);
        assert_eq!(boundary(&mut buffer), None); // ни «ab», ни «abcdef»
        let sent = type_text(&mut buffer, "fine", 0);
        assert_eq!(boundary(&mut buffer).unwrap().keys, sent);
    }

    #[test]
    fn char_without_stroke_on_fresh_buffer_also_invalidates() {
        let mut buffer = KeyedWordBuffer::new();
        buffer.handle(InputEvent::Char('x'), None);
        assert!(buffer.is_discarding());
        assert_eq!(boundary(&mut buffer), None);
    }

    #[test]
    fn stroke_with_non_char_event_invalidates_and_event_is_not_applied() {
        let events = [
            InputEvent::Backspace,
            InputEvent::WordBoundary,
            InputEvent::Reset,
            InputEvent::Invalidate,
        ];
        for event in events {
            let mut buffer = KeyedWordBuffer::new();
            type_text(&mut buffer, "abc", 0);
            // Даже WordBoundary с лишним нажатием не выдаёт слово.
            assert_eq!(buffer.handle(event, Some(stroke(9))), None, "{event:?}");
            assert!(buffer.is_discarding(), "{event:?}");
            assert_empty_and_in_sync(&buffer);
            type_text(&mut buffer, "xyz", 0);
            assert_eq!(boundary(&mut buffer), None, "{event:?}");
            let sent = type_text(&mut buffer, "ok", 0);
            assert_eq!(boundary(&mut buffer).unwrap().keys, sent, "{event:?}");
        }
    }

    #[test]
    fn unicode_text_has_one_stroke_per_scalar() {
        let mut buffer = KeyedWordBuffer::new();
        for word in ["привіт", "їжак", "Європа", "日本語", "😀", "e\u{301}"] {
            let sent = type_text(&mut buffer, word, 0);
            let result = boundary(&mut buffer).unwrap();
            assert_eq!(result.text, word);
            assert_eq!(result.keys.len(), word.chars().count());
            assert_eq!(result.keys, sent);
        }
    }

    #[test]
    fn unicode_backspace_removes_one_scalar_and_one_stroke() {
        let mut buffer = KeyedWordBuffer::new();
        let sent = type_text(&mut buffer, "aї😀", 0);
        buffer.handle(InputEvent::Backspace, None);
        assert_eq!(buffer.keys.len(), 2);
        let word = boundary(&mut buffer).unwrap();
        assert_eq!(word.text, "aї");
        assert_eq!(word.keys, sent[..2]);
    }

    #[test]
    fn unicode_overflow_counts_scalars() {
        let mut buffer = KeyedWordBuffer::new();
        let text = "😀".repeat(MAX_WORD_CHARS);
        type_text(&mut buffer, &text, 0);
        assert!(boundary(&mut buffer).is_some());
        type_text(&mut buffer, &"ї".repeat(MAX_WORD_CHARS + 1), 0);
        assert!(buffer.is_overflowed());
        assert_eq!(boundary(&mut buffer), None);
    }

    #[test]
    fn each_modifier_is_preserved_separately() {
        let setters: [fn(&mut Modifiers); 9] = [
            |m| m.left_shift = true,
            |m| m.right_shift = true,
            |m| m.left_ctrl = true,
            |m| m.right_ctrl = true,
            |m| m.left_alt = true,
            |m| m.right_alt = true,
            |m| m.left_win = true,
            |m| m.right_win = true,
            |m| m.caps_lock = true,
        ];
        let mut buffer = KeyedWordBuffer::new();
        let mut sent = Vec::new();
        for (i, set) in setters.iter().enumerate() {
            let mut modifiers = Modifiers::default();
            set(&mut modifiers);
            let s = KeyStroke::new(ScanCode::new(i as u8 + 1).unwrap(), false, modifiers);
            buffer.handle(InputEvent::Char('a'), Some(s));
            sent.push(s);
        }
        let word = boundary(&mut buffer).unwrap();
        assert_eq!(word.keys, sent);
        for (i, key) in word.keys.iter().enumerate() {
            let mut expected = Modifiers::default();
            setters[i](&mut expected);
            assert_eq!(key.modifiers, expected, "флаг {i}");
        }
    }

    #[test]
    fn combined_modifiers_are_not_merged_or_reinterpreted() {
        let modifiers = Modifiers {
            left_shift: true,
            right_shift: true,
            left_ctrl: true,
            right_alt: true,
            left_win: true,
            caps_lock: true,
            ..Modifiers::default()
        };
        let s = KeyStroke::new(ScanCode::new(0x38).unwrap(), true, modifiers);
        let mut buffer = KeyedWordBuffer::new();
        buffer.handle(InputEvent::Char('q'), Some(s));
        let key = boundary(&mut buffer).unwrap().keys[0];
        assert_eq!(key.scan_code.value(), 0x38);
        assert!(key.extended);
        assert!(key.modifiers.left_shift && key.modifiers.right_shift);
        assert!(key.modifiers.left_ctrl && !key.modifiers.right_ctrl);
        assert!(key.modifiers.right_alt && !key.modifiers.left_alt);
        assert!(key.modifiers.left_win && !key.modifiers.right_win);
        assert!(key.modifiers.caps_lock);
        assert_eq!(key.modifiers, modifiers);
    }

    #[test]
    fn debug_output_hides_text_keys_and_modifiers() {
        let mut buffer = KeyedWordBuffer::new();
        let modifiers = Modifiers {
            left_shift: true,
            ..Modifiers::default()
        };
        for c in "hunter2".chars() {
            let s = KeyStroke::new(ScanCode::new(0x23).unwrap(), true, modifiers);
            buffer.handle(InputEvent::Char(c), Some(s));
        }
        for debug in [format!("{buffer:?}"), format!("{:?}", buffer.keys)] {
            assert!(!debug.contains("hunter2"), "{debug}");
            for hidden in ["scan", "extended", "modifiers", "shift", "KeyStroke"] {
                assert!(!debug.contains(hidden), "{debug}");
            }
            assert!(debug.contains("len: 7"), "{debug}");
        }
        let word = boundary(&mut buffer).unwrap();
        let debug = format!("{word:?}");
        assert!(
            !debug.contains("hunter2") && !debug.contains("scan"),
            "{debug}"
        );
        assert_eq!(debug, "BufferedWord { len: 7, .. }");
        assert_eq!(format!("{:?}", KeyBufferFull), "KeyBufferFull");
    }

    // ---- KeyBuffer ----

    #[test]
    fn key_buffer_is_a_bounded_stack() {
        let mut keys = KeyBuffer::new();
        assert!(keys.is_empty());
        assert_eq!(keys.pop(), None);
        for i in 0..MAX_WORD_CHARS {
            assert_eq!(keys.push(stroke(i)), Ok(()));
        }
        assert!(keys.is_full());
        assert_eq!(keys.push(stroke(999)), Err(KeyBufferFull));
        assert_eq!(keys.len(), MAX_WORD_CHARS); // переполнение ничего не изменило
        assert_eq!(keys.pop(), Some(stroke(MAX_WORD_CHARS - 1)));
        assert_eq!(keys.to_vec().len(), MAX_WORD_CHARS - 1);
        keys.clear();
        assert!(keys.is_empty());
        assert_eq!(keys.to_vec(), Vec::new());
        assert_eq!(keys.push(stroke(1)), Ok(()));
    }

    // ---- fail-safe при рассогласовании (недостижимо через публичный API) ----

    fn tamper() -> KeyedWordBuffer {
        let mut buffer = KeyedWordBuffer::new();
        type_text(&mut buffer, "abc", 0);
        buffer
    }

    fn assert_failed_safe(buffer: &mut KeyedWordBuffer, result: Option<BufferedWord>) {
        assert_eq!(result, None);
        assert!(buffer.is_discarding());
        assert_empty_and_in_sync(buffer);
        assert_eq!(boundary(buffer), None);
        let sent = type_text(buffer, "ok", 0);
        assert_eq!(boundary(buffer).unwrap().keys, sent);
    }

    #[test]
    fn extra_stroke_invalidates_instead_of_emitting_the_word() {
        let mut buffer = tamper();
        buffer.keys.push(stroke(50)).unwrap();
        let result = boundary(&mut buffer);
        assert_failed_safe(&mut buffer, result);
    }

    #[test]
    fn missing_stroke_invalidates_instead_of_emitting_the_word() {
        let mut buffer = tamper();
        buffer.keys.pop();
        let result = boundary(&mut buffer);
        assert_failed_safe(&mut buffer, result);
    }

    #[test]
    fn stale_keys_while_discarding_are_invalidated() {
        let mut buffer = tamper();
        buffer.word.handle(InputEvent::Invalidate); // только слово: клавиши остались
        let result = buffer.handle(InputEvent::Char('x'), Some(stroke(1)));
        assert_failed_safe(&mut buffer, result);
    }

    #[test]
    fn full_key_buffer_invalidates_the_whole_word() {
        // Буфер клавиш полон, а слово до предела не дошло: переполнение любого
        // буфера инвалидирует всё слово.
        let mut buffer = KeyedWordBuffer::new();
        type_text(&mut buffer, "ab", 0);
        while !buffer.keys.is_full() {
            buffer.keys.push(stroke(7)).unwrap();
        }
        let result = buffer.handle(InputEvent::Char('c'), Some(stroke(2)));
        assert_failed_safe(&mut buffer, result);
    }

    // ---- WordBuffer ведёт себя как раньше ----

    #[test]
    fn behaves_exactly_like_a_plain_word_buffer_on_a_long_event_script() {
        let mut plain = WordBuffer::new();
        let mut keyed = KeyedWordBuffer::new();
        let mut seed: u64 = 0x1234_5678_9ABC_DEF0;
        let alphabet: Vec<char> = "abcхрщїєґ😀e\u{301}日 ".chars().collect();
        let (mut words, mut overflows, mut discards) = (0, 0, 0);
        for step in 0..30_000usize {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let r = (seed >> 33) as usize;
            let (event, s) = match r % 220 {
                0 => (InputEvent::WordBoundary, None),
                1 => (InputEvent::Reset, None),
                2 => (InputEvent::Invalidate, None),
                3..=8 => (InputEvent::Backspace, None),
                _ => (
                    InputEvent::Char(alphabet[(r / 220) % alphabet.len()]),
                    Some(stroke(step)),
                ),
            };
            let expected = plain.handle(event);
            let got = keyed.handle(event, s);
            assert_eq!(got.as_ref().map(|w| w.text.clone()), expected, "шаг {step}");
            if let Some(word) = &got {
                assert_eq!(word.keys.len(), word.text.chars().count(), "шаг {step}");
                words += 1;
            }
            assert_eq!(keyed.len(), plain.len(), "шаг {step}");
            assert_eq!(keyed.is_discarding(), plain.is_discarding(), "шаг {step}");
            assert_eq!(keyed.is_overflowed(), plain.is_overflowed(), "шаг {step}");
            assert!(keyed.is_synced(), "шаг {step}");
            overflows += usize::from(plain.is_overflowed());
            discards += usize::from(plain.is_discarding());
        }
        // Сценарий действительно проходит через слова, переполнения и отбрасывание.
        assert!(
            words > 50 && overflows > 50 && discards > 500,
            "{words} {overflows} {discards}"
        );
    }
}
