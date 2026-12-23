//! Независимое от Windows ядро Auto Layout Switcher.
//!
//! На этапе 0 содержит только чистую логику, нужную диагностической
//! программе: разбор HKL, проверку scan code, построение состояния
//! клавиатуры и трактовку результата `ToUnicodeEx`. На этапе 2 добавлена
//! классификация элемента с фокусом по классу и стилю окна.

#![forbid(unsafe_code)]

pub mod focus;
pub mod hkl;
pub mod key;
pub mod translate;
