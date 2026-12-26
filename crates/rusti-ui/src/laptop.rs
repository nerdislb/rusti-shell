//! Edge-triggered laptop rules. Unknown inputs cancel pending work without
//! erasing manual overrides on an already settled profile.
use crate::{
    UiAction,
    model::{is_internal_panel_name, is_virtual_output_name},
};
use rusti_core::config::LaptopConfig;
use rusti_services::ServicesState;
use rusti_services::{LaptopPower, PowerProfile, ServiceCommand as Cmd};
use rusti_umbriel::Output;
use std::{cell::RefCell, time::Duration};
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    Desk,
    Travel,
    Manual,
}
#[derive(Default)]
struct Policy {
    generation: u64,
    pending: Option<Mode>,
    applied: Option<Mode>,
}
#[derive(Default)]
struct Overrides {
    lid: bool,
    caffeine: bool,
    brightness: bool,
    power: bool,
}

fn detect(power: Option<LaptopPower>, outputs: &[Output]) -> Option<Mode> {
    let power = power?;
    let mut panel = false;
    let mut external = false;
    for output in outputs.iter().filter(|o| !is_virtual_output_name(&o.name)) {
        if is_internal_panel_name(&output.name) {
            // An external monitor may vanish during DPMS. Do not infer
            // undocking from a sleeping internal panel in that interval.
            panel |= output.enabled && output.powered;
        } else {
            external = true;
        }
    }
    match (power.on_battery, external, panel) {
        (false, true, _) => Some(Mode::Desk),
        (true, false, true) if !power.lid_closed => Some(Mode::Travel),
        (true, false, _) | (_, false, false) => None,
        _ => Some(Mode::Manual),
    }
}

impl Policy {
    fn observe(&mut self, mode: Option<Mode>) -> bool {
        // Manual is neutral. Some monitors disappear from the output list
        // during DPMS; waking them must not reapply the Desk settings.
        let target = mode.filter(|m| *m != Mode::Manual && Some(*m) != self.applied);
        if self.pending == target {
            return false;
        }
        self.generation = self.generation.wrapping_add(1);
        self.pending = target;
        target.is_some()
    }
    fn settle(&mut self, generation: u64) -> Option<Mode> {
        if generation != self.generation {
            return None;
        }
        let mode = self.pending.take()?;
        self.applied = Some(mode);
        Some(mode)
    }
}
impl Overrides {
    fn record(&mut self, cmd: &Cmd) {
        match cmd {
            Cmd::ToggleLidAwake | Cmd::SetLidAwake(_) => self.lid = true,
            Cmd::ToggleCaffeine | Cmd::SetCaffeine(_) | Cmd::CaffeineFor(_) => self.caffeine = true,
            Cmd::SetPowerProfile(_) => self.power = true,
            Cmd::SetBrightness(_) | Cmd::AdjustBrightness(_) => self.brightness = true,
            _ => {}
        }
    }
}
fn commands(mode: Mode, brightness: Option<u8>, manual: &Overrides) -> Vec<Cmd> {
    let (awake, profile) = match mode {
        Mode::Desk => (true, PowerProfile::Balanced),
        Mode::Travel => (false, PowerProfile::PowerSaver),
        Mode::Manual => return vec![],
    };
    let mut result = Vec::new();
    if !manual.caffeine {
        result.push(Cmd::LaptopCaffeine(awake));
    }
    if !manual.lid {
        result.push(Cmd::SetLidAwake(awake));
    }
    if !manual.power {
        result.push(Cmd::SetPowerProfile(profile));
    }
    if let Some(percent) = brightness
        && !manual.brightness
    {
        result.push(Cmd::SetBrightness(percent));
    }
    result
}

#[derive(Default)]
pub(crate) struct Controller {
    policy: Policy,
    pub(crate) ready: bool,
    recording: Option<Mode>,
    desk: RefCell<Overrides>,
    travel: RefCell<Overrides>,
    source: SourceHistory,
    timer: Option<gtk4::glib::JoinHandle<()>>,
}

const SETTLE: Duration = Duration::from_secs(3);

/// A disappearing connector is ambiguous on battery: DPMS and actual
/// unplugging look identical. Arm Travel at startup or on an AC -> battery
/// edge. Allow the connector event to trail the power event on dock removal.
#[derive(Default)]
struct SourceHistory {
    on_battery: Option<bool>,
    undocking: Option<std::time::Instant>,
    external_on_battery: bool,
}
impl SourceHistory {
    fn classify(
        &mut self,
        power: Option<LaptopPower>,
        outputs: &[Output],
        now: std::time::Instant,
    ) -> Option<Mode> {
        let mode = detect(power, outputs);
        let source = power?;
        let previous = self.on_battery.replace(source.on_battery);
        if !source.on_battery {
            self.undocking = None;
            self.external_on_battery = false;
            return mode;
        }
        if previous == Some(false) && mode == Some(Mode::Manual) {
            self.undocking = Some(now);
        }
        // A disabled or closed panel is normal in clamshell mode. Only a
        // powered-down enabled display with the lid open suggests DPMS.
        if !source.lid_closed
            && outputs
                .iter()
                .any(|o| o.enabled && !o.powered && !is_virtual_output_name(&o.name))
        {
            self.undocking = None;
        }
        if mode == Some(Mode::Manual) {
            self.external_on_battery = true;
        } else if self.external_on_battery {
            // On battery Manual means an external output is present. Both
            // Travel and None mean it has gone. Remember that edge now,
            // even if the lid won't open until well after the timeout.
            if self
                .undocking
                .is_some_and(|at| now.duration_since(at) < SETTLE)
            {
                self.external_on_battery = false;
                self.undocking = None;
            } else if mode == Some(Mode::Travel) {
                return Some(Mode::Manual);
            }
        }
        mode
    }
}

impl Controller {
    fn observe(&mut self, mode: Option<Mode>) -> bool {
        // One batch of manual input per transition. Unknown snapshots and
        // brief competing candidates do not discard edits; Manual cancels.
        let generation = self.policy.generation;
        let start = self.policy.observe(mode);
        if generation != self.policy.generation
            && let Some(timer) = self.timer.take()
        {
            timer.abort();
        }
        if mode == Some(Mode::Manual) || (mode.is_some() && mode == self.policy.applied) {
            self.clear_overrides();
        } else if start {
            self.recording = mode;
        }
        start
    }
    fn clear_overrides(&mut self) {
        self.recording = None;
        *self.desk.get_mut() = Overrides::default();
        *self.travel.get_mut() = Overrides::default();
    }
    pub(crate) fn record(&self, cmd: &Cmd) {
        match self.recording {
            Some(Mode::Desk) => self.desk.borrow_mut().record(cmd),
            Some(Mode::Travel) => self.travel.borrow_mut().record(cmd),
            _ => {}
        }
    }
    pub(crate) fn update(
        &mut self,
        cfg: LaptopConfig,
        power: Option<LaptopPower>,
        outputs: &[Output],
        tx: &async_channel::Sender<UiAction>,
    ) -> &'static str {
        if !cfg.automatic {
            self.observe(Some(Mode::Manual));
            self.policy.applied = None;
            self.source = SourceHistory::default();
            return "";
        }
        if !self.ready {
            return "—";
        }
        let mode = self
            .source
            .classify(power, outputs, std::time::Instant::now());
        if self.observe(mode) {
            let generation = self.policy.generation;
            let tx = tx.clone();
            self.timer = Some(gtk4::glib::MainContext::default().spawn_local(async move {
                gtk4::glib::timeout_future(SETTLE).await;
                let _ = tx.send(UiAction::SettleLaptop(generation)).await;
            }));
        }
        match mode {
            Some(Mode::Desk) => "Desk",
            Some(Mode::Travel) => "Travel",
            Some(Mode::Manual) => "Manual",
            None => "—",
        }
    }
    pub(crate) fn settle(
        &mut self,
        generation: u64,
        cfg: LaptopConfig,
        services: &ServicesState,
        tx: &async_channel::Sender<Cmd>,
    ) {
        let Some(mode) = self.policy.settle(generation) else {
            return;
        };
        let (brightness, manual) = match mode {
            Mode::Desk => (cfg.desk_brightness, self.desk.get_mut()),
            Mode::Travel => (cfg.travel_brightness, self.travel.get_mut()),
            Mode::Manual => return,
        };
        let requested = commands(mode, brightness, manual);
        self.timer = None;
        self.clear_overrides();
        for cmd in requested {
            match &cmd {
                Cmd::SetPowerProfile(p)
                    if !services
                        .power_profiles
                        .as_ref()
                        .is_some_and(|s| s.available.contains(p) && s.active != Some(*p)) =>
                {
                    continue;
                }
                Cmd::SetBrightness(b)
                    if !services.backlight.as_ref().is_some_and(|s| s.percent != *b) =>
                {
                    continue;
                }
                _ => {}
            }
            if let Err(err) = tx.try_send(cmd) {
                tracing::warn!(%err,"could not queue laptop setting");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn battery_login_defaults_do_not_block_travel_or_a_later_manual_change() {
        let mut controller = Controller::default();
        let cfg = LaptopConfig {
            automatic: true,
            travel_brightness: Some(40),
            desk_brightness: None,
        };
        let (ui, _) = async_channel::bounded(4);
        let power = Some(LaptopPower {
            on_battery: true,
            lid_closed: false,
        });
        let panel = [output("eDP-1")];
        assert_eq!(controller.update(cfg, power, &panel, &ui), "—");
        controller.record(&Cmd::ToggleLidAwake);
        controller.record(&Cmd::ToggleCaffeine);
        let services = ServicesState {
            laptop_power: power,
            power_profiles: Some(rusti_services::PowerProfilesState {
                active: Some(PowerProfile::Balanced),
                available: vec![PowerProfile::PowerSaver, PowerProfile::Balanced],
                performance_degraded: None,
            }),
            backlight: Some(rusti_services::BacklightState {
                device: "panel".into(),
                raw: 80,
                max: 100,
                percent: 80,
            }),
            ..Default::default()
        };
        let (tx, rx) = async_channel::bounded(8);
        controller.ready = true;
        assert!(controller.observe(detect(power, &panel)));
        let generation = controller.policy.generation;
        controller.record(&Cmd::SetBrightness(60));
        controller.settle(generation, cfg, &services, &tx);
        assert_eq!(rx.try_recv(), Ok(Cmd::LaptopCaffeine(false)));
        assert_eq!(rx.try_recv(), Ok(Cmd::SetLidAwake(false)));
        assert_eq!(
            rx.try_recv(),
            Ok(Cmd::SetPowerProfile(PowerProfile::PowerSaver))
        );
        assert!(rx.is_empty());
        assert_eq!(controller.update(cfg, power, &panel, &ui), "Travel");
        controller.settle(generation, cfg, &services, &tx);
        assert!(rx.is_empty());
    }

    #[test]
    fn interrupted_travel_remembers_manual_switches_before_and_during_signal_loss() {
        let mut controller = Controller::default();
        assert!(controller.observe(Some(Mode::Travel)));
        controller.record(&Cmd::ToggleLidAwake);
        controller.observe(None);
        controller.record(&Cmd::ToggleCaffeine);
        assert!(controller.observe(Some(Mode::Travel)));
        let (tx, rx) = async_channel::bounded(8);
        let cfg = LaptopConfig {
            automatic: true,
            ..Default::default()
        };
        controller.settle(
            controller.policy.generation,
            cfg,
            &ServicesState::default(),
            &tx,
        );
        assert!(rx.is_empty());
        assert!(controller.observe(Some(Mode::Desk)));
        controller.settle(
            controller.policy.generation,
            cfg,
            &ServicesState::default(),
            &tx,
        );
        assert_eq!(rx.try_recv(), Ok(Cmd::LaptopCaffeine(true)));
        assert_eq!(rx.try_recv(), Ok(Cmd::SetLidAwake(true)));
    }

    #[test]
    fn monitor_disappearing_during_sleep_does_not_rearm_desk() {
        let mut policy = Policy::default();
        policy.observe(Some(Mode::Desk));
        policy.settle(policy.generation);
        policy.observe(Some(Mode::Manual));
        policy.settle(policy.generation);
        assert!(!policy.observe(Some(Mode::Desk)));
    }
    fn output(name: &str) -> Output {
        serde_json::from_value(serde_json::json!({"name":name,"enabled":true,"powered":true}))
            .expect("output")
    }
    #[test]
    fn sleeping_internal_panel_cannot_start_travel_after_external_dpms_loss() {
        let battery = Some(LaptopPower {
            on_battery: true,
            lid_closed: false,
        });
        let mut panel = output("eDP-1");
        let mut policy = Policy::default();
        policy.observe(Some(Mode::Desk));
        policy.settle(policy.generation);
        policy.observe(detect(battery, &[panel.clone(), output("DP-1")]));
        panel.powered = false;
        assert_eq!(detect(battery, std::slice::from_ref(&panel)), None);
        assert!(!policy.observe(detect(battery, std::slice::from_ref(&panel))));
        panel.powered = true;
        assert!(policy.observe(detect(battery, &[panel])));
    }

    #[test]
    fn undocking_window_requires_a_recent_power_edge_and_awake_outputs() {
        let ac = Some(LaptopPower {
            on_battery: false,
            lid_closed: false,
        });
        let battery = Some(LaptopPower {
            on_battery: true,
            lid_closed: false,
        });
        let now = std::time::Instant::now();
        for (elapsed, asleep, expected) in [
            (1, false, Mode::Travel),
            (4, false, Mode::Manual),
            (1, true, Mode::Manual),
        ] {
            let mut source = SourceHistory::default();
            let mut dock = [output("eDP-1"), output("DP-1")];
            assert_eq!(source.classify(ac, &dock, now), Some(Mode::Desk));
            dock[0].powered = !asleep;
            assert_eq!(source.classify(battery, &dock, now), Some(Mode::Manual));
            assert_eq!(
                source.classify(
                    battery,
                    &[output("eDP-1")],
                    now + Duration::from_secs(elapsed)
                ),
                Some(expected)
            );
        }
    }

    #[test]
    fn clamshell_unplug_does_not_depend_on_signal_order() {
        let now = std::time::Instant::now();
        let closed = Some(LaptopPower {
            on_battery: true,
            lid_closed: true,
        });
        let ac = Some(LaptopPower {
            on_battery: false,
            lid_closed: true,
        });
        let opened = Some(LaptopPower {
            on_battery: true,
            lid_closed: false,
        });
        let mut panel = output("eDP-1");
        panel.powered = false;
        let dock = [panel.clone(), output("DP-1")];
        for power_first in [true, false] {
            let mut s = SourceHistory::default();
            assert_eq!(s.classify(ac, &dock, now), Some(Mode::Desk));
            if power_first {
                s.classify(closed, &dock, now);
            } else {
                s.classify(ac, std::slice::from_ref(&panel), now);
            }
            assert_eq!(
                s.classify(
                    closed,
                    std::slice::from_ref(&panel),
                    now + Duration::from_secs(1)
                ),
                None
            );
            assert_eq!(
                s.classify(opened, &[output("eDP-1")], now + Duration::from_secs(60)),
                Some(Mode::Travel)
            );
        }
    }

    #[test]
    fn overrides_are_scoped_to_the_pending_target() {
        let mut c = Controller::default();
        c.observe(Some(Mode::Travel));
        c.record(&Cmd::ToggleCaffeine);
        c.observe(None);
        c.record(&Cmd::ToggleLidAwake);
        c.observe(Some(Mode::Desk));
        let (tx, rx) = async_channel::bounded(4);
        c.settle(
            c.policy.generation,
            LaptopConfig {
                automatic: true,
                ..Default::default()
            },
            &ServicesState::default(),
            &tx,
        );
        assert_eq!(rx.try_recv(), Ok(Cmd::LaptopCaffeine(true)));
        assert_eq!(rx.try_recv(), Ok(Cmd::SetLidAwake(true)));
    }

    #[test]
    fn slow_external_wake_does_not_trigger_travel() {
        let mut controller = Controller {
            ready: true,
            ..Default::default()
        };
        let (ui, _) = async_channel::bounded(4);
        let cfg = LaptopConfig {
            automatic: true,
            ..Default::default()
        };
        let battery = Some(LaptopPower {
            on_battery: true,
            lid_closed: false,
        });
        let mut panel = output("eDP-1");
        assert_eq!(
            controller.update(cfg, battery, &[panel.clone(), output("DP-1")], &ui),
            "Manual"
        );
        panel.powered = false;
        controller.update(cfg, battery, std::slice::from_ref(&panel), &ui);
        panel.powered = true;
        assert_eq!(controller.update(cfg, battery, &[panel], &ui), "Manual");
        assert!(controller.policy.pending.is_none());
    }

    #[test]
    fn manual_after_cancel_does_not_belong_to_next_transition() {
        let mut c = Controller::default();
        c.observe(Some(Mode::Desk));
        c.observe(Some(Mode::Manual));
        c.record(&Cmd::ToggleCaffeine);
        assert!(c.observe(Some(Mode::Desk)));
        let (tx, rx) = async_channel::bounded(4);
        c.settle(
            c.policy.generation,
            LaptopConfig {
                automatic: true,
                ..Default::default()
            },
            &ServicesState::default(),
            &tx,
        );
        assert_eq!(rx.try_recv(), Ok(Cmd::LaptopCaffeine(true)));
    }

    #[test]
    fn short_opposite_candidate_cannot_erase_manual_action() {
        let mut c = Controller::default();
        c.observe(Some(Mode::Travel));
        c.record(&Cmd::ToggleCaffeine);
        c.observe(Some(Mode::Desk));
        c.observe(Some(Mode::Travel));
        let (tx, rx) = async_channel::bounded(4);
        c.settle(
            c.policy.generation,
            LaptopConfig {
                automatic: true,
                ..Default::default()
            },
            &ServicesState::default(),
            &tx,
        );
        assert_eq!(rx.try_recv(), Ok(Cmd::SetLidAwake(false)));
        assert!(rx.is_empty());
    }

    #[test]
    fn source_and_physical_outputs_must_agree() {
        let ac = Some(LaptopPower {
            on_battery: false,
            lid_closed: false,
        });
        let battery = Some(LaptopPower {
            on_battery: true,
            lid_closed: false,
        });
        let panel = output("eDP-1");
        let mut dock = output("DP-1");
        dock.powered = false; // DPMS is not unplugging.
        assert_eq!(detect(None, std::slice::from_ref(&panel)), None);
        assert_eq!(detect(ac, std::slice::from_ref(&panel)), Some(Mode::Manual));
        assert_eq!(detect(ac, std::slice::from_ref(&dock)), Some(Mode::Desk));
        assert_eq!(detect(battery, &[panel.clone(), dock]), Some(Mode::Manual));
        assert_eq!(detect(battery, &[output("HEADLESS-1")]), None);
        assert_eq!(
            detect(
                Some(LaptopPower {
                    on_battery: true,
                    lid_closed: true
                }),
                std::slice::from_ref(&panel)
            ),
            None
        );
        assert_eq!(detect(battery, &[panel]), Some(Mode::Travel));
    }
    #[test]
    fn transient_disconnect_does_not_reapply_or_invert_user_choices() {
        let mut policy = Policy::default();
        assert!(policy.observe(Some(Mode::Desk)));
        assert!(!policy.observe(Some(Mode::Desk)));
        let old = policy.generation;
        assert!(!policy.observe(Some(Mode::Manual)));
        assert_eq!(policy.settle(old), None);
        assert!(policy.observe(Some(Mode::Desk)));
        assert_eq!(policy.settle(policy.generation), Some(Mode::Desk));
        assert!(!policy.observe(None));
        assert!(!policy.observe(Some(Mode::Desk)));
        assert!(policy.observe(Some(Mode::Travel)));
        assert_eq!(policy.settle(policy.generation), Some(Mode::Travel));
        assert!(!policy.observe(Some(Mode::Travel)));
    }
    #[test]
    fn applying_a_profile_uses_set_not_toggle_and_respects_manual_overrides() {
        let mut overrides = Overrides::default();
        overrides.record(&Cmd::ToggleLidAwake);
        overrides.record(&Cmd::AdjustBrightness(5));
        assert_eq!(
            commands(Mode::Travel, Some(40), &overrides),
            vec![
                Cmd::LaptopCaffeine(false),
                Cmd::SetPowerProfile(PowerProfile::PowerSaver)
            ]
        );
        assert_eq!(
            commands(Mode::Desk, None, &Overrides::default()),
            vec![
                Cmd::LaptopCaffeine(true),
                Cmd::SetLidAwake(true),
                Cmd::SetPowerProfile(PowerProfile::Balanced)
            ]
        );
        overrides.record(&Cmd::CaffeineFor(Duration::from_secs(900)));
        assert_eq!(
            commands(Mode::Travel, None, &overrides),
            vec![Cmd::SetPowerProfile(PowerProfile::PowerSaver)]
        );
        assert!(commands(Mode::Manual, None, &Overrides::default()).is_empty());
    }
}
