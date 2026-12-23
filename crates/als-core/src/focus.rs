//! Классификация элемента с фокусом по классу и стилю окна (этап 2).
//!
//! Чистая логика без обращений к Windows API. Решение принимается только по
//! имени класса окна и битам стиля; текст элемента не используется.
//!
//! Принцип: безопасным считается лишь то, что распознано надёжно. Любой
//! нестандартный элемент или недоступные сведения дают [`FocusSafety::Unknown`],
//! а отсутствие `ES_PASSWORD` у нестандартного элемента ничего не доказывает.

/// Стиль окна `ES_PASSWORD` (`0x0020`) стандартного элемента `EDIT`.
/// Бит имеет смысл только для класса `EDIT`: у других классов тот же бит
/// означает иное.
pub const ES_PASSWORD: u32 = 0x0020;

/// Имя стандартного класса однострочного и многострочного поля ввода.
pub const EDIT_CLASS_NAME: &str = "EDIT";

/// Результат классификации элемента с фокусом.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusSafety {
    /// Стандартный `EDIT` с `ES_PASSWORD`: защищённое поле пароля.
    Protected,
    /// Стандартный `EDIT` без `ES_PASSWORD`. Это не гарантия безопасности
    /// содержимого, а лишь отсутствие стандартного признака пароля.
    StandardEdit,
    /// Тип элемента неизвестен или сведения недоступны. Любая будущая
    /// обработка ввода в таком элементе запрещена.
    Unknown,
}

impl FocusSafety {
    /// Имя состояния для вывода.
    pub fn as_str(self) -> &'static str {
        match self {
            FocusSafety::Protected => "Protected",
            FocusSafety::StandardEdit => "StandardEdit",
            FocusSafety::Unknown => "Unknown",
        }
    }
}

/// Является ли имя класса стандартным `EDIT`. Имена классов окон в Windows
/// не зависят от регистра.
pub fn is_standard_edit_class(class_name: &str) -> bool {
    class_name.eq_ignore_ascii_case(EDIT_CLASS_NAME)
}

/// Классифицирует элемент по имени класса и стилю окна.
///
/// - класс неизвестен — `Unknown`;
/// - класс не `EDIT` — `Unknown` (стиль в этом случае не рассматривается);
/// - `EDIT`, но стиль недоступен — `Unknown`;
/// - `EDIT` с `ES_PASSWORD` — `Protected`;
/// - `EDIT` без `ES_PASSWORD` — `StandardEdit`.
pub fn classify_focus(class_name: Option<&str>, style: Option<u32>) -> FocusSafety {
    let Some(class_name) = class_name else {
        return FocusSafety::Unknown;
    };
    if !is_standard_edit_class(class_name) {
        return FocusSafety::Unknown;
    }
    match style {
        Some(style) if style & ES_PASSWORD != 0 => FocusSafety::Protected,
        Some(_) => FocusSafety::StandardEdit,
        None => FocusSafety::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_with_es_password_is_protected() {
        assert_eq!(
            classify_focus(Some("Edit"), Some(ES_PASSWORD)),
            FocusSafety::Protected
        );
        // Другие биты стиля не мешают.
        assert_eq!(
            classify_focus(Some("EDIT"), Some(0x5001_0000 | ES_PASSWORD)),
            FocusSafety::Protected
        );
        assert_eq!(
            classify_focus(Some("EDIT"), Some(u32::MAX)),
            FocusSafety::Protected
        );
    }

    #[test]
    fn edit_without_es_password_is_standard_edit() {
        assert_eq!(
            classify_focus(Some("Edit"), Some(0x5001_0000)),
            FocusSafety::StandardEdit
        );
        assert_eq!(
            classify_focus(Some("EDIT"), Some(0)),
            FocusSafety::StandardEdit
        );
        assert_eq!(
            classify_focus(Some("EDIT"), Some(u32::MAX & !ES_PASSWORD)),
            FocusSafety::StandardEdit
        );
    }

    #[test]
    fn edit_class_name_is_case_insensitive() {
        assert!(is_standard_edit_class("EDIT"));
        assert!(is_standard_edit_class("Edit"));
        assert!(is_standard_edit_class("edit"));
        assert_eq!(
            classify_focus(Some("edit"), Some(ES_PASSWORD)),
            FocusSafety::Protected
        );
    }

    #[test]
    fn edit_without_style_is_unknown() {
        assert_eq!(classify_focus(Some("Edit"), None), FocusSafety::Unknown);
    }

    #[test]
    fn missing_class_is_unknown() {
        assert_eq!(classify_focus(None, None), FocusSafety::Unknown);
        assert_eq!(
            classify_focus(None, Some(ES_PASSWORD)),
            FocusSafety::Unknown
        );
    }

    #[test]
    fn non_edit_classes_are_always_unknown() {
        for class in [
            "RichEdit20W",
            "RICHEDIT50W",
            "ComboBox",
            "Chrome_RenderWidgetHostHWND",
            "ConsoleWindowClass",
            "Edit1",
            "EditX",
            "",
            " EDIT",
            "EDIT ",
        ] {
            // Ни наличие, ни отсутствие бита 0x20 не делают их распознанными.
            assert_eq!(
                classify_focus(Some(class), Some(ES_PASSWORD)),
                FocusSafety::Unknown,
                "{class}"
            );
            assert_eq!(
                classify_focus(Some(class), Some(0)),
                FocusSafety::Unknown,
                "{class}"
            );
            assert_eq!(
                classify_focus(Some(class), None),
                FocusSafety::Unknown,
                "{class}"
            );
        }
    }

    #[test]
    fn state_names() {
        assert_eq!(FocusSafety::Protected.as_str(), "Protected");
        assert_eq!(FocusSafety::StandardEdit.as_str(), "StandardEdit");
        assert_eq!(FocusSafety::Unknown.as_str(), "Unknown");
    }
}
