//! Абстрактная модель временной обработки вводимого слова.
//!
//! Модуль не знает о Windows и не получает реальные клавиатурные события:
//! вызывающий код сам превращает ввод в [`InputEvent`]. Буфер хранит только
//! текущее слово, истории слов нет, а содержимое никуда не выводится
//! (`Debug` буфера и события [`InputEvent::Char`] символов не показывает).

use std::fmt;

/// Максимальная длина слова в Unicode scalar values.
///
/// При попытке добавить символ сверх предела слово считается потерянным.
pub const MAX_WORD_CHARS: usize = 64;

/// Абстрактное событие ввода.
///
/// Символ в [`InputEvent::Char`] не классифицируется: пробелы, знаки и
/// управляющие символы буфер хранит как обычные. Границы слов определяет
/// вызывающий код через [`InputEvent::WordBoundary`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum InputEvent {
    /// Добавление символа в текущее слово.
    Char(char),
    /// Удаление последнего Unicode scalar value.
    Backspace,
    /// Граница слова: выдать накопленное слово и очистить буфер.
    WordBoundary,
    /// Сброс состояния без выдачи слова (смена фокуса, комбинации и т. п.).
    Reset,
}

impl fmt::Debug for InputEvent {
    /// Вводимый символ намеренно скрыт.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Char(_) => f.write_str("Char(..)"),
            Self::Backspace => f.write_str("Backspace"),
            Self::WordBoundary => f.write_str("WordBoundary"),
            Self::Reset => f.write_str("Reset"),
        }
    }
}

/// Ограниченный временный буфер текущего слова.
///
/// Размер фиксирован: не более [`MAX_WORD_CHARS`] символов, без выделения
/// памяти и без роста. Очистка перезаписывает символы нулями; полной
/// гарантии затирания без внешних зависимостей нет (оптимизатор может
/// убрать запись).
///
/// Переполнение: на попытке добавить символ сверх предела накопленная часть
/// отбрасывается, а остаток слова игнорируется до границы слова или сброса.
/// Частичное слово после переполнения не выдаётся никогда.
pub struct WordBuffer {
    chars: [char; MAX_WORD_CHARS],
    len: usize,
    overflowed: bool,
}

impl WordBuffer {
    /// Создаёт пустой буфер.
    pub fn new() -> Self {
        Self {
            chars: ['\0'; MAX_WORD_CHARS],
            len: 0,
            overflowed: false,
        }
    }

    /// Применяет событие. Слово выдаётся только для
    /// [`InputEvent::WordBoundary`], если оно непустое и не переполнено.
    pub fn handle(&mut self, event: InputEvent) -> Option<String> {
        match event {
            InputEvent::Char(c) => {
                self.push(c);
                None
            }
            InputEvent::Backspace => {
                self.backspace();
                None
            }
            InputEvent::WordBoundary => self.finish_word(),
            InputEvent::Reset => {
                self.reset();
                None
            }
        }
    }

    /// Число накопленных Unicode scalar values.
    pub fn len(&self) -> usize {
        self.len
    }

    /// `true`, если накопленных символов нет.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// `true`, если текущее слово переполнено и будет отброшено.
    pub fn is_overflowed(&self) -> bool {
        self.overflowed
    }

    fn push(&mut self, c: char) {
        if self.overflowed {
            return;
        }
        if self.len == MAX_WORD_CHARS {
            self.wipe();
            self.overflowed = true;
            return;
        }
        self.chars[self.len] = c;
        self.len += 1;
    }

    fn backspace(&mut self) {
        // После переполнения содержимое неизвестно: слово остаётся потерянным.
        if self.overflowed || self.len == 0 {
            return;
        }
        self.len -= 1;
        self.chars[self.len] = '\0';
    }

    fn finish_word(&mut self) -> Option<String> {
        let word = if self.overflowed || self.len == 0 {
            None
        } else {
            Some(self.chars[..self.len].iter().collect::<String>())
        };
        self.reset();
        word
    }

    fn reset(&mut self) {
        self.wipe();
        self.overflowed = false;
    }

    fn wipe(&mut self) {
        self.chars.fill('\0');
        self.len = 0;
    }
}

impl Default for WordBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for WordBuffer {
    /// Содержимое буфера намеренно скрыто: только длина и признак переполнения.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WordBuffer")
            .field("len", &self.len)
            .field("overflowed", &self.overflowed)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn type_text(buffer: &mut WordBuffer, text: &str) {
        for c in text.chars() {
            assert_eq!(buffer.handle(InputEvent::Char(c)), None);
        }
    }

    fn boundary(buffer: &mut WordBuffer) -> Option<String> {
        buffer.handle(InputEvent::WordBoundary)
    }

    #[test]
    fn simple_word_is_returned_on_boundary() {
        let mut buffer = WordBuffer::new();
        type_text(&mut buffer, "hello");
        assert_eq!(buffer.len(), 5);
        assert_eq!(boundary(&mut buffer), Some("hello".to_string()));
        assert!(buffer.is_empty());
    }

    #[test]
    fn several_words_in_a_row_without_history() {
        let mut buffer = WordBuffer::new();
        type_text(&mut buffer, "one");
        assert_eq!(boundary(&mut buffer), Some("one".to_string()));
        type_text(&mut buffer, "two");
        assert_eq!(boundary(&mut buffer), Some("two".to_string()));
        assert_eq!(boundary(&mut buffer), None);
    }

    #[test]
    fn backspace_removes_last_char() {
        let mut buffer = WordBuffer::new();
        type_text(&mut buffer, "hellp");
        assert_eq!(buffer.handle(InputEvent::Backspace), None);
        type_text(&mut buffer, "o");
        assert_eq!(boundary(&mut buffer), Some("hello".to_string()));
    }

    #[test]
    fn backspace_removes_whole_scalar_not_byte() {
        let mut buffer = WordBuffer::new();
        type_text(&mut buffer, "aї😀");
        buffer.handle(InputEvent::Backspace);
        assert_eq!(buffer.len(), 2);
        buffer.handle(InputEvent::Backspace);
        assert_eq!(boundary(&mut buffer), Some("a".to_string()));
    }

    #[test]
    fn backspace_can_empty_the_word() {
        let mut buffer = WordBuffer::new();
        type_text(&mut buffer, "ab");
        buffer.handle(InputEvent::Backspace);
        buffer.handle(InputEvent::Backspace);
        assert!(buffer.is_empty());
        assert_eq!(boundary(&mut buffer), None);
    }

    #[test]
    fn empty_buffer_gives_nothing() {
        let mut buffer = WordBuffer::new();
        assert!(buffer.is_empty());
        assert_eq!(boundary(&mut buffer), None);
        assert_eq!(buffer.handle(InputEvent::Backspace), None);
        assert_eq!(buffer.handle(InputEvent::Reset), None);
        assert_eq!(boundary(&mut buffer), None);
        assert!(buffer.is_empty());
        assert!(!buffer.is_overflowed());
    }

    #[test]
    fn reset_discards_word_without_returning_it() {
        let mut buffer = WordBuffer::new();
        type_text(&mut buffer, "secret");
        assert_eq!(buffer.handle(InputEvent::Reset), None);
        assert!(buffer.is_empty());
        assert_eq!(boundary(&mut buffer), None);
        type_text(&mut buffer, "x");
        assert_eq!(boundary(&mut buffer), Some("x".to_string()));
    }

    #[test]
    fn word_of_exactly_max_length_is_accepted() {
        let mut buffer = WordBuffer::new();
        let word = "a".repeat(MAX_WORD_CHARS);
        type_text(&mut buffer, &word);
        assert_eq!(buffer.len(), MAX_WORD_CHARS);
        assert!(!buffer.is_overflowed());
        assert_eq!(boundary(&mut buffer), Some(word));
    }

    #[test]
    fn limit_counts_scalars_not_bytes() {
        let mut buffer = WordBuffer::new();
        let word = "😀".repeat(MAX_WORD_CHARS);
        type_text(&mut buffer, &word);
        assert!(!buffer.is_overflowed());
        assert_eq!(boundary(&mut buffer), Some(word));
    }

    #[test]
    fn overflow_drops_the_word_and_returns_nothing() {
        let mut buffer = WordBuffer::new();
        type_text(&mut buffer, &"a".repeat(MAX_WORD_CHARS + 1));
        assert!(buffer.is_overflowed());
        assert!(buffer.is_empty());
        assert_eq!(boundary(&mut buffer), None);
        assert!(!buffer.is_overflowed());
    }

    #[test]
    fn no_partial_word_after_overflow() {
        let mut buffer = WordBuffer::new();
        type_text(&mut buffer, &"b".repeat(MAX_WORD_CHARS + 10));
        assert!(buffer.is_overflowed());
        assert_eq!(boundary(&mut buffer), None);
        assert_eq!(boundary(&mut buffer), None);
    }

    #[test]
    fn overflowed_word_ignores_backspace_and_further_chars() {
        let mut buffer = WordBuffer::new();
        type_text(&mut buffer, &"c".repeat(MAX_WORD_CHARS + 1));
        for _ in 0..(MAX_WORD_CHARS + 5) {
            buffer.handle(InputEvent::Backspace);
        }
        type_text(&mut buffer, "tail");
        assert!(buffer.is_overflowed());
        assert!(buffer.is_empty());
        assert_eq!(boundary(&mut buffer), None);
    }

    #[test]
    fn recovers_after_overflow_on_boundary() {
        let mut buffer = WordBuffer::new();
        type_text(&mut buffer, &"d".repeat(MAX_WORD_CHARS + 3));
        assert_eq!(boundary(&mut buffer), None);
        type_text(&mut buffer, "ok");
        assert_eq!(boundary(&mut buffer), Some("ok".to_string()));
    }

    #[test]
    fn recovers_after_overflow_on_reset() {
        let mut buffer = WordBuffer::new();
        type_text(&mut buffer, &"e".repeat(MAX_WORD_CHARS + 3));
        assert_eq!(buffer.handle(InputEvent::Reset), None);
        assert!(!buffer.is_overflowed());
        type_text(&mut buffer, "next");
        assert_eq!(boundary(&mut buffer), Some("next".to_string()));
    }

    #[test]
    fn cyrillic_and_ukrainian_words() {
        let mut buffer = WordBuffer::new();
        for word in ["привет", "їжак", "ґанок", "Європа", "є", "п'ять"] {
            type_text(&mut buffer, word);
            assert_eq!(boundary(&mut buffer), Some(word.to_string()));
        }
    }

    #[test]
    fn unicode_words() {
        let mut buffer = WordBuffer::new();
        for word in ["日本語", "😀", "e\u{301}"] {
            type_text(&mut buffer, word);
            assert_eq!(boundary(&mut buffer), Some(word.to_string()));
        }
    }

    #[test]
    fn backspace_works_on_scalars_for_combining_marks() {
        let mut buffer = WordBuffer::new();
        type_text(&mut buffer, "e\u{301}");
        buffer.handle(InputEvent::Backspace);
        assert_eq!(boundary(&mut buffer), Some("e".to_string()));
    }

    #[test]
    fn only_boundary_returns_a_word() {
        let mut buffer = WordBuffer::new();
        assert_eq!(buffer.handle(InputEvent::Char('x')), None);
        assert_eq!(buffer.handle(InputEvent::Backspace), None);
        assert_eq!(buffer.handle(InputEvent::Char('y')), None);
        assert_eq!(buffer.handle(InputEvent::Reset), None);
    }

    #[test]
    fn debug_output_hides_content() {
        let mut buffer = WordBuffer::new();
        type_text(&mut buffer, "hunter2");
        let debug = format!("{buffer:?}");
        assert!(!debug.contains("hunter2"));
        assert!(debug.contains("len"));
        assert_eq!(format!("{:?}", InputEvent::Char('z')), "Char(..)");
        assert_eq!(format!("{:?}", InputEvent::WordBoundary), "WordBoundary");
    }
}
