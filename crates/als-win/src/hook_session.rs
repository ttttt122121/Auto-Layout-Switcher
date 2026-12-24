//! Общий шлюз жизненного цикла сессии низкоуровневого hook.
//!
//! Шлюз не знает о конкретном callback или типе hook-процедуры. Он гарантирует,
//! что в процессе одновременно существует не более одной сессии hook, и
//! переводит состояние `Idle -> Running`, а после подтверждённого снятия
//! hook — `Running -> Idle`. Ошибка снятия переводит шлюз в необратимое
//! состояние `Poisoned`: новая сессия в этом процессе уже не разрешается.

use std::sync::atomic::{AtomicU8, Ordering};

const IDLE: u8 = 0;
const RUNNING: u8 = 1;
const POISONED: u8 = 2;

/// Состояние шлюза (доступно для проверок в тестах).
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HookSessionState {
    Idle,
    Running,
    Poisoned,
}

/// Причина отказа в начале новой hook-сессии.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HookSessionError {
    /// Другая сессия уже выполняется.
    AlreadyRunning,
    /// Предыдущее снятие hook завершилось ошибкой.
    Poisoned,
}

/// Процессный шлюз жизненного цикла hook-сессий.
pub(crate) struct HookSessionGate {
    state: AtomicU8,
}

/// Единственный общий шлюз для всех hook-сессий процесса.
pub(crate) static HOOK_SESSION_GATE: HookSessionGate = HookSessionGate::new();

impl HookSessionGate {
    pub(crate) const fn new() -> Self {
        Self {
            state: AtomicU8::new(IDLE),
        }
    }

    /// Пытается начать сессию: `Idle -> Running`.
    pub(crate) fn try_acquire(&self) -> Result<HookSession<'_>, HookSessionError> {
        match self
            .state
            .compare_exchange(IDLE, RUNNING, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => Ok(HookSession {
                gate: self,
                armed: true,
            }),
            Err(actual) if actual == POISONED => Err(HookSessionError::Poisoned),
            Err(_) => Err(HookSessionError::AlreadyRunning),
        }
    }

    #[cfg(test)]
    pub(crate) fn state(&self) -> HookSessionState {
        match self.state.load(Ordering::Acquire) {
            IDLE => HookSessionState::Idle,
            RUNNING => HookSessionState::Running,
            _ => HookSessionState::Poisoned,
        }
    }
}

/// Подтверждение права на активную hook-сессию.
///
/// Токен освобождает шлюз только явным вызовом после подтверждённого снятия
/// hook. Если токен уничтожается без подтверждения, шлюз не освобождается, а
/// переводится в `Poisoned` (fail-closed).
pub(crate) struct HookSession<'a> {
    gate: &'a HookSessionGate,
    armed: bool,
}

impl HookSession<'_> {
    /// Снимает сессию после успешного `UnhookWindowsHookEx` и завершения
    /// snapshot/lifecycle: `Running -> Idle`.
    pub(crate) fn finish_after_snapshot(mut self) {
        let _ =
            self.gate
                .state
                .compare_exchange(RUNNING, IDLE, Ordering::AcqRel, Ordering::Acquire);
        self.armed = false;
    }

    /// Фиксирует аварийное завершение сессии: `Running -> Poisoned` без возврата.
    pub(crate) fn poison(mut self) {
        let _ = self.gate.state.compare_exchange(
            RUNNING,
            POISONED,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        self.armed = false;
    }

    /// Отменяет сессию, если `SetWindowsHookExW` не установил hook.
    ///
    /// Вызывать разрешено только при подтверждённом отсутствии установленного
    /// hook; в этом случае `Running -> Idle` безопасно.
    pub(crate) fn cancel_before_hook_installed(mut self) {
        let _ =
            self.gate
                .state
                .compare_exchange(RUNNING, IDLE, Ordering::AcqRel, Ordering::Acquire);
        self.armed = false;
    }
}

impl Drop for HookSession<'_> {
    fn drop(&mut self) {
        if self.armed {
            // Снятие hook не подтверждено: освобождать шлюз нельзя.
            let _ = self.gate.state.compare_exchange(
                RUNNING,
                POISONED,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_moves_to_running_and_rejects_concurrent_session() {
        let gate = HookSessionGate::new();
        assert_eq!(gate.state(), HookSessionState::Idle);

        let session = gate.try_acquire().expect("первая сессия должна начаться");
        assert_eq!(gate.state(), HookSessionState::Running);

        assert!(matches!(
            gate.try_acquire(),
            Err(HookSessionError::AlreadyRunning)
        ));
        assert_eq!(gate.state(), HookSessionState::Running);

        session.finish_after_snapshot();
        assert_eq!(gate.state(), HookSessionState::Idle);
    }

    #[test]
    fn successful_unhook_returns_gate_to_idle_for_next_session() {
        let gate = HookSessionGate::new();
        let first = gate.try_acquire().expect("первая сессия");
        first.finish_after_snapshot();
        assert_eq!(gate.state(), HookSessionState::Idle);

        let second = gate.try_acquire().expect("новая сессия после Idle");
        assert_eq!(gate.state(), HookSessionState::Running);
        second.finish_after_snapshot();
        assert_eq!(gate.state(), HookSessionState::Idle);
    }

    #[test]
    fn failed_unhook_poisoned_state_rejects_new_sessions() {
        let gate = HookSessionGate::new();
        let session = gate.try_acquire().expect("сессия");
        session.poison();

        assert_eq!(gate.state(), HookSessionState::Poisoned);
        assert!(matches!(
            gate.try_acquire(),
            Err(HookSessionError::Poisoned)
        ));
        assert_eq!(gate.state(), HookSessionState::Poisoned);
    }

    #[test]
    fn dropping_unconfirmed_session_poisons_instead_of_releasing() {
        let gate = HookSessionGate::new();
        {
            let _session = gate.try_acquire().expect("сессия");
            assert_eq!(gate.state(), HookSessionState::Running);
        }

        assert_eq!(gate.state(), HookSessionState::Poisoned);
        assert!(matches!(
            gate.try_acquire(),
            Err(HookSessionError::Poisoned)
        ));
    }

    #[test]
    fn failed_install_cancels_session_back_to_idle() {
        let gate = HookSessionGate::new();
        let session = gate.try_acquire().expect("сессия");
        session.cancel_before_hook_installed();

        assert_eq!(gate.state(), HookSessionState::Idle);
        assert!(gate.try_acquire().is_ok());
    }
}
