//! Отслеживание модификаторов клавиатуры по физическим событиям
//! ([`ModifierTracker`]).
//!
//! Чистая модель без Windows API: tracker получает [`RawKeyEvent`] и ведёт
//! раздельное состояние левых и правых Shift, Ctrl, Alt, Win и переключатель
//! CapsLock в виде существующего [`Modifiers`]. Модель ничего не выводит из
//! сочетаний: AltGr не определяется, Ctrl+Alt не объединяются, правый Alt не
//! соединяется с Ctrl, стороны не сливаются.
//!
//! # Состояния
//!
//! * [`ModifierState::Known`] — состояние достоверно, содержит [`Modifiers`];
//! * [`ModifierState::Uncertain`] — достоверным считать нельзя, данных нет:
//!   нельзя случайно использовать устаревшие значения.
//!
//! Начальное состояние — `Uncertain`. Из `Uncertain` в `Known` ведёт только
//! [`ModifierTracker::set_trusted_snapshot`]; никакие обычные события
//! достоверность не возвращают, а пока состояние `Uncertain`, события
//! игнорируются целиком (угадывать нечего). [`ModifierTracker::invalidate`]
//! переводит в `Uncertain` и стирает прежние значения.
//!
//! # Правила для `Known`
//!
//! Правила применяются по порядку.
//!
//! 1. Любое injected-событие (`injected` или `lower_il_injected`) — любой
//!    клавиши и любого направления — не применяется как физическое и
//!    переводит в `Uncertain`.
//! 2. Общие `VK_SHIFT`, `VK_CONTROL`, `VK_MENU` неоднозначны (сторона
//!    неизвестна) — `Uncertain`. Низкоуровневый hook сообщает стороны через
//!    `VK_LSHIFT`/`VK_RSHIFT` и т. д.
//! 3. Для известных модификаторов проверяется признак `extended`: левые
//!    Shift/Ctrl/Alt и CapsLock — без него, правые Ctrl/Alt и обе Win — с ним,
//!    правый Shift — без него. Несовпадение (например, «fake» Shift,
//!    вставляемый системой вокруг клавиш блока навигации) — `Uncertain`.
//!    Эти ожидания взяты из описания клавиатуры и на Windows не проверялись.
//! 4. Key-down модификатора выставляет «нажата» (идемпотентно: autorepeat
//!    ничего не ломает), key-up снимает. Key-up клавиши, которая в `Known`
//!    считается отпущенной, — потерянное нажатие, значит `Uncertain`.
//! 5. CapsLock: переключатель меняется только на первом key-down; повторные
//!    key-down при удерживаемой клавише его не меняют; key-up снимает только
//!    признак удержания. Key-up без удержания — `Uncertain`.
//! 6. Остальные клавиши состояние не меняют; `VK_PACKET` и `VK_PROCESSKEY`
//!    tracker не распознаёт как потерю достоверности — это обязанность
//!    будущего вызывающего кода (адаптера hook).
//!
//! Поле `alt_down` события и `LLKHF_ALTDOWN` не используются для сверки:
//! точная семантика бита на собственных событиях Alt на Windows не проверена.
//!
//! # Приватность
//!
//! `Debug` tracker-а, состояния и снимка не раскрывает значения.

use std::fmt;

use crate::key::{
    Modifiers, VK_CAPITAL, VK_CONTROL, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_MENU,
    VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SHIFT,
};
use crate::raw_key::RawKeyEvent;

/// Текущее знание о модификаторах.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ModifierState {
    /// Состояние достоверно.
    Known(Modifiers),
    /// Состояние нельзя считать достоверным.
    Uncertain,
}

impl fmt::Debug for ModifierState {
    /// Значения модификаторов скрыты.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Known(_) => "ModifierState::Known(..)",
            Self::Uncertain => "ModifierState::Uncertain",
        })
    }
}

/// Полный снимок от доверенного внешнего источника.
///
/// `caps_key_held` — удерживается ли физически клавиша CapsLock в момент
/// снимка: без неё первый autorepeat key-down удерживаемой клавиши ошибочно
/// переключил бы CapsLock. `Modifiers::caps_lock` — состояние переключателя.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct TrustedSnapshot {
    /// Удерживаемые стороны модификаторов и переключатель CapsLock.
    pub modifiers: Modifiers,
    /// Физическое удержание клавиши CapsLock.
    pub caps_key_held: bool,
}

impl fmt::Debug for TrustedSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TrustedSnapshot(..)")
    }
}

/// Клавиши, которые отслеживает tracker.
#[derive(Clone, Copy)]
enum Tracked {
    LeftShift,
    RightShift,
    LeftCtrl,
    RightCtrl,
    LeftAlt,
    RightAlt,
    LeftWin,
    RightWin,
    CapsLock,
}

impl Tracked {
    /// Классификация по `vkCode` и ожидаемый признак `extended`. `None` —
    /// клавиша не модификатор.
    fn from_vk(vk: usize) -> Option<(Self, bool)> {
        Some(match vk {
            VK_LSHIFT => (Self::LeftShift, false),
            VK_RSHIFT => (Self::RightShift, false),
            VK_LCONTROL => (Self::LeftCtrl, false),
            VK_RCONTROL => (Self::RightCtrl, true),
            VK_LMENU => (Self::LeftAlt, false),
            VK_RMENU => (Self::RightAlt, true),
            VK_LWIN => (Self::LeftWin, true),
            VK_RWIN => (Self::RightWin, true),
            VK_CAPITAL => (Self::CapsLock, false),
            _ => return None,
        })
    }
}

/// Отслеживание модификаторов по [`RawKeyEvent`]. Не выделяет память.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ModifierTracker {
    modifiers: Modifiers,
    caps_key_held: bool,
    known: bool,
}

impl ModifierTracker {
    /// Создаёт tracker в состоянии `Uncertain`.
    pub fn new() -> Self {
        Self {
            modifiers: Modifiers::default(),
            caps_key_held: false,
            known: false,
        }
    }

    /// Текущее состояние.
    pub fn state(&self) -> ModifierState {
        if self.known {
            ModifierState::Known(self.modifiers)
        } else {
            ModifierState::Uncertain
        }
    }

    /// `true`, если состояние достоверно.
    pub fn is_known(&self) -> bool {
        self.known
    }

    /// Достоверные модификаторы или `None` при `Uncertain`.
    pub fn modifiers(&self) -> Option<Modifiers> {
        self.known.then_some(self.modifiers)
    }

    /// Устанавливает полный снимок из доверенного источника и переводит
    /// tracker в `Known`. Прежние внутренние признаки полностью заменяются.
    pub fn set_trusted_snapshot(&mut self, snapshot: TrustedSnapshot) {
        self.modifiers = snapshot.modifiers;
        self.caps_key_held = snapshot.caps_key_held;
        self.known = true;
    }

    /// Переводит в `Uncertain` и стирает прежние значения.
    pub fn invalidate(&mut self) {
        self.modifiers = Modifiers::default();
        self.caps_key_held = false;
        self.known = false;
    }

    /// Обрабатывает событие и возвращает состояние после него. Подробные
    /// правила — в документации модуля. В `Uncertain` событие игнорируется.
    pub fn apply(&mut self, event: &RawKeyEvent) -> ModifierState {
        if self.known && !self.update(event) {
            self.invalidate();
        }
        self.state()
    }

    /// Применяет событие в состоянии `Known`; `false` — перейти в `Uncertain`.
    fn update(&mut self, event: &RawKeyEvent) -> bool {
        let flags = event.flags();
        if flags.injected || flags.lower_il_injected {
            return false;
        }
        let vk = usize::from(event.vk_code());
        if matches!(vk, VK_SHIFT | VK_CONTROL | VK_MENU) {
            return false;
        }
        let Some((key, expected_extended)) = Tracked::from_vk(vk) else {
            return true;
        };
        if flags.extended != expected_extended {
            return false;
        }
        let down = !event.is_key_up();
        match key {
            Tracked::CapsLock => {
                if down {
                    if !self.caps_key_held {
                        self.modifiers.caps_lock = !self.modifiers.caps_lock;
                        self.caps_key_held = true;
                    }
                    true
                } else {
                    let was_held = self.caps_key_held;
                    self.caps_key_held = false;
                    was_held
                }
            }
            _ => {
                let slot = self.slot(key);
                if !down && !*slot {
                    return false;
                }
                *slot = down;
                true
            }
        }
    }

    fn slot(&mut self, key: Tracked) -> &mut bool {
        match key {
            Tracked::LeftShift => &mut self.modifiers.left_shift,
            Tracked::RightShift => &mut self.modifiers.right_shift,
            Tracked::LeftCtrl => &mut self.modifiers.left_ctrl,
            Tracked::RightCtrl => &mut self.modifiers.right_ctrl,
            Tracked::LeftAlt => &mut self.modifiers.left_alt,
            Tracked::RightAlt => &mut self.modifiers.right_alt,
            Tracked::LeftWin => &mut self.modifiers.left_win,
            Tracked::RightWin => &mut self.modifiers.right_win,
            Tracked::CapsLock => &mut self.modifiers.caps_lock,
        }
    }
}

impl Default for ModifierTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for ModifierTracker {
    /// Только достоверность; значения скрыты.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ModifierTracker")
            .field("known", &self.known)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::raw_key::{LLKHF_EXTENDED, LLKHF_INJECTED, LLKHF_LOWER_IL_INJECTED, LLKHF_UP};

    /// Событие модификатора с ожидаемым `extended`.
    fn key(vk: usize, extended: bool, up: bool) -> RawKeyEvent {
        let mut flags = 0;
        if extended {
            flags |= LLKHF_EXTENDED;
        }
        if up {
            flags |= LLKHF_UP;
        }
        RawKeyEvent::from_hook_fields(vk as u32, 0x1D, flags).unwrap()
    }

    fn down(vk: usize, extended: bool) -> RawKeyEvent {
        key(vk, extended, false)
    }

    fn up(vk: usize, extended: bool) -> RawKeyEvent {
        key(vk, extended, true)
    }

    fn known_tracker() -> ModifierTracker {
        let mut tracker = ModifierTracker::new();
        tracker.set_trusted_snapshot(TrustedSnapshot {
            modifiers: Modifiers::default(),
            caps_key_held: false,
        });
        tracker
    }

    fn mods(tracker: &ModifierTracker) -> Modifiers {
        tracker.modifiers().expect("состояние должно быть Known")
    }

    /// (vk, extended, как поле меняется в `Modifiers`).
    type Side = (usize, bool, fn(&Modifiers) -> bool);

    const SIDES: [Side; 8] = [
        (VK_LSHIFT, false, |m| m.left_shift),
        (VK_RSHIFT, false, |m| m.right_shift),
        (VK_LCONTROL, false, |m| m.left_ctrl),
        (VK_RCONTROL, true, |m| m.right_ctrl),
        (VK_LMENU, false, |m| m.left_alt),
        (VK_RMENU, true, |m| m.right_alt),
        (VK_LWIN, true, |m| m.left_win),
        (VK_RWIN, true, |m| m.right_win),
    ];

    fn count_pressed(m: &Modifiers) -> usize {
        SIDES.iter().filter(|(_, _, get)| get(m)).count()
    }

    #[test]
    fn initial_state_is_uncertain() {
        let tracker = ModifierTracker::new();
        assert_eq!(tracker.state(), ModifierState::Uncertain);
        assert!(!tracker.is_known());
        assert_eq!(tracker.modifiers(), None);
        assert_eq!(ModifierTracker::default().state(), ModifierState::Uncertain);
    }

    #[test]
    fn snapshot_makes_state_known_and_keeps_all_sides() {
        let mut tracker = ModifierTracker::new();
        let modifiers = Modifiers {
            left_shift: true,
            right_ctrl: true,
            left_alt: true,
            right_win: true,
            caps_lock: true,
            ..Modifiers::default()
        };
        tracker.set_trusted_snapshot(TrustedSnapshot {
            modifiers,
            caps_key_held: false,
        });
        assert!(tracker.is_known());
        assert_eq!(tracker.state(), ModifierState::Known(modifiers));
        assert_eq!(tracker.modifiers(), Some(modifiers));
    }

    #[test]
    fn each_side_is_tracked_separately_with_press_and_release() {
        for (vk, extended, get) in SIDES {
            let mut tracker = known_tracker();
            tracker.apply(&down(vk, extended));
            let pressed = mods(&tracker);
            assert!(get(&pressed), "{vk:#X}");
            assert_eq!(
                count_pressed(&pressed),
                1,
                "{vk:#X}: другие стороны не меняются"
            );
            assert!(!pressed.caps_lock);
            tracker.apply(&up(vk, extended));
            assert_eq!(mods(&tracker), Modifiers::default(), "{vk:#X}");
            assert!(tracker.is_known());
        }
    }

    #[test]
    fn left_and_right_of_same_modifier_together() {
        for pair in [
            (VK_LSHIFT, false, VK_RSHIFT, false),
            (VK_LCONTROL, false, VK_RCONTROL, true),
            (VK_LMENU, false, VK_RMENU, true),
            (VK_LWIN, true, VK_RWIN, true),
        ] {
            let (l, le, r, re) = pair;
            let mut tracker = known_tracker();
            tracker.apply(&down(l, le));
            tracker.apply(&down(r, re));
            assert_eq!(count_pressed(&mods(&tracker)), 2);
            // Отпускание одной стороны не затрагивает другую.
            tracker.apply(&up(l, le));
            assert_eq!(count_pressed(&mods(&tracker)), 1);
            tracker.apply(&up(r, re));
            assert_eq!(mods(&tracker), Modifiers::default());
        }
    }

    #[test]
    fn autorepeat_of_modifier_keeps_state() {
        for (vk, extended, get) in SIDES {
            let mut tracker = known_tracker();
            for _ in 0..5 {
                tracker.apply(&down(vk, extended));
            }
            assert!(get(&mods(&tracker)));
            assert_eq!(count_pressed(&mods(&tracker)), 1);
            tracker.apply(&up(vk, extended));
            assert_eq!(mods(&tracker), Modifiers::default());
        }
    }

    #[test]
    fn capslock_toggles_on_first_key_down_only() {
        let mut tracker = known_tracker();
        tracker.apply(&down(VK_CAPITAL, false));
        assert!(mods(&tracker).caps_lock);
        tracker.apply(&up(VK_CAPITAL, false));
        assert!(mods(&tracker).caps_lock, "key-up не меняет переключатель");
        tracker.apply(&down(VK_CAPITAL, false));
        assert!(!mods(&tracker).caps_lock);
        tracker.apply(&up(VK_CAPITAL, false));
        assert!(!mods(&tracker).caps_lock);
    }

    #[test]
    fn capslock_autorepeat_does_not_toggle_again() {
        let mut tracker = known_tracker();
        for _ in 0..10 {
            tracker.apply(&down(VK_CAPITAL, false));
        }
        assert!(mods(&tracker).caps_lock);
        assert!(tracker.is_known());
        tracker.apply(&up(VK_CAPITAL, false));
        assert!(mods(&tracker).caps_lock);
    }

    #[test]
    fn capslock_key_up_does_not_toggle() {
        let mut tracker = ModifierTracker::new();
        tracker.set_trusted_snapshot(TrustedSnapshot {
            modifiers: Modifiers {
                caps_lock: true,
                ..Modifiers::default()
            },
            caps_key_held: true,
        });
        tracker.apply(&up(VK_CAPITAL, false));
        assert!(mods(&tracker).caps_lock);
        assert!(tracker.is_known());
    }

    #[test]
    fn snapshot_with_held_capslock_key_ignores_its_autorepeat() {
        let mut tracker = ModifierTracker::new();
        tracker.set_trusted_snapshot(TrustedSnapshot {
            modifiers: Modifiers {
                caps_lock: true,
                ..Modifiers::default()
            },
            caps_key_held: true,
        });
        tracker.apply(&down(VK_CAPITAL, false));
        assert!(mods(&tracker).caps_lock);
        tracker.apply(&up(VK_CAPITAL, false));
        tracker.apply(&down(VK_CAPITAL, false));
        assert!(!mods(&tracker).caps_lock);
    }

    #[test]
    fn capslock_is_part_of_known_snapshot_with_other_modifiers() {
        let mut tracker = known_tracker();
        tracker.apply(&down(VK_LSHIFT, false));
        tracker.apply(&down(VK_CAPITAL, false));
        let m = mods(&tracker);
        assert!(m.left_shift && m.caps_lock);
    }

    #[test]
    fn capslock_after_invalidate_and_new_snapshot() {
        let mut tracker = known_tracker();
        tracker.apply(&down(VK_CAPITAL, false));
        assert!(mods(&tracker).caps_lock);
        tracker.invalidate();
        assert_eq!(tracker.state(), ModifierState::Uncertain);

        // В Uncertain отпускание игнорируется; старый caps_key_held не течёт.
        assert_eq!(
            tracker.apply(&up(VK_CAPITAL, false)),
            ModifierState::Uncertain
        );
        tracker.set_trusted_snapshot(TrustedSnapshot {
            modifiers: Modifiers {
                caps_lock: true,
                ..Modifiers::default()
            },
            caps_key_held: false,
        });
        assert!(mods(&tracker).caps_lock);
        tracker.apply(&down(VK_CAPITAL, false));
        assert!(!mods(&tracker).caps_lock);
        assert!(tracker.is_known());

        // Новый снимок с удерживаемым CapsLock: повторный Down не переключает.
        tracker.invalidate();
        assert_eq!(tracker.state(), ModifierState::Uncertain);
        tracker.set_trusted_snapshot(TrustedSnapshot {
            modifiers: Modifiers {
                caps_lock: true,
                ..Modifiers::default()
            },
            caps_key_held: true,
        });
        tracker.apply(&down(VK_CAPITAL, false));
        assert!(mods(&tracker).caps_lock);
        tracker.apply(&up(VK_CAPITAL, false));
        assert!(tracker.is_known());
        tracker.apply(&down(VK_CAPITAL, false));
        assert!(!mods(&tracker).caps_lock);
    }

    #[test]
    fn injected_events_make_state_uncertain() {
        let injected =
            RawKeyEvent::from_hook_fields(VK_LSHIFT as u32, 0x2A, LLKHF_INJECTED).unwrap();
        let lower = RawKeyEvent::from_hook_fields(
            VK_LSHIFT as u32,
            0x2A,
            LLKHF_INJECTED | LLKHF_LOWER_IL_INJECTED,
        )
        .unwrap();
        let injected_plain_key =
            RawKeyEvent::from_hook_fields(0x41, 0x1E, LLKHF_INJECTED | LLKHF_UP).unwrap();
        for event in [injected, lower, injected_plain_key] {
            let mut tracker = known_tracker();
            assert_eq!(tracker.apply(&event), ModifierState::Uncertain);
            assert!(!tracker.is_known());
            assert_eq!(tracker.modifiers(), None);
        }
    }

    #[test]
    fn injected_modifier_is_not_applied_as_physical() {
        let mut tracker = known_tracker();
        tracker.apply(&down(VK_LSHIFT, false));
        let injected_up =
            RawKeyEvent::from_hook_fields(VK_LSHIFT as u32, 0x2A, LLKHF_INJECTED | LLKHF_UP)
                .unwrap();
        tracker.apply(&injected_up);
        assert!(!tracker.is_known());
        // Данных прежнего состояния не осталось.
        assert_eq!(tracker, {
            let mut t = ModifierTracker::new();
            t.invalidate();
            t
        });
    }

    #[test]
    fn injected_modifier_down_and_up_invalidate_without_changing_state() {
        for (vk, _, _) in SIDES {
            for injected_flags in [LLKHF_INJECTED, LLKHF_INJECTED | LLKHF_LOWER_IL_INJECTED] {
                for is_up in [false, true] {
                    let mut tracker = ModifierTracker::new();
                    tracker.set_trusted_snapshot(TrustedSnapshot {
                        modifiers: Modifiers {
                            left_shift: true,
                            right_ctrl: true,
                            caps_lock: true,
                            ..Modifiers::default()
                        },
                        caps_key_held: true,
                    });
                    let mut flags = injected_flags;
                    if is_up {
                        flags |= LLKHF_UP;
                    }
                    let event = RawKeyEvent::from_hook_fields(vk as u32, 0x1E, flags).unwrap();
                    assert_eq!(
                        tracker.apply(&event),
                        ModifierState::Uncertain,
                        "{vk:#X} {flags:#X}"
                    );
                    assert_eq!(tracker.modifiers(), None);
                    // Прежние значения и caps_key_held стёрты полностью.
                    assert_eq!(tracker, {
                        let mut fresh = ModifierTracker::new();
                        fresh.invalidate();
                        fresh
                    });
                }
            }
        }
    }

    #[test]
    fn known_uncertain_transitions_require_explicit_snapshot() {
        let mut tracker = known_tracker();
        tracker.apply(&down(VK_LSHIFT, false));
        tracker.apply(&down(VK_CAPITAL, false));
        let before_invalidation = mods(&tracker);
        assert_eq!(
            tracker.apply(&down(VK_SHIFT, false)),
            ModifierState::Uncertain
        );
        assert_eq!(tracker.modifiers(), None);

        for event in [
            up(VK_LSHIFT, false),
            up(VK_CAPITAL, false),
            down(VK_RSHIFT, false),
            RawKeyEvent::from_hook_fields(0x41, 0x1E, LLKHF_INJECTED).unwrap(),
        ] {
            assert_eq!(tracker.apply(&event), ModifierState::Uncertain);
            assert_eq!(tracker.state(), ModifierState::Uncertain);
        }

        let replacement = Modifiers {
            right_alt: true,
            caps_lock: true,
            ..Modifiers::default()
        };
        tracker.set_trusted_snapshot(TrustedSnapshot {
            modifiers: replacement,
            caps_key_held: true,
        });
        assert_eq!(tracker.state(), ModifierState::Known(replacement));
        assert_ne!(replacement, before_invalidation);

        tracker.invalidate();
        tracker.invalidate();
        assert_eq!(tracker.state(), ModifierState::Uncertain);
        assert_eq!(tracker.modifiers(), None);
        tracker.set_trusted_snapshot(TrustedSnapshot {
            modifiers: Modifiers::default(),
            caps_key_held: false,
        });
        assert_eq!(mods(&tracker), Modifiers::default());
        tracker.apply(&down(VK_CAPITAL, false));
        assert!(mods(&tracker).caps_lock);
    }

    #[test]
    fn ordinary_events_do_not_restore_known() {
        let mut tracker = known_tracker();
        tracker.invalidate();
        for event in [
            down(VK_LSHIFT, false),
            up(VK_LSHIFT, false),
            down(VK_CAPITAL, false),
            RawKeyEvent::from_hook_fields(0x41, 0x1E, 0).unwrap(),
        ] {
            assert_eq!(tracker.apply(&event), ModifierState::Uncertain);
        }
        assert!(!tracker.is_known());
        assert_eq!(tracker.modifiers(), None);
    }

    #[test]
    fn events_while_uncertain_leave_no_trace_in_next_snapshot() {
        let mut tracker = ModifierTracker::new();
        tracker.apply(&down(VK_LSHIFT, false));
        tracker.apply(&down(VK_CAPITAL, false));
        tracker.set_trusted_snapshot(TrustedSnapshot {
            modifiers: Modifiers::default(),
            caps_key_held: false,
        });
        assert_eq!(mods(&tracker), Modifiers::default());
        // Autorepeat CapsLock после снимка: признак удержания не «унаследован».
        tracker.apply(&down(VK_CAPITAL, false));
        assert!(mods(&tracker).caps_lock);
    }

    #[test]
    fn explicit_snapshot_restores_known_after_uncertain() {
        let mut tracker = known_tracker();
        tracker.invalidate();
        let snapshot = Modifiers {
            right_shift: true,
            ..Modifiers::default()
        };
        tracker.set_trusted_snapshot(TrustedSnapshot {
            modifiers: snapshot,
            caps_key_held: false,
        });
        assert_eq!(tracker.state(), ModifierState::Known(snapshot));
        tracker.apply(&up(VK_RSHIFT, false));
        assert_eq!(mods(&tracker), Modifiers::default());
    }

    #[test]
    fn invalidate_resets_certainty_and_clears_values() {
        let mut tracker = known_tracker();
        tracker.apply(&down(VK_LCONTROL, false));
        tracker.invalidate();
        assert_eq!(tracker.state(), ModifierState::Uncertain);
        tracker.set_trusted_snapshot(TrustedSnapshot {
            modifiers: Modifiers::default(),
            caps_key_held: false,
        });
        assert_eq!(mods(&tracker), Modifiers::default());
    }

    #[test]
    fn ctrl_and_alt_are_never_merged_into_altgr() {
        let mut tracker = known_tracker();
        tracker.apply(&down(VK_LCONTROL, false));
        tracker.apply(&down(VK_LMENU, false));
        let m = mods(&tracker);
        assert!(m.left_ctrl && m.left_alt);
        assert!(!m.right_ctrl && !m.right_alt);

        let mut tracker = known_tracker();
        tracker.apply(&down(VK_LCONTROL, false));
        tracker.apply(&down(VK_RMENU, true));
        let m = mods(&tracker);
        assert!(m.left_ctrl && m.right_alt);
        assert!(!m.right_ctrl && !m.left_alt, "стороны не подменяются");
        assert_eq!(count_pressed(&m), 2);
        assert!(tracker.is_known());
    }

    #[test]
    fn generic_vk_codes_are_ambiguous() {
        for vk in [VK_SHIFT, VK_CONTROL, VK_MENU] {
            for event in [down(vk, false), up(vk, false)] {
                let mut tracker = known_tracker();
                assert_eq!(tracker.apply(&event), ModifierState::Uncertain, "{vk:#X}");
            }
        }
    }

    #[test]
    fn unexpected_extended_flag_is_uncertain() {
        // Например, «fake» Shift с признаком extended.
        for (vk, extended, _) in SIDES {
            let mut tracker = known_tracker();
            tracker.apply(&down(vk, !extended));
            assert!(!tracker.is_known(), "{vk:#X}");
        }
        let mut tracker = known_tracker();
        tracker.apply(&down(VK_CAPITAL, true));
        assert!(!tracker.is_known());
    }

    #[test]
    fn key_up_of_released_modifier_is_uncertain() {
        for (vk, extended, _) in SIDES {
            let mut tracker = known_tracker();
            tracker.apply(&up(vk, extended));
            assert!(!tracker.is_known(), "{vk:#X}");
        }
        let mut tracker = known_tracker();
        tracker.apply(&up(VK_CAPITAL, false));
        assert!(!tracker.is_known());
    }

    #[test]
    fn repeated_key_up_after_release_is_uncertain() {
        for (vk, extended, _) in SIDES {
            let mut tracker = known_tracker();
            tracker.apply(&down(vk, extended));
            tracker.apply(&up(vk, extended));
            assert!(tracker.is_known());
            assert_eq!(mods(&tracker), Modifiers::default());
            assert_eq!(
                tracker.apply(&up(vk, extended)),
                ModifierState::Uncertain,
                "{vk:#X}"
            );
            assert_eq!(tracker.modifiers(), None);
        }
        let mut tracker = known_tracker();
        tracker.apply(&down(VK_CAPITAL, false));
        tracker.apply(&up(VK_CAPITAL, false));
        assert!(mods(&tracker).caps_lock);
        assert_eq!(
            tracker.apply(&up(VK_CAPITAL, false)),
            ModifierState::Uncertain
        );
        assert_eq!(tracker.modifiers(), None);
    }

    #[test]
    fn non_modifier_events_do_not_change_state() {
        let mut tracker = known_tracker();
        tracker.apply(&down(VK_LSHIFT, false));
        let before = tracker.state();
        for vk in [0x41u32, 0x20, 0x0D, 0x70, 0x5D, 0x90, 0xE7, 0xE5] {
            for flags in [0, LLKHF_UP, LLKHF_EXTENDED] {
                let event = RawKeyEvent::from_hook_fields(vk, 0x1E, flags).unwrap();
                assert_eq!(tracker.apply(&event), before, "{vk:#X}");
            }
        }
    }

    #[test]
    fn vk_packet_and_processkey_do_not_change_state_or_restore_known() {
        for vk in [0xE7u32, 0xE5] {
            for flags in [0, LLKHF_UP, LLKHF_EXTENDED, LLKHF_EXTENDED | LLKHF_UP] {
                let event = RawKeyEvent::from_hook_fields(vk, 0x1E, flags).unwrap();
                let mut tracker = known_tracker();
                tracker.apply(&down(VK_LCONTROL, false));
                let before = tracker.state();
                assert_eq!(tracker.apply(&event), before, "{vk:#X} {flags:#X}");
                assert!(tracker.is_known());

                let mut uncertain = ModifierTracker::new();
                assert_eq!(uncertain.apply(&event), ModifierState::Uncertain);
                assert_eq!(uncertain.modifiers(), None);
            }
        }
    }

    #[test]
    fn typical_shifted_typing_sequence() {
        let mut tracker = known_tracker();
        tracker.apply(&down(VK_LSHIFT, false));
        let a = RawKeyEvent::from_hook_fields(0x41, 0x1E, 0).unwrap();
        assert!(matches!(
            tracker.apply(&a),
            ModifierState::Known(m) if m.left_shift
        ));
        tracker.apply(&up(VK_LSHIFT, false));
        assert!(matches!(
            tracker.apply(&a),
            ModifierState::Known(m) if m == Modifiers::default()
        ));
    }

    #[test]
    fn debug_does_not_reveal_values() {
        let mut tracker = known_tracker();
        tracker.apply(&down(VK_LSHIFT, false));
        tracker.apply(&down(VK_CAPITAL, false));
        for rendered in [
            format!("{tracker:?}"),
            format!("{:?}", tracker.state()),
            format!(
                "{:?}",
                TrustedSnapshot {
                    modifiers: Modifiers::default(),
                    caps_key_held: true,
                }
            ),
        ] {
            assert!(!rendered.contains("left_shift") && !rendered.contains("caps"));
        }
        assert_eq!(format!("{:?}", tracker.state()), "ModifierState::Known(..)");
        assert_eq!(
            format!("{:?}", ModifierState::Uncertain),
            "ModifierState::Uncertain"
        );
    }
}
