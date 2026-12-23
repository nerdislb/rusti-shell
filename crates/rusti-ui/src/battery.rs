//! Low-battery actions are independent of Desk/Travel mode detection.
use rusti_core::config::BatteryConfig;
use rusti_services::{BatteryReading, PowerProfile, PowerProfilesState, ServiceCommand as Cmd};

#[derive(Default)]
pub(crate) struct Controller {
    pub(crate) reading: BatteryReading,
    warned: bool,
    saved: bool,
    manual: std::cell::Cell<bool>,
}

impl Controller {
    pub(crate) fn record(&self, cmd: &Cmd) {
        if matches!(cmd, Cmd::SetPowerProfile(_)) && self.reading != BatteryReading::Ac {
            self.manual.set(true);
        }
    }

    // Reconcile on readings, settings changes and service startup (in either order).
    fn evaluate(
        &mut self,
        cfg: BatteryConfig,
        ready: bool,
        profiles: Option<&PowerProfilesState>,
    ) -> (Option<u8>, bool) {
        let percent = match self.reading {
            BatteryReading::Unknown => return (None, false),
            BatteryReading::Discharging(n) if n <= cfg.threshold => n,
            BatteryReading::Ac | BatteryReading::Discharging(_) => {
                self.warned = false;
                self.saved = false;
                if self.reading == BatteryReading::Ac {
                    self.manual.set(false);
                }
                return (None, false);
            }
        };
        let warn = cfg.warnings && ready && !self.warned;
        self.warned |= warn;
        let mut save = false;
        if cfg.power_saver
            && !self.manual.get()
            && !self.saved
            && let Some(p) = profiles
            && let Some(active) = p.active
        {
            // Already saving also consumes this crossing. Never fight a later profile change.
            save = active != PowerProfile::PowerSaver
                && p.available.contains(&PowerProfile::PowerSaver);
            self.saved = save || active == PowerProfile::PowerSaver;
        }
        (warn.then_some(percent), save)
    }

    pub(crate) fn sync(
        &mut self,
        cfg: BatteryConfig,
        services: &rusti_services::ServicesState,
        client: &rusti_services::notifications::NotificationClient,
        tx: &async_channel::Sender<Cmd>,
    ) {
        let (warning, save) = self.evaluate(
            cfg,
            services.notifications.available,
            services.power_profiles.as_ref(),
        );
        if let Some(percent) = warning
            && let Err(err) = client.low_battery(percent)
        {
            self.warned = false;
            tracing::warn!(%err, "could not queue battery warning");
        }
        if save {
            self.queue_profile(tx);
        }
    }

    fn queue_profile(&mut self, tx: &async_channel::Sender<Cmd>) {
        if let Err(err) = tx.try_send(Cmd::SetPowerProfile(PowerProfile::PowerSaver)) {
            self.saved = false;
            tracing::warn!(%err, "could not queue low-battery profile");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use BatteryReading::{Ac, Discharging as D, Unknown};
    use PowerProfile::{Balanced, PowerSaver};

    fn profiles() -> PowerProfilesState {
        PowerProfilesState {
            active: Some(Balanced),
            available: vec![Balanced, PowerSaver],
            ..Default::default()
        }
    }

    #[test]
    fn warn_once_on_start_or_crossing_and_rearm_on_recovery() {
        let mut c = Controller::default();
        let cfg = BatteryConfig::default();
        for (reading, warn) in [
            (Unknown, None),
            (D(21), None),
            (D(20), Some(20)),
            (D(19), None),
            (Unknown, None),
            (D(18), None),
            (D(21), None),
            (D(17), Some(17)),
            (Ac, None),
            (D(0), Some(0)),
        ] {
            c.reading = reading;
            assert_eq!(c.evaluate(cfg, true, Some(&profiles())), (warn, false));
        }
    }

    #[test]
    fn independent_actions_wait_for_services_and_respect_manual_profile_until_ac() {
        let mut c = Controller {
            reading: D(15),
            ..Default::default()
        };
        let mut cfg = BatteryConfig {
            power_saver: true,
            ..Default::default()
        };
        assert_eq!(c.evaluate(cfg, false, None), (None, false));
        assert_eq!(c.evaluate(cfg, true, None), (Some(15), false));
        let p = profiles();
        assert_eq!(c.evaluate(cfg, true, Some(&p)), (None, true));
        c.record(&Cmd::SetPowerProfile(Balanced));
        for reading in [Unknown, D(15), D(22)] {
            c.reading = reading;
            assert_eq!(c.evaluate(cfg, true, Some(&p)), (None, false));
        }
        c.reading = D(12);
        assert_eq!(c.evaluate(cfg, true, Some(&p)), (Some(12), false));
        c.reading = Ac;
        assert_eq!(c.evaluate(cfg, true, Some(&p)), (None, false));
        cfg.warnings = false;
        c.reading = D(12);
        assert_eq!(c.evaluate(cfg, true, Some(&p)), (None, true));
        assert_eq!(c.evaluate(cfg, true, Some(&p)), (None, false));
    }

    #[test]
    fn full_queue_does_not_consume_the_one_shot_request() {
        let mut c = Controller {
            reading: D(9),
            ..Default::default()
        };
        let cfg = BatteryConfig {
            power_saver: true,
            ..Default::default()
        };
        let (tx, rx) = async_channel::bounded(1);
        tx.try_send(Cmd::RefreshChargeLimit).expect("occupy queue");
        let mut sync = || {
            let (warn, save) = c.evaluate(cfg, true, Some(&profiles()));
            if save {
                c.queue_profile(&tx);
            }
            warn
        };
        assert_eq!(sync(), Some(9));
        assert!(matches!(rx.try_recv(), Ok(Cmd::RefreshChargeLimit)));
        assert_eq!(sync(), None);
        assert!(matches!(
            rx.try_recv(),
            Ok(Cmd::SetPowerProfile(PowerSaver))
        ));
        assert_eq!(sync(), None);
        assert!(rx.is_empty());
    }

    #[test]
    fn reload_and_external_profile_change_do_not_repeat_actions() {
        let mut c = Controller {
            reading: D(12),
            ..Default::default()
        };
        let p = profiles();
        let mut cfg = BatteryConfig {
            threshold: 10,
            power_saver: true,
            ..Default::default()
        };
        assert_eq!(c.evaluate(cfg, true, Some(&p)), (None, false));
        cfg.threshold = 12;
        let saved = PowerProfilesState {
            active: Some(PowerSaver),
            ..profiles()
        };
        assert_eq!(c.evaluate(cfg, true, Some(&saved)), (Some(12), false));
        assert_eq!(c.evaluate(cfg, true, Some(&p)), (None, false));
    }
}
