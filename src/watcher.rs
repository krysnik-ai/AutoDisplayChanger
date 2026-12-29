//! UI-independent coordinator. The application must schedule `tick` and call `shutdown` on exit.
use crate::profiles::{
    select_rule, validate_rules, DisplayBackend, Engine, Mode, Rule, TransitionError, Window,
};
use std::fmt;
use std::time::{Duration, Instant};

#[derive(Debug)]
pub struct WindowSnapshot {
    pub windows: Vec<Window>,
    /// False if at least one visible window process could not be identified.
    pub complete: bool,
    /// True when the foreground window's process was identified or is this application.
    pub foreground_complete: bool,
}
pub trait WindowSource {
    type Error: fmt::Display;
    fn windows(&mut self) -> Result<WindowSnapshot, Self::Error>;
}

#[derive(Debug)]
pub enum WatchError<D, W> {
    Display(TransitionError<D>),
    Windows(W),
    InvalidRules(&'static str),
}
impl<D: fmt::Display, W: fmt::Display> fmt::Display for WatchError<D, W> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Display(e) => write!(f, "{e}"),
            Self::Windows(e) => write!(f, "window enumeration failed: {e}"),
            Self::InvalidRules(e) => write!(f, "invalid profiles: {e}"),
        }
    }
}

pub struct Watcher<B: DisplayBackend, W: WindowSource> {
    engine: Engine<B>,
    windows: W,
    enabled: bool,
    restore_on_focus_loss: bool,
    restore_on_minimize: bool,
    rules: Vec<Rule>,
    manual_override: Option<Rule>,
}
impl<B: DisplayBackend, W: WindowSource> Watcher<B, W> {
    pub fn new(backend: B, windows: W, debounce: Duration) -> Self {
        Self {
            engine: Engine::new(backend, debounce),
            windows,
            enabled: false,
            restore_on_focus_loss: false,
            restore_on_minimize: true,
            rules: Vec::new(),
            manual_override: None,
        }
    }
    pub fn update_rules(
        &mut self,
        enabled: bool,
        rules: Vec<Rule>,
    ) -> Result<(), WatchError<B::Error, W::Error>> {
        validate_rules(&rules).map_err(WatchError::InvalidRules)?;
        self.enabled = enabled;
        self.rules = rules;
        if !enabled || !self.rules.iter().any(|rule| rule.enabled) {
            self.engine.restore_all().map_err(WatchError::Display)?;
            self.manual_override = None;
        }
        Ok(())
    }
    pub fn set_restore_on_focus_loss(&mut self, enabled: bool) {
        if self.restore_on_focus_loss != enabled {
            self.engine.cancel_pending();
            self.restore_on_focus_loss = enabled;
        }
    }
    pub fn set_restore_on_minimize(&mut self, enabled: bool) {
        if self.restore_on_minimize != enabled {
            self.engine.cancel_pending();
            self.restore_on_minimize = enabled;
        }
    }
    pub fn tick(&mut self, now: Instant) -> Result<(), WatchError<B::Error, W::Error>> {
        if !self.enabled || !self.rules.iter().any(|rule| rule.enabled) {
            self.engine.restore_all().map_err(WatchError::Display)?;
            self.manual_override = None;
            return Ok(());
        }
        let snapshot = match self.windows.windows() {
            Ok(snapshot) => snapshot,
            Err(error) => {
                // An unknown interval must not count towards the stability debounce.
                self.engine.cancel_pending();
                return Err(WatchError::Windows(error));
            }
        };
        let active = self.engine.active().map(|r| r.executable.as_str());
        let visible: Vec<_> = snapshot
            .windows
            .iter()
            .filter(|w| !w.minimized)
            .cloned()
            .collect();
        let focused: Vec<_> = visible.iter().filter(|w| w.foreground).cloned().collect();
        let candidates = if self.restore_on_focus_loss {
            &focused
        } else {
            &visible
        };
        let mut rule = select_rule(&self.rules, candidates, active);
        // When disabled, retain only an already-active profile whose window is minimized.
        // A different visible profile always takes priority. Focus-loss restoration overrides this option.
        if rule.is_none() && !self.restore_on_focus_loss && !self.restore_on_minimize {
            let minimized: Vec<_> = snapshot
                .windows
                .iter()
                .filter(|w| w.minimized)
                .cloned()
                .collect();
            let matching = select_rule(&self.rules, &minimized, active);
            rule = matching.filter(|r| self.engine.active() == Some(*r));
        }
        let complete = if self.restore_on_focus_loss {
            snapshot.foreground_complete
        } else {
            snapshot.complete
        };
        if rule.is_none() && !complete {
            // Transient unknown processes are common. Keep the current mode and baseline,
            // restart debounce, and wait for a conclusive snapshot instead of a modal error.
            self.engine.cancel_pending();
            return Ok(());
        }
        if rule.is_some() && rule == self.manual_override.as_ref() {
            // Keep the manual choice while the same profile remains selected, but forget
            // brief competing candidates so debounce starts afresh on a real transition.
            self.engine.cancel_pending();
            return Ok(());
        }
        self.engine
            .observe(rule, now)
            .map_err(WatchError::Display)?;
        if self.manual_override.is_some() && self.engine.active() != self.manual_override.as_ref() {
            self.manual_override = None;
        }
        Ok(())
    }
    /// Applies immediately. An override on the active profile's display lasts until
    /// that profile changes; the automatic profile's original baseline is retained.
    pub fn apply_manual(&mut self, display: &str, mode: &Mode) -> Result<(), String> {
        // Before manual changes, finish an abandoned/disabled profile restoration.
        if (!self.enabled || self.engine.active().is_none()) && self.engine.pending_restores() != 0
        {
            self.engine.restore_all().map_err(|e| e.to_string())?;
            self.manual_override = None;
        }
        if display.trim().is_empty() || !mode.valid() {
            return Err("Недопустимый дисплей или режим".into());
        }
        let backend = self.engine.backend_mut();
        let original = backend
            .capture_baseline(display)
            .map_err(|e| e.to_string())?;
        if let Err(error) = backend.apply_mode(display, mode) {
            return match backend.restore_baseline(display, &original) {
                Ok(()) => Err(format!("Не удалось применить режим: {error}; выполнена попытка восстановления")),
                Err(restore) => Err(format!("Не удалось применить режим: {error}; восстановление тоже не удалось: {restore}")),
            };
        }
        if let Some(active) = self.engine.active().filter(|r| r.display_id == display) {
            self.manual_override = Some(active.clone());
            self.engine.cancel_pending();
        }
        Ok(())
    }
    pub fn shutdown(&mut self) -> Result<(), String> {
        self.enabled = false;
        self.engine.restore_all().map_err(|e| e.to_string())?;
        self.manual_override = None;
        Ok(())
    }
    pub fn engine(&self) -> &Engine<B> {
        &self.engine
    }
}

#[cfg(windows)]
pub struct WindowsWindowSource;
#[cfg(windows)]
impl WindowSource for WindowsWindowSource {
    type Error = windows::core::Error;
    fn windows(&mut self) -> Result<WindowSnapshot, Self::Error> {
        crate::windows_watcher::visible_windows()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profiles::{Executable, Mode};
    use std::collections::VecDeque;

    struct Display {
        mode: Mode,
        changes: usize,
    }
    impl DisplayBackend for Display {
        type Error = &'static str;
        fn current_mode(&mut self, _: &str) -> Result<Mode, Self::Error> {
            Ok(self.mode.clone())
        }
        fn apply_mode(&mut self, _: &str, mode: &Mode) -> Result<(), Self::Error> {
            self.mode = mode.clone();
            self.changes += 1;
            Ok(())
        }
    }
    struct Source(VecDeque<Result<Vec<Window>, &'static str>>);
    impl WindowSource for Source {
        type Error = &'static str;
        fn windows(&mut self) -> Result<WindowSnapshot, Self::Error> {
            self.0
                .pop_front()
                .unwrap_or(Err("no snapshot"))
                .map(|windows| WindowSnapshot {
                    windows,
                    complete: true,
                    foreground_complete: true,
                })
        }
    }
    fn mode(width: u32) -> Mode {
        Mode {
            width,
            height: 720,
            refresh_num: 60,
            refresh_den: 1,
        }
    }
    #[test]
    fn focus_policy_restores_on_unmatched_focus_and_resumes() {
        let w = |focused| Window {
            executable: Executable::Path(r"C:\app.exe".into()),
            foreground: focused,
            minimized: false,
        };
        let rule = Rule {
            executable: r"C:\app.exe".into(),
            display_id: "screen".into(),
            mode: mode(1280),
            enabled: true,
        };
        let mut watcher = Watcher::new(
            Display {
                mode: mode(1920),
                changes: 0,
            },
            Source(VecDeque::from([
                Ok(vec![w(true)]),
                Ok(vec![w(false)]),
                Ok(vec![w(true)]),
                Ok(vec![w(false)]),
            ])),
            Duration::ZERO,
        );
        assert!(watcher.update_rules(true, vec![rule]).is_ok());
        watcher.set_restore_on_focus_loss(true);
        assert!(watcher.tick(Instant::now()).is_ok());
        assert_eq!(watcher.engine().backend().mode, mode(1280));
        assert!(watcher.tick(Instant::now()).is_ok());
        assert_eq!(watcher.engine().backend().mode, mode(1920));
        assert!(watcher.tick(Instant::now()).is_ok());
        assert_eq!(watcher.engine().backend().mode, mode(1280));
        watcher.set_restore_on_focus_loss(false);
        assert!(watcher.tick(Instant::now()).is_ok());
        assert_eq!(watcher.engine().backend().mode, mode(1280));
    }
    #[test]
    fn unreadable_foreground_never_triggers_restoration() {
        struct Partial(VecDeque<WindowSnapshot>);
        impl WindowSource for Partial {
            type Error = &'static str;
            fn windows(&mut self) -> Result<WindowSnapshot, Self::Error> {
                self.0.pop_front().ok_or("missing")
            }
        }
        let window = Window {
            executable: Executable::Path(r"C:\app.exe".into()),
            foreground: true,
            minimized: false,
        };
        let mut watcher = Watcher::new(
            Display {
                mode: mode(1920),
                changes: 0,
            },
            Partial(VecDeque::from([
                WindowSnapshot {
                    windows: vec![window],
                    complete: true,
                    foreground_complete: true,
                },
                WindowSnapshot {
                    windows: vec![],
                    complete: false,
                    foreground_complete: false,
                },
            ])),
            Duration::ZERO,
        );
        let rule = Rule {
            executable: r"C:\app.exe".into(),
            display_id: "screen".into(),
            mode: mode(1280),
            enabled: true,
        };
        assert!(watcher.update_rules(true, vec![rule]).is_ok());
        watcher.set_restore_on_focus_loss(true);
        assert!(watcher.tick(Instant::now()).is_ok());
        assert!(watcher.tick(Instant::now()).is_ok());
        assert_eq!(watcher.engine().backend().mode, mode(1280));
    }
    #[test]
    fn enumeration_error_never_means_all_windows_closed() {
        let before = mode(1920);
        let wanted = mode(1280);
        let window = Window {
            executable: Executable::Path(r"C:\app.exe".to_owned()),
            foreground: true,
            minimized: false,
        };
        let source = Source(VecDeque::from([
            Ok(vec![window]),
            Err("access failure"),
            Ok(vec![]),
        ]));
        let mut watcher = Watcher::new(
            Display {
                mode: before.clone(),
                changes: 0,
            },
            source,
            Duration::ZERO,
        );
        let rule = Rule {
            executable: r"C:\app.exe".into(),
            display_id: "screen".into(),
            mode: wanted.clone(),
            enabled: true,
        };
        assert!(watcher.update_rules(true, vec![rule]).is_ok());
        assert!(watcher.tick(Instant::now()).is_ok());
        assert_eq!(watcher.engine().backend().mode, wanted);
        assert!(watcher.tick(Instant::now()).is_err());
        assert_eq!(watcher.engine().backend().mode, wanted);
        assert!(watcher.tick(Instant::now()).is_ok());
        assert_eq!(watcher.engine().backend().mode, before);
        assert_eq!(watcher.engine().backend().changes, 2);
    }
    #[test]
    fn manual_while_enabled_without_active_profile_becomes_baseline() {
        let manual = mode(1600);
        let window = Window {
            executable: Executable::Path(r"C:\app.exe".into()),
            foreground: true,
            minimized: false,
        };
        let mut watcher = Watcher::new(
            Display {
                mode: mode(1920),
                changes: 0,
            },
            Source(VecDeque::from([Ok(vec![window]), Ok(vec![])])),
            Duration::ZERO,
        );
        let rule = Rule {
            executable: r"C:\app.exe".into(),
            display_id: "screen".into(),
            mode: mode(1280),
            enabled: true,
        };
        assert!(watcher.update_rules(true, vec![rule]).is_ok());
        assert!(watcher.apply_manual("screen", &manual).is_ok());
        assert!(watcher.tick(Instant::now()).is_ok());
        assert_eq!(watcher.engine().backend().mode, mode(1280));
        assert!(watcher.tick(Instant::now()).is_ok());
        assert_eq!(watcher.engine().backend().mode, manual);
    }
    #[test]
    fn manual_override_stays_until_profile_changes_then_restores_original() {
        let window = |path: &str| Window {
            executable: Executable::Path(path.into()),
            foreground: true,
            minimized: false,
        };
        let a = Rule {
            executable: r"C:\a.exe".into(),
            display_id: "screen".into(),
            mode: mode(1280),
            enabled: true,
        };
        let b = Rule {
            executable: r"C:\b.exe".into(),
            display_id: "screen".into(),
            mode: mode(1024),
            enabled: true,
        };
        let mut watcher = Watcher::new(
            Display {
                mode: mode(1920),
                changes: 0,
            },
            Source(VecDeque::from([
                Ok(vec![window(r"C:\a.exe")]),
                Ok(vec![window(r"C:\a.exe")]),
                Ok(vec![window(r"C:\b.exe")]),
                Ok(vec![]),
            ])),
            Duration::ZERO,
        );
        assert!(watcher.update_rules(true, vec![a, b]).is_ok());
        assert!(watcher.tick(Instant::now()).is_ok());
        assert!(watcher.apply_manual("screen", &mode(1600)).is_ok());
        assert!(watcher.tick(Instant::now()).is_ok());
        assert_eq!(watcher.engine().backend().mode, mode(1600));
        assert!(watcher.tick(Instant::now()).is_ok());
        assert_eq!(watcher.engine().backend().mode, mode(1024));
        assert!(watcher.tick(Instant::now()).is_ok());
        assert_eq!(watcher.engine().backend().mode, mode(1920));
    }
    #[test]
    fn transient_profile_does_not_cancel_manual_override() {
        let a = Rule {
            executable: r"C:\a.exe".into(),
            display_id: "screen".into(),
            mode: mode(1280),
            enabled: true,
        };
        let b = Rule {
            executable: r"C:\b.exe".into(),
            display_id: "screen".into(),
            mode: mode(1024),
            enabled: true,
        };
        let w = |path: &str| Window {
            executable: Executable::Path(path.into()),
            foreground: true,
            minimized: false,
        };
        let mut watcher = Watcher::new(
            Display {
                mode: mode(1920),
                changes: 0,
            },
            Source(VecDeque::from([
                Ok(vec![w(r"C:\a.exe")]),
                Ok(vec![w(r"C:\a.exe")]),
                Ok(vec![w(r"C:\b.exe")]),
                Ok(vec![w(r"C:\a.exe")]),
                Ok(vec![w(r"C:\b.exe")]),
                Ok(vec![w(r"C:\b.exe")]),
            ])),
            Duration::from_secs(1),
        );
        let t = Instant::now();
        assert!(watcher.update_rules(true, vec![a, b]).is_ok());
        assert!(watcher.tick(t).is_ok());
        assert!(watcher.tick(t + Duration::from_secs(1)).is_ok());
        assert!(watcher.apply_manual("screen", &mode(1600)).is_ok());
        assert!(watcher.tick(t + Duration::from_secs(2)).is_ok());
        assert!(watcher.tick(t + Duration::from_secs(3)).is_ok());
        assert!(watcher.tick(t + Duration::from_secs(4)).is_ok());
        assert_eq!(watcher.engine().backend().mode, mode(1600));
        assert!(watcher.tick(t + Duration::from_secs(5)).is_ok());
        assert_eq!(watcher.engine().backend().mode, mode(1024));
    }
    #[test]
    fn manual_override_is_restored_on_disable_or_shutdown() {
        for shutdown in [false, true] {
            let rule = Rule {
                executable: r"C:\a.exe".into(),
                display_id: "screen".into(),
                mode: mode(1280),
                enabled: true,
            };
            let window = Window {
                executable: Executable::Path(r"C:\a.exe".into()),
                foreground: true,
                minimized: false,
            };
            let mut watcher = Watcher::new(
                Display {
                    mode: mode(1920),
                    changes: 0,
                },
                Source(VecDeque::from([Ok(vec![window])])),
                Duration::ZERO,
            );
            assert!(watcher.update_rules(true, vec![rule]).is_ok());
            assert!(watcher.tick(Instant::now()).is_ok());
            assert!(watcher.apply_manual("screen", &mode(1600)).is_ok());
            if shutdown {
                assert!(watcher.shutdown().is_ok());
            } else {
                assert!(watcher.update_rules(false, vec![]).is_ok());
            }
            assert_eq!(watcher.engine().backend().mode, mode(1920));
        }
    }
    #[test]
    fn incomplete_enumeration_still_applies_known_matches_and_never_restores_on_unknown() {
        struct Partial(VecDeque<WindowSnapshot>);
        impl WindowSource for Partial {
            type Error = &'static str;
            fn windows(&mut self) -> Result<WindowSnapshot, Self::Error> {
                self.0.pop_front().ok_or("missing snapshot")
            }
        }
        let original = mode(1920);
        let desired = mode(1280);
        let window = Window {
            executable: Executable::Path(r"C:\app.exe".into()),
            foreground: true,
            minimized: false,
        };
        let mut watcher = Watcher::new(
            Display {
                mode: original.clone(),
                changes: 0,
            },
            Partial(VecDeque::from([
                WindowSnapshot {
                    windows: vec![window],
                    complete: false,
                    foreground_complete: true,
                },
                WindowSnapshot {
                    windows: vec![],
                    complete: false,
                    foreground_complete: true,
                },
                WindowSnapshot {
                    windows: vec![],
                    complete: true,
                    foreground_complete: true,
                },
            ])),
            Duration::ZERO,
        );
        let rule = Rule {
            executable: r"C:\app.exe".into(),
            display_id: "screen".into(),
            mode: desired.clone(),
            enabled: true,
        };
        assert!(watcher.update_rules(true, vec![rule]).is_ok());
        assert!(watcher.tick(Instant::now()).is_ok());
        assert_eq!(watcher.engine().backend().mode, desired);
        assert!(watcher.tick(Instant::now()).is_ok());
        assert_eq!(watcher.engine().backend().mode, desired);
        assert!(watcher.tick(Instant::now()).is_ok());
        assert_eq!(watcher.engine().backend().mode, original);
    }
    #[test]
    fn minimize_option_preserves_baseline_and_visible_profiles_take_priority() {
        for restore_minimized in [true, false] {
            let a = Rule {
                executable: r"C:\a.exe".into(),
                display_id: "screen".into(),
                mode: mode(1280),
                enabled: true,
            };
            let b = Rule {
                executable: r"C:\b.exe".into(),
                display_id: "screen".into(),
                mode: mode(1024),
                enabled: true,
            };
            let window = |path: &str, minimized: bool| Window {
                executable: Executable::Path(path.into()),
                foreground: !minimized,
                minimized,
            };
            let mut watcher = Watcher::new(
                Display {
                    mode: mode(1920),
                    changes: 0,
                },
                Source(VecDeque::from([
                    Ok(vec![window(r"C:\a.exe", false)]),
                    Ok(vec![window(r"C:\a.exe", true)]),
                    Ok(vec![window(r"C:\a.exe", false)]),
                    Ok(vec![window(r"C:\a.exe", true), window(r"C:\b.exe", false)]),
                    Ok(vec![]),
                ])),
                Duration::ZERO,
            );
            assert!(watcher.update_rules(true, vec![a, b]).is_ok());
            watcher.set_restore_on_minimize(restore_minimized);
            assert!(watcher.tick(Instant::now()).is_ok());
            assert_eq!(watcher.engine().backend().mode, mode(1280));
            assert!(watcher.tick(Instant::now()).is_ok());
            assert_eq!(
                watcher.engine().backend().mode,
                if restore_minimized {
                    mode(1920)
                } else {
                    mode(1280)
                }
            );
            assert!(watcher.tick(Instant::now()).is_ok());
            assert_eq!(watcher.engine().backend().mode, mode(1280));
            assert!(watcher.tick(Instant::now()).is_ok());
            assert_eq!(watcher.engine().backend().mode, mode(1024));
            assert!(watcher.tick(Instant::now()).is_ok());
            assert_eq!(watcher.engine().backend().mode, mode(1920));
        }
    }
    #[test]
    fn toggling_minimize_restoration_while_active_and_disabling_restores() {
        let rule = Rule {
            executable: r"C:\a.exe".into(),
            display_id: "screen".into(),
            mode: mode(1280),
            enabled: true,
        };
        let window = |minimized: bool| Window {
            executable: Executable::Path(r"C:\a.exe".into()),
            foreground: !minimized,
            minimized,
        };
        let mut watcher = Watcher::new(
            Display {
                mode: mode(1920),
                changes: 0,
            },
            Source(VecDeque::from([
                Ok(vec![window(false)]),
                Ok(vec![window(true)]),
                Ok(vec![window(true)]),
                Ok(vec![window(false)]),
                Ok(vec![window(true)]),
            ])),
            Duration::ZERO,
        );
        assert!(watcher.update_rules(true, vec![rule]).is_ok());
        watcher.set_restore_on_minimize(false);
        assert!(watcher.tick(Instant::now()).is_ok());
        assert!(watcher.tick(Instant::now()).is_ok());
        assert_eq!(watcher.engine().backend().mode, mode(1280));
        watcher.set_restore_on_minimize(true);
        assert!(watcher.tick(Instant::now()).is_ok());
        assert_eq!(watcher.engine().backend().mode, mode(1920));
        assert!(watcher.tick(Instant::now()).is_ok());
        watcher.set_restore_on_minimize(false);
        assert!(watcher.tick(Instant::now()).is_ok());
        assert!(watcher.update_rules(false, vec![]).is_ok());
        assert_eq!(watcher.engine().backend().mode, mode(1920));
    }
    #[test]
    fn focus_loss_restore_takes_precedence_when_minimize_restore_disabled() {
        let rule = Rule {
            executable: r"C:\a.exe".into(),
            display_id: "screen".into(),
            mode: mode(1280),
            enabled: true,
        };
        let w = |minimized: bool| Window {
            executable: Executable::Path(r"C:\a.exe".into()),
            foreground: !minimized,
            minimized,
        };
        let mut watcher = Watcher::new(
            Display {
                mode: mode(1920),
                changes: 0,
            },
            Source(VecDeque::from([Ok(vec![w(false)]), Ok(vec![w(true)])])),
            Duration::ZERO,
        );
        assert!(watcher.update_rules(true, vec![rule]).is_ok());
        watcher.set_restore_on_minimize(false);
        watcher.set_restore_on_focus_loss(true);
        assert!(watcher.tick(Instant::now()).is_ok());
        assert!(watcher.tick(Instant::now()).is_ok());
        assert_eq!(watcher.engine().backend().mode, mode(1920));
    }
    #[test]
    fn incomplete_snapshot_restarts_restoration_debounce() {
        struct Snapshots(VecDeque<WindowSnapshot>);
        impl WindowSource for Snapshots {
            type Error = &'static str;
            fn windows(&mut self) -> Result<WindowSnapshot, Self::Error> {
                self.0.pop_front().ok_or("missing snapshot")
            }
        }
        let tracked = Window {
            executable: Executable::Path(r"C:\app.exe".into()),
            foreground: true,
            minimized: false,
        };
        let known = || WindowSnapshot {
            windows: vec![],
            complete: true,
            foreground_complete: true,
        };
        let unknown = WindowSnapshot {
            windows: vec![],
            complete: false,
            foreground_complete: false,
        };
        let mut watcher = Watcher::new(
            Display {
                mode: mode(1920),
                changes: 0,
            },
            Snapshots(VecDeque::from([
                WindowSnapshot {
                    windows: vec![tracked.clone()],
                    complete: true,
                    foreground_complete: true,
                },
                WindowSnapshot {
                    windows: vec![tracked],
                    complete: true,
                    foreground_complete: true,
                },
                known(),
                unknown,
                known(),
                known(),
            ])),
            Duration::from_secs(1),
        );
        let rule = Rule {
            executable: r"C:\app.exe".into(),
            display_id: "screen".into(),
            mode: mode(1280),
            enabled: true,
        };
        watcher
            .update_rules(true, vec![rule])
            .unwrap_or_else(|e| panic!("{e}"));
        watcher.set_restore_on_focus_loss(true);
        let t = Instant::now();
        assert!(watcher.tick(t).is_ok());
        assert!(watcher.tick(t + Duration::from_secs(1)).is_ok());
        assert_eq!(watcher.engine().backend().mode, mode(1280));
        assert!(watcher.tick(t + Duration::from_secs(2)).is_ok());
        assert!(watcher.tick(t + Duration::from_secs(3)).is_ok());
        assert!(watcher.tick(t + Duration::from_secs(4)).is_ok());
        assert_eq!(watcher.engine().backend().mode, mode(1280));
        assert!(watcher.tick(t + Duration::from_secs(5)).is_ok());
        assert_eq!(watcher.engine().backend().mode, mode(1920));
    }
    #[test]
    fn removing_last_enabled_rule_restores_without_window_enumeration() {
        let window = Window {
            executable: Executable::Path(r"C:\app.exe".into()),
            foreground: true,
            minimized: false,
        };
        let mut watcher = Watcher::new(
            Display {
                mode: mode(1920),
                changes: 0,
            },
            Source(VecDeque::from([Ok(vec![window])])),
            Duration::ZERO,
        );
        let rule = Rule {
            executable: r"C:\app.exe".into(),
            display_id: "screen".into(),
            mode: mode(1280),
            enabled: true,
        };
        assert!(watcher.update_rules(true, vec![rule]).is_ok());
        assert!(watcher.tick(Instant::now()).is_ok());
        assert!(watcher.update_rules(true, vec![]).is_ok());
        assert_eq!(watcher.engine().backend().mode, mode(1920));
    }
    #[test]
    fn global_disable_restores_immediately() {
        let original = mode(1920);
        let game = mode(1280);
        let window = Window {
            executable: Executable::Path(r"C:\app.exe".into()),
            foreground: true,
            minimized: false,
        };
        let mut watcher = Watcher::new(
            Display {
                mode: original.clone(),
                changes: 0,
            },
            Source(VecDeque::from([Ok(vec![window])])),
            Duration::ZERO,
        );
        let rule = Rule {
            executable: r"C:\app.exe".into(),
            display_id: "screen".into(),
            mode: game,
            enabled: true,
        };
        assert!(watcher.update_rules(true, vec![rule]).is_ok());
        assert!(watcher.tick(Instant::now()).is_ok());
        assert!(watcher.update_rules(false, vec![]).is_ok());
        assert_eq!(watcher.engine().backend().mode, original);
    }
}
