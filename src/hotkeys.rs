//! Configurable shortcuts and transactional global registration.

use global_hotkey::hotkey::HotKey;

const ACTION_NAMES: [&str; 3] = ["Screenshot", "Active window", "Recording"];

/// User-editable shortcuts. Parsing is deferred so invalid manual edits can be
/// reported without silently replacing a working registration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeyBindings {
    pub screenshot: String,
    pub window: String,
    pub record: String,
}

impl Default for HotkeyBindings {
    fn default() -> Self {
        Self {
            screenshot: "PrintScreen".to_string(),
            window: "Alt+PrintScreen".to_string(),
            record: "Ctrl+Shift+R".to_string(),
        }
    }
}

impl HotkeyBindings {
    /// Parse all three shortcuts and reject bindings that identify the same key.
    pub fn parse(&self) -> Result<ParsedHotkeys, String> {
        let text = [&self.screenshot, &self.window, &self.record];
        let mut keys = Vec::with_capacity(3);
        for (index, value) in text.iter().enumerate() {
            let key: HotKey = value.trim().parse().map_err(|error| format!(
                "{} shortcut {value:?} is invalid: {error}. Use a key such as PrintScreen or modifiers followed by one key, for example Ctrl+Shift+S.",
                ACTION_NAMES[index]
            ))?;
            if let Some(previous) = keys
                .iter()
                .position(|previous: &HotKey| previous.id() == key.id())
            {
                return Err(format!(
                    "{} and {} use the same shortcut. Choose a different key for each action.",
                    ACTION_NAMES[previous], ACTION_NAMES[index]
                ));
            }
            keys.push(key);
        }
        Ok(ParsedHotkeys([keys[0], keys[1], keys[2]]))
    }
}

/// Validated keys in screenshot, active-window, recording order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedHotkeys(pub [HotKey; 3]);

/// Small boundary for the native registry; tests use an in-memory registry.
pub trait HotkeyRegistrar {
    fn register(&self, key: HotKey) -> Result<(), String>;
    fn unregister(&self, key: HotKey) -> Result<(), String>;
}

impl HotkeyRegistrar for global_hotkey::GlobalHotKeyManager {
    fn register(&self, key: HotKey) -> Result<(), String> {
        self.register(key).map_err(|error| error.to_string())
    }

    fn unregister(&self, key: HotKey) -> Result<(), String> {
        self.unregister(key).map_err(|error| error.to_string())
    }
}

/// Register additions before releasing old keys. An unsuccessful registration
/// leaves the active action IDs and previous registrations intact.
pub fn rebind(
    active: &mut Option<ParsedHotkeys>,
    desired: &HotkeyBindings,
    registry: &impl HotkeyRegistrar,
) -> Result<(), String> {
    let next = desired.parse()?;
    let previous = active.map(|keys| keys.0.to_vec()).unwrap_or_default();
    let mut added = Vec::new();
    for (index, key) in next.0.iter().enumerate() {
        if previous.contains(key) {
            continue;
        }
        if let Err(error) = registry.register(*key) {
            let rollback = unregister_keys(registry, &added);
            return Err(format!(
                "Could not register {} shortcut {}: {error}. Close the application using this shortcut or choose another key in Settings. The previous shortcuts remain active.{rollback}",
                ACTION_NAMES[index], key
            ));
        }
        added.push(*key);
    }
    let mut removed = Vec::new();
    for key in previous.iter().filter(|key| !next.0.contains(key)) {
        if let Err(error) = registry.unregister(*key) {
            let mut rollback = String::new();
            for removed_key in removed {
                if let Err(error) = registry.register(removed_key) {
                    rollback.push_str(&format!(" Could not restore {removed_key}: {error}."));
                }
            }
            rollback.push_str(&unregister_keys(registry, &added));
            return Err(format!("Could not release previous shortcut {key}: {error}. The shortcut update was cancelled.{rollback}"));
        }
        removed.push(*key);
    }
    *active = Some(next);
    Ok(())
}

fn unregister_keys(registry: &impl HotkeyRegistrar, keys: &[HotKey]) -> String {
    let mut errors = String::new();
    for key in keys.iter().rev() {
        if let Err(error) = registry.unregister(*key) {
            errors.push_str(&format!(
                " Could not release newly registered {key}: {error}."
            ));
        }
    }
    errors
}

/// Tracks the last observed settings so a rejected file is reported once.
#[derive(Debug)]
pub struct HotkeyController {
    active: ParsedHotkeys,
    bindings: HotkeyBindings,
    observed: HotkeyBindings,
}

impl HotkeyController {
    pub fn new(bindings: HotkeyBindings, registry: &impl HotkeyRegistrar) -> Result<Self, String> {
        let mut active = None;
        rebind(&mut active, &bindings, registry)?;
        Ok(Self {
            active: active.unwrap(),
            observed: bindings.clone(),
            bindings,
        })
    }

    pub fn bindings(&self) -> &HotkeyBindings {
        &self.bindings
    }

    pub fn keys(&self) -> ParsedHotkeys {
        self.active
    }

    /// Call after writing the active bindings back to disk. A matching rejected
    /// edit is now a new request, even if it arrives before the next poll.
    pub fn acknowledge_restored_bindings(&mut self) {
        self.observed.clone_from(&self.bindings);
    }

    pub fn update(
        &mut self,
        desired: HotkeyBindings,
        registry: &impl HotkeyRegistrar,
    ) -> Result<bool, String> {
        if self.observed == desired {
            return Ok(false);
        }
        self.observed = desired.clone();
        let mut active = Some(self.active);
        rebind(&mut active, &desired, registry)?;
        self.active = active.unwrap();
        self.bindings = desired;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashSet;

    #[cfg(windows)]
    #[test]
    fn native_registrar_reports_unsupported_and_unregistered_keys() {
        let registry = global_hotkey::GlobalHotKeyManager::new().unwrap();
        let key = HotKey::new(None, global_hotkey::hotkey::Code::Unidentified);
        let rejected = HotkeyRegistrar::register(&registry, key).unwrap_err();
        assert!(rejected.contains("Unknown VKCode"), "{rejected}");
        let missing = HotkeyRegistrar::unregister(&registry, key).unwrap_err();
        assert!(missing.to_lowercase().contains("unregister"), "{missing}");
    }

    #[derive(Default)]
    struct Registry {
        keys: RefCell<HashSet<u32>>,
        blocked: RefCell<HashSet<u32>>,
        stuck: HashSet<u32>,
        registrations: RefCell<Vec<u32>>,
    }

    impl HotkeyRegistrar for Registry {
        fn register(&self, key: HotKey) -> Result<(), String> {
            self.registrations.borrow_mut().push(key.id());
            if self.blocked.borrow().contains(&key.id()) || !self.keys.borrow_mut().insert(key.id())
            {
                return Err("shortcut is already registered by another application".into());
            }
            Ok(())
        }

        fn unregister(&self, key: HotKey) -> Result<(), String> {
            if self.stuck.contains(&key.id()) {
                return Err("unregister failed".into());
            }
            self.keys.borrow_mut().remove(&key.id());
            Ok(())
        }
    }

    fn custom_screenshot_bindings() -> HotkeyBindings {
        HotkeyBindings {
            screenshot: "Ctrl+Shift+S".into(),
            ..HotkeyBindings::default()
        }
    }

    #[test]
    fn update_registers_new_keys_and_removes_obsolete_keys() {
        let registry = Registry::default();
        let mut active = None;
        rebind(&mut active, &HotkeyBindings::default(), &registry).unwrap();
        let desired = custom_screenshot_bindings();
        rebind(&mut active, &desired, &registry).unwrap();
        assert_eq!(active, Some(desired.parse().unwrap()));
        assert_eq!(
            *registry.keys.borrow(),
            desired.parse().unwrap().0.map(|key| key.id()).into()
        );
    }

    #[test]
    fn swapping_actions_reuses_registered_keys() {
        let registry = Registry::default();
        let mut active = None;
        let mut desired = HotkeyBindings::default();
        rebind(&mut active, &desired, &registry).unwrap();
        registry.registrations.borrow_mut().clear();
        std::mem::swap(&mut desired.screenshot, &mut desired.window);
        rebind(&mut active, &desired, &registry).unwrap();
        assert_eq!(active, Some(desired.parse().unwrap()));
        assert!(registry.registrations.borrow().is_empty());
        assert_eq!(registry.keys.borrow().len(), 3);
    }

    #[test]
    fn registration_failure_rolls_back_additions_and_preserves_old_ids() {
        let registry = Registry::default();
        let mut active = None;
        rebind(&mut active, &HotkeyBindings::default(), &registry).unwrap();
        let original = active;
        let original_keys = registry.keys.borrow().clone();
        let desired = HotkeyBindings {
            screenshot: "Ctrl+Shift+S".into(),
            window: "Ctrl+Shift+W".into(),
            ..HotkeyBindings::default()
        };
        registry
            .blocked
            .borrow_mut()
            .insert(desired.parse().unwrap().0[1].id());
        let error = rebind(&mut active, &desired, &registry).unwrap_err();
        assert!(error.contains("Active window"));
        assert!(error.contains("another application"));
        assert!(error.contains("previous shortcuts"));
        assert_eq!(active, original);
        assert_eq!(*registry.keys.borrow(), original_keys);
    }

    #[test]
    fn failed_release_restores_old_keys_and_discards_additions() {
        let mut registry = Registry::default();
        let original = HotkeyBindings::default();
        let mut controller = HotkeyController::new(original.clone(), &registry).unwrap();
        let old_keys = controller.keys();
        registry.stuck.insert(old_keys.0[1].id());
        let desired = HotkeyBindings {
            window: "Ctrl+Shift+W".into(),
            ..custom_screenshot_bindings()
        };

        let error = controller.update(desired, &registry).unwrap_err();

        assert!(error.contains("unregister failed"));
        assert_eq!(controller.bindings(), &original);
        assert_eq!(controller.keys(), old_keys);
        assert_eq!(
            *registry.keys.borrow(),
            old_keys.0.map(|key| key.id()).into()
        );
    }

    #[test]
    fn rollback_reports_both_lost_and_unreleased_shortcuts() {
        let mut registry = Registry::default();
        let mut active = None;
        rebind(&mut active, &HotkeyBindings::default(), &registry).unwrap();
        let original = active.unwrap();
        let [screenshot, window, record] = original.0;
        let desired = HotkeyBindings {
            window: "Ctrl+Shift+W".into(),
            ..custom_screenshot_bindings()
        };
        let new_window = desired.parse().unwrap().0[1];
        // The second release fails. Another app claims the first key before rollback.
        registry.stuck.extend([window.id(), new_window.id()]);
        registry.blocked.borrow_mut().insert(screenshot.id());

        let error = rebind(&mut active, &desired, &registry).unwrap_err();

        assert!(error.contains(&format!("Could not release previous shortcut {window}")));
        assert!(error.contains(&format!("Could not restore {screenshot}")));
        assert!(error.contains(&format!("Could not release newly registered {new_window}")));
        assert_eq!(active, Some(original));
        assert_eq!(
            *registry.keys.borrow(),
            [window.id(), record.id(), new_window.id()].into()
        );
    }

    #[test]
    fn controller_applies_saved_changes_without_restart() {
        let registry = Registry::default();
        let mut controller = HotkeyController::new(HotkeyBindings::default(), &registry).unwrap();
        let desired = custom_screenshot_bindings();
        assert!(controller.update(desired.clone(), &registry).unwrap());
        assert_eq!(controller.bindings(), &desired);
        assert_eq!(controller.keys(), desired.parse().unwrap());
        assert!(!controller.update(desired, &registry).unwrap());
    }

    #[test]
    fn controller_reports_a_rejected_change_once_and_retains_previous_bindings() {
        let registry = Registry::default();
        let mut controller = HotkeyController::new(HotkeyBindings::default(), &registry).unwrap();
        let desired = custom_screenshot_bindings();
        registry
            .blocked
            .borrow_mut()
            .insert(desired.parse().unwrap().0[0].id());
        assert!(controller.update(desired.clone(), &registry).is_err());
        let attempted = registry.registrations.borrow().len();
        assert!(!controller.update(desired.clone(), &registry).unwrap());
        assert_eq!(registry.registrations.borrow().len(), attempted);
        assert_eq!(controller.bindings(), &HotkeyBindings::default());

        // After the tray restores the file, the user can retry the same shortcut.
        controller.acknowledge_restored_bindings();
        registry.blocked.borrow_mut().clear();
        assert!(controller.update(desired.clone(), &registry).unwrap());
        assert_eq!(controller.bindings(), &desired);
        assert_eq!(controller.keys(), desired.parse().unwrap());
    }

    #[test]
    fn defaults_match_existing_shortcuts() {
        let keys = HotkeyBindings::default().parse().unwrap();
        assert_eq!(keys.0[0], "PrintScreen".parse().unwrap());
        assert_eq!(keys.0[1], "Alt+PrintScreen".parse().unwrap());
        assert_eq!(keys.0[2], "Ctrl+Shift+R".parse().unwrap());
    }

    #[test]
    fn aliases_and_modifier_order_cannot_duplicate_another_action() {
        let bindings = HotkeyBindings {
            screenshot: "Shift+Control+R".into(),
            ..HotkeyBindings::default()
        };
        let error = bindings.parse().unwrap_err();
        assert!(error.contains("Screenshot"));
        assert!(error.contains("Recording"));
        assert!(error.contains("same shortcut"));
    }

    #[test]
    fn invalid_shortcut_names_the_action_and_suggests_syntax() {
        let bindings = HotkeyBindings {
            window: "Ctrl++Q".into(),
            ..HotkeyBindings::default()
        };
        let error = bindings.parse().unwrap_err();
        assert!(error.contains("Active window"));
        assert!(error.contains("Ctrl+Shift+S"));
    }
}
