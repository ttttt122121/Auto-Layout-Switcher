//! Независимое от Windows ядро Auto Layout Switcher.
//!
//! На этапе 0 содержит только чистую логику, нужную диагностической
//! программе: разбор HKL, проверку scan code, построение состояния
//! клавиатуры и трактовку результата `ToUnicodeEx`.

#![forbid(unsafe_code)]

pub mod hkl;
pub mod key;
pub mod translate;
