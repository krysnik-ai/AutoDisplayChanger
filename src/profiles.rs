use serde::{Deserialize, Serialize};
use std::any::Any;
use std::collections::HashSet;
use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Exact refresh rate; unlike a rounded integer, 60000/1001 remains distinct from 60 Hz.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Mode {
    pub width: u32,
    pub height: u32,
    pub refresh_num: u32,
    pub refresh_den: u32,
}

impl Mode {
    pub fn valid(&self) -> bool {
        self.width > 0 && self.height > 0 && self.refresh_num > 0 && self.refresh_den > 0
    }

    pub fn equivalent(&self, other: &Self) -> bool {
        self.valid()
            && other.valid()
            && self.width == other.width
            && self.height == other.height
            && u64::from(self.refresh_num) * u64::from(other.refresh_den)
                == u64::from(other.refresh_num) * u64::from(self.refresh_den)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Rule {
    pub executable: String,
    pub display_id: String,
    pub mode: Mode,
    pub enabled: bool,
}

impl Rule {
    pub fn valid(&self) -> bool {
        is_absolute_windows_path(&self.executable)
            && !self.display_id.trim().is_empty()
            && self.mode.valid()
    }
}

/// Normalize path syntax without consulting the filesystem, so removed files remain valid.
/// This does not resolve symlinks, junctions, short names or file identity.
pub fn normalized_path(path: &str) -> String {
    let p = path.replace('/', "\\");
    let p = p
        .strip_prefix(r"\\?\UNC\")
        .map(|s| format!(r"\\{s}"))
        .or_else(|| p.strip_prefix(r"\\?\").map(str::to_owned))
        .unwrap_or(p);
    let mut components: Vec<&str> = Vec::new();
    for part in p.split('\\') {
        match part {
            "." => {}
            ".." if components
                .last()
                .is_some_and(|v| !v.is_empty() && !v.ends_with(':')) =>
            {
                components.pop();
            }
            ".." => components.push(part),
            _ => components.push(part),
        }
    }
    components.join("\\").to_lowercase()
}

pub fn is_absolute_windows_path(path: &str) -> bool {
    let p = normalized_path(path);
    let bytes = p.as_bytes();
    (bytes.len() >= 4 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\')
        || (p.starts_with(r"\\") && p[2..].split('\\').filter(|p| !p.is_empty()).count() >= 3)
}

fn file_name(path: &str) -> &str {
    path.rsplit(['\\', '/']).next().unwrap_or(path)
}

/// One visible window, including minimized windows. Name fallback is used when the path was inaccessible.
#[derive(Clone, Debug)]
pub struct Window {
    pub executable: Executable,
    pub foreground: bool,
    pub minimized: bool,
}
#[derive(Clone, Debug)]
pub enum Executable {
    Path(String),
    Name(String),
}

/// Select foreground profile, else keep the previous matching profile, else use window order.
pub fn select_rule<'a>(
    rules: &'a [Rule],
    windows: &[Window],
    active: Option<&str>,
) -> Option<&'a Rule> {
    let mut first = None;
    let mut previous = None;
    let mut foreground = None;
    for window in windows {
        let rule = match &window.executable {
            Executable::Path(path) => {
                let key = normalized_path(path);
                rules
                    .iter()
                    .find(|r| r.enabled && normalized_path(&r.executable) == key)
            }
            Executable::Name(name) => {
                let matching: Vec<_> = rules
                    .iter()
                    .filter(|r| file_name(&r.executable).eq_ignore_ascii_case(name))
                    .collect();
                if matching.len() == 1 && matching[0].enabled {
                    Some(matching[0])
                } else {
                    None
                }
            }
        };
        if let Some(rule) = rule {
            first.get_or_insert(rule);
            if window.foreground && foreground.is_none() {
                foreground = Some(rule);
            }
            if active.is_some_and(|a| normalized_path(a) == normalized_path(&rule.executable)) {
                previous = Some(rule);
            }
        }
    }
    foreground.or(previous).or(first)
}

/// Baselines are owned by the engine until restoration succeeds. Platform data is
/// captured by the backend, and may include timings that cannot be reconstructed from Mode.
#[derive(Clone)]
pub struct DisplayBaseline {
    pub mode: Mode,
    pub platform: Option<Arc<dyn Any + Send + Sync>>,
}

/// The platform implementation must verify apply succeeded and return an error otherwise.
/// If apply fails after changing a display, the engine keeps the baseline and retries restoration.
pub trait DisplayBackend {
    type Error: fmt::Display;
    fn current_mode(&mut self, display_id: &str) -> Result<Mode, Self::Error>;
    fn apply_mode(&mut self, display_id: &str, mode: &Mode) -> Result<(), Self::Error>;
    /// A backend may account for state beyond the desktop mode, such as the active signal.
    fn needs_apply(
        &mut self,
        _display_id: &str,
        current: &Mode,
        desired: &Mode,
    ) -> Result<bool, Self::Error> {
        Ok(!current.equivalent(desired))
    }
    /// A backend may need to restore even when the desktop mode itself is unchanged.
    fn needs_restore(
        &mut self,
        _display_id: &str,
        current: &Mode,
        original: &Mode,
    ) -> Result<bool, Self::Error> {
        Ok(!current.equivalent(original))
    }
    /// Capture a baseline before any change; platform-specific state remains opaque to the engine.
    fn capture_baseline(&mut self, display_id: &str) -> Result<DisplayBaseline, Self::Error> {
        Ok(DisplayBaseline {
            mode: self.current_mode(display_id)?,
            platform: None,
        })
    }
    /// An error must retain the baseline so a later retry is possible.
    fn restore_baseline(
        &mut self,
        display_id: &str,
        baseline: &DisplayBaseline,
    ) -> Result<(), Self::Error> {
        let current = self.current_mode(display_id)?;
        if self.needs_restore(display_id, &current, &baseline.mode)? {
            self.restore_mode(display_id, &baseline.mode)?;
        }
        Ok(())
    }
    /// Restore a previously observed mode; backends may validate it differently from a new selection.
    fn restore_mode(&mut self, display_id: &str, mode: &Mode) -> Result<(), Self::Error> {
        self.apply_mode(display_id, mode)
    }
}

#[derive(Debug)]
pub enum TransitionError<E> {
    Backend(E),
    InvalidMode,
    InvalidRule,
    NonMonotonicClock,
}
impl<E: fmt::Display> fmt::Display for TransitionError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Backend(e) => write!(f, "display operation failed: {e}"),
            Self::InvalidMode => write!(f, "display returned an invalid mode"),
            Self::InvalidRule => write!(f, "invalid profile"),
            Self::NonMonotonicClock => write!(f, "non-monotonic observation time"),
        }
    }
}

/// Baseline ownership is per display. Call from one thread; no system/UI resources are owned here.
pub struct Engine<B: DisplayBackend> {
    backend: B,
    debounce: Duration,
    pending: Option<Rule>,
    pending_since: Option<Instant>,
    active: Option<Rule>,
    originals: Vec<(String, DisplayBaseline)>,
    retry_after: Option<Instant>,
    next_recheck: Option<Instant>,
    applied_in_transition: bool,
}

impl<B: DisplayBackend> Engine<B> {
    pub fn new(backend: B, debounce: Duration) -> Self {
        Self {
            backend,
            debounce,
            pending: None,
            pending_since: None,
            active: None,
            originals: Vec::new(),
            retry_after: None,
            next_recheck: None,
            applied_in_transition: false,
        }
    }
    pub fn active(&self) -> Option<&Rule> {
        self.active.as_ref()
    }
    pub fn backend(&self) -> &B {
        &self.backend
    }
    pub fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }
    pub fn pending_restores(&self) -> usize {
        self.originals.len()
    }
    /// A manually overridden active profile remained selected, so cancel transient changes.
    pub fn cancel_pending(&mut self) {
        self.pending = None;
        self.pending_since = None;
    }

    /// A null candidate means there are no eligible windows. Enumeration failures must NOT be
    /// converted to an empty list by callers: doing so can restore while a window still exists.
    pub fn observe(
        &mut self,
        candidate: Option<&Rule>,
        now: Instant,
    ) -> Result<(), TransitionError<B::Error>> {
        if candidate.is_some_and(|r| !r.valid() || !r.enabled) {
            return Err(TransitionError::InvalidRule);
        }
        if self.pending_since.is_some_and(|t| now < t) {
            return Err(TransitionError::NonMonotonicClock);
        }
        if self.pending_since.is_none() || self.pending.as_ref() != candidate {
            self.pending = candidate.cloned();
            self.pending_since = Some(now);
            self.retry_after = None;
        }
        if now.duration_since(self.pending_since.unwrap_or(now)) < self.debounce {
            return Ok(());
        }
        if self.retry_after.is_some_and(|until| now < until) {
            return Ok(());
        }
        // If another component repeatedly changes the signal, avoid an endless
        // high-frequency switch fight; rule changes and restore remain immediate.
        if candidate.is_some()
            && self.active.as_ref() == candidate
            && self.next_recheck.is_some_and(|until| now < until)
        {
            return Ok(());
        }
        let result = self.transition(candidate);
        if result.is_ok() && self.applied_in_transition {
            self.next_recheck = now.checked_add(Duration::from_secs(10));
        }
        // A driver that repeatedly refuses a signal must not cause a mode switch every poll.
        // Explicit disable, exit, manual application and a different rule are not delayed.
        self.retry_after = if result.is_err() {
            now.checked_add(Duration::from_secs(30))
        } else {
            None
        };
        result
    }

    /// Call on disable and normal shutdown. A failure retains the baseline for a later retry.
    pub fn restore_all(&mut self) -> Result<(), TransitionError<B::Error>> {
        self.pending = None;
        self.pending_since = None;
        self.retry_after = None;
        self.next_recheck = None;
        self.transition(None)
    }

    fn transition(&mut self, candidate: Option<&Rule>) -> Result<(), TransitionError<B::Error>> {
        self.applied_in_transition = false;
        let keep = candidate.map(|r| r.display_id.as_str());
        let mut index = 0;
        while index < self.originals.len() {
            if Some(self.originals[index].0.as_str()) == keep {
                index += 1;
                continue;
            }
            let (display, original) = self.originals[index].clone();
            self.backend
                .restore_baseline(&display, &original)
                .map_err(TransitionError::Backend)?;
            self.originals.remove(index);
            if self
                .active
                .as_ref()
                .is_some_and(|r| r.display_id == display)
            {
                self.active = None;
            }
        }
        if let Some(rule) = candidate {
            let current = self.read(&rule.display_id)?;
            if !self.originals.iter().any(|(id, _)| id == &rule.display_id) {
                let baseline = self
                    .backend
                    .capture_baseline(&rule.display_id)
                    .map_err(TransitionError::Backend)?;
                if !baseline.mode.valid() {
                    return Err(TransitionError::InvalidMode);
                }
                self.originals.push((rule.display_id.clone(), baseline));
            }
            if self
                .backend
                .needs_apply(&rule.display_id, &current, &rule.mode)
                .map_err(TransitionError::Backend)?
            {
                self.backend
                    .apply_mode(&rule.display_id, &rule.mode)
                    .map_err(TransitionError::Backend)?;
                self.applied_in_transition = true;
            }
            self.active = Some(rule.clone());
        } else {
            self.active = None;
        }
        Ok(())
    }
    fn read(&mut self, id: &str) -> Result<Mode, TransitionError<B::Error>> {
        let mode = self
            .backend
            .current_mode(id)
            .map_err(TransitionError::Backend)?;
        if !mode.valid() {
            return Err(TransitionError::InvalidMode);
        }
        Ok(mode)
    }
}

/// Validate the entire collection before saving; duplicate paths are always rejected.
pub fn validate_rules(rules: &[Rule]) -> Result<(), &'static str> {
    let mut paths = HashSet::new();
    for r in rules {
        if !r.valid() {
            return Err("invalid profile");
        }
        if !paths.insert(normalized_path(&r.executable)) {
            return Err("duplicate executable path");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn mode(w: u32, h: u32, n: u32, d: u32) -> Mode {
        Mode {
            width: w,
            height: h,
            refresh_num: n,
            refresh_den: d,
        }
    }
    fn rule(path: &str, display: &str, mode: Mode) -> Rule {
        Rule {
            executable: path.into(),
            display_id: display.into(),
            mode,
            enabled: true,
        }
    }
    #[derive(Default)]
    struct Fake {
        modes: HashMap<String, Mode>,
        writes: usize,
        fail: bool,
        fail_after_write: bool,
    }
    impl DisplayBackend for Fake {
        type Error = &'static str;
        fn current_mode(&mut self, id: &str) -> Result<Mode, Self::Error> {
            self.modes.get(id).cloned().ok_or("unavailable")
        }
        fn apply_mode(&mut self, id: &str, mode: &Mode) -> Result<(), Self::Error> {
            if self.fail {
                return Err("failed");
            }
            self.modes.insert(id.to_owned(), mode.clone());
            self.writes += 1;
            if self.fail_after_write {
                return Err("failed after write");
            }
            Ok(())
        }
    }
    fn apply(
        e: &mut Engine<Fake>,
        r: Option<&Rule>,
        t: Instant,
    ) -> Result<(), TransitionError<&'static str>> {
        e.observe(r, t)?;
        e.observe(r, t + Duration::from_millis(250))
    }
    #[test]
    fn profile_sequence_never_overwrites_baseline() -> Result<(), TransitionError<&'static str>> {
        let desktop = mode(1920, 1080, 60000, 1000);
        let a_mode = mode(1280, 720, 120, 1);
        let b_mode = mode(1600, 900, 60, 1);
        let a = rule(r"C:\Games\a.exe", "1", a_mode.clone());
        let b = rule(r"C:\Games\b.exe", "1", b_mode.clone());
        let mut fake = Fake::default();
        fake.modes.insert("1".into(), desktop.clone());
        let mut e = Engine::new(fake, Duration::from_millis(250));
        let t = Instant::now();
        e.observe(Some(&a), t)?;
        e.observe(Some(&a), t + Duration::from_millis(249))?;
        assert_eq!(e.backend().writes, 0);
        e.observe(Some(&a), t + Duration::from_millis(250))?;
        assert_eq!(e.backend().modes["1"], a_mode);
        apply(&mut e, Some(&b), t + Duration::from_millis(300))?;
        assert_eq!(e.backend().modes["1"], b_mode);
        apply(&mut e, Some(&a), t + Duration::from_millis(600))?;
        apply(&mut e, None, t + Duration::from_millis(900))?;
        assert_eq!(e.backend().modes["1"], desktop);
        Ok(())
    }
    #[test]
    fn restores_manual_changes_and_different_displays() -> Result<(), TransitionError<&'static str>>
    {
        let old = mode(1920, 1080, 60, 1);
        let manual = mode(1600, 900, 60, 1);
        let game = mode(1280, 720, 120, 1);
        let a = rule(r"C:\a.exe", "1", game.clone());
        let b = rule(r"C:\b.exe", "2", game.clone());
        let mut f = Fake::default();
        f.modes.insert("1".into(), old);
        f.modes.insert("2".into(), manual.clone());
        let mut e = Engine::new(f, Duration::ZERO);
        let t = Instant::now();
        e.backend_mut().modes.insert("1".into(), manual.clone());
        e.observe(Some(&a), t)?;
        e.observe(Some(&b), t)?;
        assert_eq!(e.backend().modes["1"], manual);
        e.restore_all()?;
        assert_eq!(e.backend().modes["2"], manual);
        Ok(())
    }
    #[test]
    fn errors_do_not_discard_original_even_after_partial_apply(
    ) -> Result<(), TransitionError<&'static str>> {
        let old = mode(1920, 1080, 60, 1);
        let game = mode(1280, 720, 120, 1);
        let a = rule(r"C:\a.exe", "1", game);
        let mut f = Fake::default();
        f.modes.insert("1".into(), old.clone());
        let mut e = Engine::new(f, Duration::ZERO);
        e.backend_mut().fail_after_write = true;
        assert!(e.observe(Some(&a), Instant::now()).is_err());
        assert_eq!(e.pending_restores(), 1);
        e.backend_mut().fail_after_write = false;
        e.backend_mut().fail = true;
        assert!(e.restore_all().is_err());
        assert_eq!(e.pending_restores(), 1);
        e.backend_mut().fail = false;
        e.restore_all()?;
        assert_eq!(e.backend().modes["1"], old);
        Ok(())
    }
    #[test]
    fn restoration_uses_saved_mode_path_and_retains_baseline_on_failure() {
        struct Backend {
            mode: Mode,
            original: Mode,
            fail_restore: bool,
            restore_calls: usize,
        }
        impl DisplayBackend for Backend {
            type Error = &'static str;
            fn current_mode(&mut self, _: &str) -> Result<Mode, Self::Error> {
                Ok(self.mode.clone())
            }
            fn apply_mode(&mut self, _: &str, mode: &Mode) -> Result<(), Self::Error> {
                if mode == &self.original {
                    return Err("not in current mode list");
                }
                self.mode = mode.clone();
                Ok(())
            }
            fn restore_mode(&mut self, _: &str, mode: &Mode) -> Result<(), Self::Error> {
                self.restore_calls += 1;
                if self.fail_restore {
                    return Err("validation failed");
                }
                self.mode = mode.clone();
                Ok(())
            }
        }
        let original = mode(1920, 1080, 59940, 1000);
        let target = mode(1280, 720, 60, 1);
        let rule = rule(r"C:\game.exe", "1", target);
        let mut engine = Engine::new(
            Backend {
                mode: original.clone(),
                original: original.clone(),
                fail_restore: false,
                restore_calls: 0,
            },
            Duration::ZERO,
        );
        assert!(engine.observe(Some(&rule), Instant::now()).is_ok());
        engine.backend_mut().fail_restore = true;
        assert!(engine.restore_all().is_err());
        assert_eq!(engine.pending_restores(), 1);
        engine.backend_mut().fail_restore = false;
        assert!(engine.restore_all().is_ok());
        assert_eq!(engine.pending_restores(), 0);
        assert_eq!(engine.backend().mode, original);
        assert_eq!(engine.backend().restore_calls, 2);
    }
    #[test]
    fn no_flicker_and_temporary_window_debounce() -> Result<(), TransitionError<&'static str>> {
        let old = mode(1920, 1080, 60, 1);
        let equal = mode(1920, 1080, 60000, 1000);
        let a = rule(r"C:\a.exe", "1", equal);
        let mut f = Fake::default();
        f.modes.insert("1".into(), old);
        let mut e = Engine::new(f, Duration::from_millis(250));
        let t = Instant::now();
        e.observe(Some(&a), t)?;
        e.observe(None, t + Duration::from_millis(100))?;
        e.observe(None, t + Duration::from_millis(350))?;
        assert_eq!(e.backend().writes, 0);
        apply(&mut e, Some(&a), t + Duration::from_millis(400))?;
        e.restore_all()?;
        assert_eq!(e.backend().writes, 0);
        Ok(())
    }
    #[test]
    fn path_matching_and_ambiguous_names() {
        let a = rule(r"C:\A\game.exe", "1", mode(1, 1, 1, 1));
        let mut b = rule(r"C:\B\game.exe", "1", mode(1, 1, 1, 1));
        b.enabled = false;
        let rules = vec![a.clone(), b];
        let name = [Window {
            executable: Executable::Name("game.exe".into()),
            foreground: true,
            minimized: false,
        }];
        assert!(select_rule(&rules, &name, None).is_none());
        let path = [Window {
            executable: Executable::Path(r"c:/A/./GAME.exe".into()),
            foreground: true,
            minimized: false,
        }];
        assert_eq!(select_rule(&rules, &path, None), Some(&a));
        assert_eq!(normalized_path(r"\\?\C:\A\..\B\game.exe"), r"c:\b\game.exe");
        assert!(!is_absolute_windows_path("game.exe"));
    }
}

#[cfg(test)]
mod backend_extended_state_tests {
    use super::*;
    struct Backend {
        desktop: Mode,
        signal_differs: bool,
        restores: usize,
        applies: usize,
    }
    impl DisplayBackend for Backend {
        type Error = &'static str;
        fn current_mode(&mut self, _: &str) -> Result<Mode, Self::Error> {
            Ok(self.desktop.clone())
        }
        fn needs_apply(
            &mut self,
            _: &str,
            current: &Mode,
            desired: &Mode,
        ) -> Result<bool, Self::Error> {
            Ok(!current.equivalent(desired) || self.signal_differs)
        }
        fn needs_restore(
            &mut self,
            _: &str,
            current: &Mode,
            original: &Mode,
        ) -> Result<bool, Self::Error> {
            Ok(!current.equivalent(original) || self.signal_differs)
        }
        fn apply_mode(&mut self, _: &str, mode: &Mode) -> Result<(), Self::Error> {
            self.desktop = mode.clone();
            self.signal_differs = false;
            self.applies += 1;
            Ok(())
        }
        fn restore_mode(&mut self, _: &str, mode: &Mode) -> Result<(), Self::Error> {
            self.desktop = mode.clone();
            self.signal_differs = false;
            self.restores += 1;
            Ok(())
        }
    }
    #[test]
    fn extended_baseline_is_retained_after_a_failed_restore() {
        struct Extended {
            mode: Mode,
            signal: u32,
            fail: bool,
        }
        impl DisplayBackend for Extended {
            type Error = &'static str;
            fn current_mode(&mut self, _: &str) -> Result<Mode, Self::Error> {
                Ok(self.mode.clone())
            }
            fn apply_mode(&mut self, _: &str, requested: &Mode) -> Result<(), Self::Error> {
                self.mode = requested.clone();
                self.signal = 1080;
                Ok(())
            }
            fn capture_baseline(&mut self, _: &str) -> Result<DisplayBaseline, Self::Error> {
                Ok(DisplayBaseline {
                    mode: self.mode.clone(),
                    platform: Some(Arc::new(self.signal)),
                })
            }
            fn restore_baseline(
                &mut self,
                _: &str,
                baseline: &DisplayBaseline,
            ) -> Result<(), Self::Error> {
                if self.fail {
                    return Err("restore failed");
                }
                let signal = baseline
                    .platform
                    .as_ref()
                    .and_then(|p| p.downcast_ref::<u32>())
                    .ok_or("no signal")?;
                self.mode = baseline.mode.clone();
                self.signal = *signal;
                Ok(())
            }
        }
        let mode = Mode {
            width: 1920,
            height: 1080,
            refresh_num: 60,
            refresh_den: 1,
        };
        let requested = Mode {
            width: 1280,
            height: 720,
            refresh_num: 60,
            refresh_den: 1,
        };
        let rule = Rule {
            executable: r"C:\game.exe".into(),
            display_id: "display".into(),
            mode: requested,
            enabled: true,
        };
        let mut engine = Engine::new(
            Extended {
                mode,
                signal: 2160,
                fail: false,
            },
            Duration::ZERO,
        );
        assert!(engine.observe(Some(&rule), Instant::now()).is_ok());
        assert_eq!(engine.backend().signal, 1080);
        engine.backend_mut().fail = true;
        assert!(engine.restore_all().is_err());
        assert_eq!(engine.pending_restores(), 1);
        engine.backend_mut().fail = false;
        assert!(engine.restore_all().is_ok());
        assert_eq!(engine.backend().signal, 2160);
        assert_eq!(engine.pending_restores(), 0);
    }
    #[test]
    fn failed_apply_is_rate_limited_but_exit_is_not_delayed() {
        struct Reject {
            mode: Mode,
            attempts: usize,
        }
        impl DisplayBackend for Reject {
            type Error = &'static str;
            fn current_mode(&mut self, _: &str) -> Result<Mode, Self::Error> {
                Ok(self.mode.clone())
            }
            fn apply_mode(&mut self, _: &str, _: &Mode) -> Result<(), Self::Error> {
                self.attempts += 1;
                Err("driver refused")
            }
        }
        let desktop = Mode {
            width: 3840,
            height: 2160,
            refresh_num: 30,
            refresh_den: 1,
        };
        let target = Mode {
            width: 1920,
            height: 1080,
            refresh_num: 60,
            refresh_den: 1,
        };
        let rule = Rule {
            executable: r"C:\game.exe".into(),
            display_id: "display".into(),
            mode: target,
            enabled: true,
        };
        let mut engine = Engine::new(
            Reject {
                mode: desktop,
                attempts: 0,
            },
            Duration::ZERO,
        );
        let now = Instant::now();
        assert!(engine.observe(Some(&rule), now).is_err());
        assert!(engine
            .observe(Some(&rule), now + Duration::from_secs(1))
            .is_ok());
        assert_eq!(engine.backend().attempts, 1);
        assert!(engine
            .observe(Some(&rule), now + Duration::from_secs(30))
            .is_err());
        assert_eq!(engine.backend().attempts, 2);
        assert!(engine.observe(None, now + Duration::from_secs(31)).is_ok());
        assert_eq!(engine.pending_restores(), 0);
    }
    #[test]
    fn signal_mismatch_is_not_hidden_by_equal_desktop() {
        let mode = Mode {
            width: 1920,
            height: 1080,
            refresh_num: 60,
            refresh_den: 1,
        };
        let rule = Rule {
            executable: r"C:\game.exe".into(),
            display_id: "display".into(),
            mode: mode.clone(),
            enabled: true,
        };
        let mut engine = Engine::new(
            Backend {
                desktop: mode,
                signal_differs: true,
                restores: 0,
                applies: 0,
            },
            Duration::ZERO,
        );
        let now = Instant::now();
        assert!(engine.observe(Some(&rule), now).is_ok());
        assert_eq!(engine.backend().applies, 1);
        engine.backend_mut().signal_differs = true;
        assert!(engine
            .observe(Some(&rule), now + Duration::from_secs(1))
            .is_ok());
        assert_eq!(engine.backend().applies, 1);
        assert!(engine
            .observe(Some(&rule), now + Duration::from_secs(10))
            .is_ok());
        assert_eq!(engine.backend().applies, 2);
        engine.backend_mut().signal_differs = true;
        assert!(engine.restore_all().is_ok());
        assert_eq!(engine.backend().restores, 1);
        assert_eq!(engine.pending_restores(), 0);
    }
}
