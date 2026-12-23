#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Action {
    Connect,
    Password,
    Disconnect,
    Pair,
    Unsupported,
}

pub(crate) fn wifi_action(active: bool, supported: bool, saved: bool, secured: bool) -> Action {
    if active {
        Action::Disconnect
    } else if !supported {
        Action::Unsupported
    } else if secured && !saved {
        Action::Password
    } else {
        Action::Connect
    }
}

pub(crate) fn bluetooth_action(paired: bool, connected: bool, nearby: bool) -> Option<Action> {
    if connected {
        Some(Action::Disconnect)
    } else if paired {
        Some(Action::Connect)
    } else {
        nearby.then_some(Action::Pair)
    }
}

#[derive(Default)]
pub(crate) struct Requests {
    generation: u64,
    busy: bool,
    dirty: bool,
}
impl Requests {
    pub(crate) fn begin(&mut self) -> u64 {
        self.invalidate();
        self.busy = true;
        self.generation
    }
    pub(crate) fn invalidate(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.busy = false;
        self.dirty = false;
    }
    pub(crate) fn changed(&mut self) -> bool {
        self.dirty = self.busy;
        !self.busy
    }
    pub(crate) fn finish(&mut self, generation: u64) -> Option<bool> {
        if !self.busy || generation != self.generation {
            return None;
        }
        self.busy = false;
        Some(std::mem::take(&mut self.dirty))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn closing_discards_late_replies_and_changes_coalesce() {
        let mut r = Requests::default();
        let old = r.begin();
        r.invalidate();
        let new = r.begin();
        assert_eq!(r.finish(old), None);
        assert!(!r.changed());
        assert!(!r.changed());
        assert_eq!(r.finish(new), Some(true));
        assert!(r.changed());
        let last = r.begin();
        assert_eq!(r.finish(last), Some(false));
    }
    #[test]
    fn nearby_devices_require_search_and_pair_before_connect() {
        assert_eq!(bluetooth_action(false, false, false), None);
        assert_eq!(bluetooth_action(false, false, true), Some(Action::Pair));
        assert_eq!(bluetooth_action(true, false, false), Some(Action::Connect));
        assert_eq!(
            bluetooth_action(false, true, false),
            Some(Action::Disconnect)
        );
    }
    #[test]
    fn ask_only_for_new_supported_secured_networks() {
        assert_eq!(wifi_action(false, true, false, true), Action::Password);
        assert_eq!(wifi_action(false, true, true, true), Action::Connect);
        assert_eq!(wifi_action(false, true, false, false), Action::Connect);
        assert_eq!(wifi_action(false, false, false, true), Action::Unsupported);
        assert_eq!(wifi_action(true, false, true, true), Action::Disconnect);
    }
}
